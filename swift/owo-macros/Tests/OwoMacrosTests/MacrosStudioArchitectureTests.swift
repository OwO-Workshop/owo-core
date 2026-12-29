import Foundation
import XCTest
@testable import OwoCtlSwift
@testable import OwoMacros
@testable import OwoMacrosUI

/// Pure in-memory `MacrosStudioBackend` fake for deterministic unit testing with zero
/// `MacroDispatcher`, `MacroVault`, `NSWindow`, or Unix socket dependencies.
@MainActor
final class FakeMacrosStudioBackend: MacrosStudioBackend {
    struct SettingCall: Equatable {
        let key: String
        let value: JSONValue
        let expectedRev: UInt64?
    }

    struct PermissionCall: Equatable {
        let permission: MacroPermissionId
        let mode: MacroPermissionRequestMode
    }

    var currentSnapshot: MacrosStudioDaemonSnapshot
    var onSnapshot: (@MainActor (MacrosStudioDaemonSnapshot) -> Void)?

    var refreshCount = 0
    var upsertedBindings: [MacroBinding] = []
    var deletedIds: [String] = []
    var triggeredIds: [String] = []
    var pauseCalls: [Bool] = []
    var captureStartCount = 0
    var captureStopCount = 0
    var resetWootingCount = 0
    var permissionCalls: [PermissionCall] = []
    var relaunchCalls = 0
    var openPanelCalls: [MacrosPanelTab?] = []
    var closePanelCalls = 0
    var quitCalls = 0
    var settingCalls: [SettingCall] = []
    var copiedStrings: [String] = []
    var openedSettingsPermissions: [MacroPermissionId] = []
    var revealVaultCount = 0

    var upsertError: Error?
    var deleteError: Error?
    var triggerError: Error?
    var pauseError: Error?
    var resetWootingError: Error?
    var relaunchResult: Bool = true
    var relaunchError: Error?
    var panelOpenError: Error?
    var panelCloseError: Error?
    var quitError: Error?
    var copyToClipboardResult: Bool = true
    var autoMutateSnapshotOnUpsert: Bool = true
    var autoMutateSnapshotOnDelete: Bool = true
    var autoMutateSnapshotOnPause: Bool = true

    var settingHandler: (@MainActor (String, JSONValue, UInt64?) async throws -> MacrosSettingUpdateResult)?
    var permissionHandler: (@MainActor (MacroPermissionId, MacroPermissionRequestMode) async throws -> MacrosPermissionActionResult)?
    var onRefresh: (@MainActor (FakeMacrosStudioBackend) -> Void)?

    init(initialSnapshot: MacrosStudioDaemonSnapshot = MacrosStudioDaemonSnapshot()) {
        self.currentSnapshot = initialSnapshot
    }

    func push(_ mutate: (inout MacrosStudioDaemonSnapshot) -> Void) {
        var next = currentSnapshot
        mutate(&next)
        currentSnapshot = next
        onSnapshot?(next)
    }

    func pushSnapshot(_ snapshot: MacrosStudioDaemonSnapshot) {
        currentSnapshot = snapshot
        onSnapshot?(snapshot)
    }

    func refreshSnapshot() {
        refreshCount += 1
        onRefresh?(self)
    }

    func upsertBinding(_ binding: MacroBinding) async throws -> MacroBinding {
        upsertedBindings.append(binding)
        if let upsertError { throw upsertError }
        if autoMutateSnapshotOnUpsert {
            push { snap in
                if let idx = snap.bindings.firstIndex(where: { $0.id == binding.id }) {
                    snap.bindings[idx] = binding
                } else {
                    snap.bindings.append(binding)
                }
            }
        }
        return binding
    }

    func deleteBinding(id: String) async throws -> Bool {
        deletedIds.append(id)
        if let deleteError { throw deleteError }
        let existed = currentSnapshot.bindings.contains(where: { $0.id == id })
        if autoMutateSnapshotOnDelete && existed {
            push { snap in
                snap.bindings.removeAll(where: { $0.id == id })
            }
        }
        return existed
    }

    func triggerBinding(id: String) async throws {
        triggeredIds.append(id)
        if let triggerError { throw triggerError }
    }

    func setPaused(_ paused: Bool) async throws -> Bool {
        pauseCalls.append(paused)
        if let pauseError { throw pauseError }
        if autoMutateSnapshotOnPause {
            push { $0.isPaused = paused }
        }
        return paused
    }

    func startCapture() async throws {
        captureStartCount += 1
        push { $0.capture = MacrosStudioCaptureSnapshot(isActive: true, captured: nil) }
    }

    func stopCapture() async throws {
        captureStopCount += 1
        push { $0.capture = .idle }
    }

    func resetWootingDefaults() async throws {
        resetWootingCount += 1
        if let resetWootingError { throw resetWootingError }
    }

    func requestPermission(
        _ permission: MacroPermissionId,
        mode: MacroPermissionRequestMode
    ) async throws -> MacrosPermissionActionResult {
        permissionCalls.append(PermissionCall(permission: permission, mode: mode))
        if let permissionHandler {
            return try await permissionHandler(permission, mode)
        }
        return MacrosPermissionActionResult(
            permission: permission,
            status: .denied,
            actionTaken: "prompted",
            watching: true,
            requiresRestart: false
        )
    }

    func relaunchApp() async throws -> Bool {
        relaunchCalls += 1
        if let relaunchError { throw relaunchError }
        return relaunchResult
    }

    func openPanel(tab: MacrosPanelTab?) async throws -> Bool {
        openPanelCalls.append(tab)
        if let panelOpenError { throw panelOpenError }
        return true
    }

    func closePanel() async throws -> Bool {
        closePanelCalls += 1
        if let panelCloseError { throw panelCloseError }
        return true
    }

    func quit() async throws -> Bool {
        quitCalls += 1
        if let quitError { throw quitError }
        return true
    }

    func updateSetting(
        key: String,
        value: JSONValue,
        expectedRev: UInt64?
    ) async throws -> MacrosSettingUpdateResult {
        settingCalls.append(SettingCall(key: key, value: value, expectedRev: expectedRev))
        if let settingHandler {
            return try await settingHandler(key, value, expectedRev)
        }
        if currentSnapshot.isSyncedToOwod {
            let nextRev = currentSnapshot.appliedConfig.configRev + 1
            return MacrosSettingUpdateResult(savedConfigRev: nextRev, changedKeys: [key], appliedConfig: nil)
        }
        let updated = try currentSnapshot.appliedConfig.updating(key: key, value: value, markStandaloneDirty: true)
        push { $0.appliedConfig = updated }
        return MacrosSettingUpdateResult(savedConfigRev: updated.configRev, changedKeys: [key], appliedConfig: updated)
    }

    func copyToClipboard(_ text: String) -> Bool {
        copiedStrings.append(text)
        return copyToClipboardResult
    }

    func openSystemSettings(_ permission: MacroPermissionId) {
        openedSettingsPermissions.append(permission)
    }

    func revealVault() {
        revealVaultCount += 1
    }
}

final class MacrosStudioArchitectureTests: XCTestCase {
    private func uiSourceFiles() throws -> [(name: String, contents: String)] {
        let testFileURL = URL(fileURLWithPath: #filePath)
        let packageRoot = testFileURL
            .deletingLastPathComponent() // OwoMacrosTests
            .deletingLastPathComponent() // Tests
            .deletingLastPathComponent() // owo-macros
        let uiDir = packageRoot.appendingPathComponent("Sources/OwoMacros/UI", isDirectory: true)
        let urls = try FileManager.default.contentsOfDirectory(
            at: uiDir,
            includingPropertiesForKeys: nil
        )
        .filter { $0.pathExtension == "swift" }
        .sorted { $0.lastPathComponent < $1.lastPathComponent }
        return try urls.map { url in
            (url.lastPathComponent, try String(contentsOf: url, encoding: .utf8))
        }
    }

    // MARK: - AC #1: Zero Core/Vault Leaks, AppKit Spies, or Signature/Revision Ping-Pong

    func testOwoMacrosUIHasZeroCoreVaultLeaksSpiesOrSignaturePingPong() throws {
        let files = try uiSourceFiles()
        XCTAssertFalse(files.isEmpty, "Expected Swift source files in Sources/OwoMacros/UI")

        let forbiddenSymbols = [
            "MacroDispatcher",
            "MacroVault",
            "BindingsObserverRegistration",
            "computeContentSignature",
            "lastContentSignature",
            "lastRenderedTab",
            "lastSyncedEditorRevision",
            "editorRevision",
            "hasShellScriptEditor",
            "shellScriptEditorText",
            "shellCwdFieldText",
            "primarySubmitButtonTitle",
            "hasCancelEditButton",
            "hasMissingPermissionBanner",
            "missingPermissionBannerText",
            "hasBannerRelaunchButton",
            "hasKeypadRelaunchButton",
            "triggerBannerRelaunch",
            "triggerKeypadRelaunch",
            "var contentView:",
            "var windowDelegate:",
            "applyLocalSetting",
        ]

        var violations: [String] = []
        for (name, contents) in files {
            for symbol in forbiddenSymbols where contents.contains(symbol) {
                violations.append("\(name): contains forbidden symbol '\(symbol)'")
            }
        }
        XCTAssertTrue(
            violations.isEmpty,
            "OwoMacrosUI architectural boundary violations:\n" + violations.joined(separator: "\n")
        )
    }

    // MARK: - AC #2: Uniform Setting Mutation Through MacrosStudioBackend (No Premature Local Mutation)

    @MainActor
    func testConnectedSettingRejectionRetainsAuthoritativeConfigAndAcceptanceWaitsForDaemonSnapshot() async {
        let initialConfig = MacroLKGConfig(chordWindowMs: 50, seizeWootingUwU: false, configRev: 4)
        let backend = FakeMacrosStudioBackend(initialSnapshot: MacrosStudioDaemonSnapshot(
            isSyncedToOwod: true,
            appliedConfig: initialConfig
        ))
        backend.settingHandler = { _, _, _ in
            throw OwoCtlError.remoteError(ErrorObject(code: .conflict, message: "stale expected_rev"))
        }

        let store = MacrosStudioStore(backend: backend)
        XCTAssertEqual(store.renderState.settingsTab.chordWindowMs, 50)
        XCTAssertEqual(store.renderState.settingsTab.configSync.appliedConfigRev, 4)
        XCTAssertNil(store.renderState.settingsTab.configSync.savedConfigRev)

        // Rejected connected config.set must return false, surface error, and keep authoritative 50 ms.
        let rejected = await store.updateSetting(key: MacroLKGConfig.chordWindowKey, value: .int(120), expectedRev: 4)
        XCTAssertFalse(rejected)
        XCTAssertEqual(
            backend.settingCalls,
            [FakeMacrosStudioBackend.SettingCall(key: MacroLKGConfig.chordWindowKey, value: .int(120), expectedRev: 4)]
        )
        XCTAssertEqual(store.renderState.settingsTab.chordWindowMs, 50)
        XCTAssertEqual(store.renderState.settingsTab.configSync.appliedConfigRev, 4)
        XCTAssertNil(store.renderState.settingsTab.configSync.savedConfigRev)
        XCTAssertFalse(store.renderState.settingsTab.configSync.hasPendingApply)
        XCTAssertEqual(store.renderState.chrome.feedbackTone, .error)
        XCTAssertTrue(store.renderState.chrome.feedbackText.contains("stale expected_rev"))
        XCTAssertNotNil(store.renderState.settingsTab.configSync.pendingErrorText)

        // Default UI update (expectedRev: nil) must pass nil verbatim (never coercing stale appliedConfig.configRev).
        backend.settingHandler = { key, _, _ in
            MacrosSettingUpdateResult(savedConfigRev: 5, changedKeys: [key], appliedConfig: nil)
        }
        let accepted = await store.updateSetting(key: MacroLKGConfig.chordWindowKey, value: .int(120))
        XCTAssertTrue(accepted)
        XCTAssertNil(backend.settingCalls.last?.expectedRev)
        XCTAssertEqual(store.renderState.chrome.feedbackTone, .none)
        XCTAssertNil(store.renderState.settingsTab.configSync.pendingErrorText)
        XCTAssertEqual(store.renderState.settingsTab.chordWindowMs, 50, "Must wait for daemon snapshot before showing applied value")
        XCTAssertEqual(store.renderState.settingsTab.configSync.savedConfigRev, 5)
        XCTAssertTrue(store.renderState.settingsTab.configSync.hasPendingApply)
        XCTAssertTrue(store.renderState.settingsTab.configSync.titleText.contains("Saved rev 5"))

        // Authoritative daemon snapshot confirms applied rev 5 -> UI reflects 120 ms and clears pending state.
        backend.push { snap in
            snap.appliedConfig = MacroLKGConfig(chordWindowMs: 120, seizeWootingUwU: false, configRev: 5)
        }
        XCTAssertEqual(store.renderState.settingsTab.chordWindowMs, 120)
        XCTAssertEqual(store.renderState.settingsTab.configSync.appliedConfigRev, 5)
        XCTAssertFalse(store.renderState.settingsTab.configSync.hasPendingApply)
        XCTAssertTrue(store.renderState.settingsTab.configSync.titleText.contains("rev 5"))
    }

    @MainActor
    func testConnectedSeizeSettingRejectionDoesNotMutateKeypadToggleAndStandaloneAppliesLocally() async {
        let backend = FakeMacrosStudioBackend(initialSnapshot: MacrosStudioDaemonSnapshot(
            isSyncedToOwod: true,
            appliedConfig: MacroLKGConfig(seizeWootingUwU: false, configRev: 2)
        ))
        backend.settingHandler = { _, _, _ in
            throw OwoCtlError.remoteError(ErrorObject(code: .unavailable, message: "owod rejected"))
        }
        let store = MacrosStudioStore(backend: backend)

        let ok = await store.updateSetting(key: MacroLKGConfig.seizeWootingUwUKey, value: .bool(true))
        XCTAssertFalse(ok)
        XCTAssertFalse(store.renderState.keypadTab.wootingCard.seizeEnabled)
        XCTAssertEqual(store.renderState.chrome.feedbackTone, .error)

        // Standalone mode routes through backend local owner and updates applied config immediately.
        backend.settingHandler = nil
        backend.push { $0.isSyncedToOwod = false }
        let standaloneOk = await store.updateSetting(key: MacroLKGConfig.seizeWootingUwUKey, value: .bool(true))
        XCTAssertTrue(standaloneOk)
        XCTAssertTrue(store.renderState.keypadTab.wootingCard.seizeEnabled)
        XCTAssertEqual(store.renderState.settingsTab.configSync.titleText, "Config Sync: Standalone LKG mode")
    }

    // MARK: - AC #3: Draft Preservation Without editorRevision Ping-Pong

    @MainActor
    func testDraftPreservationAcrossUnrelatedSnapshotsRejectedUpsertAndExternalDeletion() async {
        let b1 = MacroBinding(
            id: "b1",
            name: "Build Script",
            enabled: true,
            trigger: KeybindTrigger(scope: .global, key: "f14", modifiers: ["cmd"], gesture: .singleTap),
            action: .shellScript("echo initial", cwd: "/tmp")
        )
        let b2 = MacroBinding(
            id: "b2",
            name: "Other",
            enabled: true,
            trigger: KeybindTrigger(scope: .global, key: "f15", modifiers: ["cmd"], gesture: .singleTap),
            action: .observeOnly(label: "other")
        )
        let backend = FakeMacrosStudioBackend(initialSnapshot: MacrosStudioDaemonSnapshot(
            bindings: [b1, b2],
            isSyncedToOwod: true
        ))
        let store = MacrosStudioStore(backend: backend)

        XCTAssertTrue(store.beginEditing(id: "b1"))
        XCTAssertEqual(store.renderState.macrosTab.editor.mode, .edit(id: "b1"))
        XCTAssertTrue(store.renderState.macrosTab.editor.showsShellScriptEditor)
        XCTAssertEqual(store.renderState.macrosTab.editor.submitButtonTitle, "Save Changes")
        XCTAssertTrue(store.renderState.macrosTab.editor.showsCancelButton)

        // Apply unsaved draft edits via explicit intents.
        let unsavedScript = "set -e\necho \"unsaved line 1\"\necho \"unsaved line 2\""
        store.updateDraftName("Build Script v2")
        store.updateDraftTarget(unsavedScript)
        store.updateDraftShellCwd("/var/tmp")
        store.selectDraftGesture(.doubleTap)

        let expectedEditor = store.renderState.macrosTab.editor
        XCTAssertEqual(expectedEditor.draftName, "Build Script v2")
        XCTAssertEqual(expectedEditor.draftActionTarget, unsavedScript)
        XCTAssertEqual(expectedEditor.draftShellCwd, "/var/tmp")
        XCTAssertEqual(expectedEditor.draftGesture, .doubleTap)

        // (a) Unrelated daemon snapshot updates (device connect, permission grant, b2 change, pause)
        // must preserve exact unsaved draft fields and active edit target.
        backend.push { snap in
            snap.connectedDevices = [HidDeviceInfo(vendorId: HidDeviceInfo.wootingVendorId, productId: 0x1512, productName: "Wooting UwU", seized: true)]
            snap.permissions = MacroPermissionsSnapshot.make(accessibilityTrusted: true, inputMonitoringStatus: .granted, guiCapable: true)
            snap.isPaused = true
            snap.bindings[1] = MacroBinding(id: "b2", name: "Other Renamed", enabled: false, key: "f15", gesture: .hold, action: .observeOnly(label: "renamed"))
        }
        XCTAssertEqual(store.renderState.macrosTab.editor, expectedEditor)
        XCTAssertEqual(store.renderState.keypadTab.wootingCard.statusBadgeText, "Connected")
        XCTAssertNil(store.renderState.macrosTab.permissionBanner)
        XCTAssertEqual(store.renderState.chrome.syncBadgeText, "Paused")

        // (b) Rejected upsert must surface error and preserve exact unsaved draft fields & edit mode.
        backend.upsertError = OwoCtlError.invalidParams("rejected upsert")
        _ = store.saveEditedBinding()
        await store.waitForPendingCommand()
        XCTAssertEqual(store.renderState.chrome.feedbackTone, .error)
        XCTAssertTrue(store.renderState.chrome.feedbackText.contains("rejected upsert"))
        XCTAssertEqual(store.renderState.macrosTab.editor, expectedEditor)

        // (c) External deletion of "b1" while editing "b1" cleanly exits edit mode and resets editor state.
        backend.push { snap in
            snap.bindings.removeAll(where: { $0.id == "b1" })
        }
        XCTAssertEqual(store.renderState.macrosTab.editor.mode, .add)
        XCTAssertFalse(store.renderState.macrosTab.editor.isEditing)
        XCTAssertEqual(store.renderState.macrosTab.editor.draftName, "")
        XCTAssertEqual(store.renderState.macrosTab.editor.draftActionTarget, "")
        XCTAssertEqual(store.renderState.macrosTab.editor.draftShellCwd, "")
        XCTAssertNil(store.renderState.macrosTab.editor.draftTrigger)
        XCTAssertEqual(store.renderState.macrosTab.editor.submitButtonTitle, "Add")
        XCTAssertFalse(store.renderState.macrosTab.editor.showsCancelButton)
        XCTAssertEqual(store.renderState.chrome.feedbackText, "")
    }

    // MARK: - Review Catch Regressions (Capture Race, Deleted Target, Action Preservation, Fail-Closed Socket)

    @MainActor
    func testFastCaptureArrivingBeforeStartCaptureReturnsDoesNotDropKeyOrWedgeListening() async {
        let b1 = MacroBinding(id: "b1", name: "Item", key: "a", gesture: .singleTap, action: .observeOnly(label: "x"))
        var backendRef: MacrosStudioControlBackend?
        let capturedKey = KeybindTrigger(scope: .global, key: "f19", modifiers: ["cmd"], gesture: .singleTap)
        let backend = MacrosStudioControlBackend(
            initialSnapshot: MacrosStudioDaemonSnapshot(bindings: [b1], isSyncedToOwod: true),
            controlCall: { call in
                if call.action == "capture_start" {
                    // Simulate keypress arriving over daemon bridge BEFORE capture_start resOk returns.
                    backendRef?.pushCapture(MacrosStudioCaptureSnapshot(isActive: false, captured: capturedKey))
                    return ["active": .bool(true)]
                }
                if call.action == "upsert",
                   let decoded = try? decodeFromJSONObject(MacroBinding.self, from: call.arguments)
                {
                    backendRef?.pushBindings([decoded])
                }
                return ["ok": .bool(true)]
            }
        )
        backendRef = backend
        let store = MacrosStudioStore(backend: backend)

        XCTAssertTrue(store.beginRecording(forBindingId: "b1"))
        await store.waitForPendingCommand()
        await Task.yield()
        await store.waitForPendingCommand()

        XCTAssertFalse(store.renderState.chrome.isDockRecordActive, "UI must not wedge in Listening state")
        XCTAssertEqual(store.currentSnapshot.bindings.first?.key, "f19")
    }

    @MainActor
    func testCaptureTargetDeletedMidRecordingDoesNotCorruptDraftAndEditPreservesActionDetails() async {
        let svcBinding = MacroBinding(
            id: "svc1",
            name: "Buddy Care",
            key: "f14",
            gesture: .singleTap,
            action: .serviceCall(serviceId: "buddy", action: "care", arguments: ["kind": .string("pet")])
        )
        let copyOnlyBinding = MacroBinding(
            id: "clip1",
            name: "Copy Only",
            key: "f15",
            gesture: .singleTap,
            action: .clipboardText(text: "hello", autoPaste: false)
        )
        let backend = FakeMacrosStudioBackend(initialSnapshot: MacrosStudioDaemonSnapshot(
            bindings: [svcBinding, copyOnlyBinding],
            isSyncedToOwod: true
        ))
        let store = MacrosStudioStore(backend: backend)

        // 1. Deleted recording target must surface an error and NOT write ui.draftTrigger.
        store.beginRecording(forBindingId: "svc1")
        await store.waitForPendingCommand()
        backend.push { snap in
            snap.bindings.removeAll(where: { $0.id == "svc1" })
            snap.capture = MacrosStudioCaptureSnapshot(
                isActive: false,
                captured: KeybindTrigger(scope: .global, key: "f20", gesture: .singleTap)
            )
        }
        XCTAssertNil(store.renderState.macrosTab.editor.draftTrigger)
        XCTAssertEqual(store.renderState.chrome.feedbackTone, .error)

        // 2. Editing a serviceCall preserves arguments; editing clipboardText preserves autoPaste == false.
        backend.push { $0.bindings = [svcBinding, copyOnlyBinding] }
        XCTAssertTrue(store.beginEditing(id: "svc1"))
        store.updateDraftName("Buddy Pet")
        _ = store.saveEditedBinding()
        await store.waitForPendingCommand()
        XCTAssertEqual(
            backend.upsertedBindings.last?.action,
            .serviceCall(serviceId: "buddy", action: "care", arguments: ["kind": .string("pet")])
        )

        XCTAssertTrue(store.beginEditing(id: "clip1"))
        store.updateDraftTarget("world")
        _ = store.saveEditedBinding()
        await store.waitForPendingCommand()
        XCTAssertEqual(
            backend.upsertedBindings.last?.action,
            .clipboardText(text: "world", autoPaste: false)
        )
    }

    @MainActor
    func testControlBackendFailsClosedWithoutExplicitSocketPathAndClearsStaleThemeAndErrorOnRevAdvance() async {
        // Default control backend with nil socketPath and nil closures must never dial host live socket.
        let unconfigured = MacrosStudioControlBackend(
            initialSnapshot: MacrosStudioDaemonSnapshot(isSyncedToOwod: true, appliedConfig: MacroLKGConfig(configRev: 2))
        )
        let store = MacrosStudioStore(backend: unconfigured)
        let ok = await store.updateSetting(key: MacroLKGConfig.chordWindowKey, value: .int(90))
        XCTAssertFalse(ok)
        XCTAssertNotNil(store.renderState.settingsTab.configSync.pendingErrorText)

        // Theme override + stale setting error must clear when authoritative configRev advances.
        store.applyTheme(biome: "cyber-arcade")
        XCTAssertEqual(store.renderState.chrome.theme.id, "cyber-arcade")
        unconfigured.pushConfig(MacroLKGConfig(displayBiome: "slate-dark", configRev: 3))
        XCTAssertEqual(store.renderState.chrome.theme.id, "slate-dark")
        XCTAssertNil(store.renderState.settingsTab.configSync.pendingErrorText)
    }

    // MARK: - Pure Equatable Projection Coverage Across All 3 Tabs

    @MainActor
    func testPureRenderStateCoversAllTabsCaptureAndHostEffectsWithoutAppKit() async {
        let initialBinding = MacroBinding(
            id: "m1",
            name: "Speak",
            enabled: true,
            trigger: KeybindTrigger(scope: .device, deviceVid: HidDeviceInfo.wootingVendorId, devicePid: 0x1512, deviceName: "UwU", key: "z", gesture: .singleTap),
            action: .serviceCall(serviceId: "speak", action: "dictation_toggle", arguments: [:])
        )
        let backend = FakeMacrosStudioBackend(initialSnapshot: MacrosStudioDaemonSnapshot(
            bindings: [initialBinding],
            isSyncedToOwod: true,
            appliedConfig: MacroLKGConfig(chordWindowMs: 60, doubleTapWindowMs: 250, holdThresholdMs: 500, displayBiome: "cyber-arcade", configRev: 7),
            vaultDisplayPath: "~/.owo/products/macros"
        ))
        let store = MacrosStudioStore(backend: backend)

        // Chrome projection (pixel biome -> uppercase header/brand)
        XCTAssertEqual(store.renderState.chrome.brandTitle, "OWO MACROS")
        XCTAssertEqual(store.renderState.chrome.headerTitle, "MACROS")
        XCTAssertEqual(store.renderState.chrome.syncBadgeText, "Synced · owod")
        XCTAssertEqual(store.renderState.chrome.syncBadgeTone, .synced)
        XCTAssertEqual(store.renderState.chrome.navItems.map(\.tab), [.macros, .keypad, .settings])
        XCTAssertEqual(store.renderState.settingsTab.themeLabelText, "Theme: Cyber Arcade (cyber-arcade)")
        XCTAssertEqual(store.renderState.settingsTab.vaultDisplayPath, "~/.owo/products/macros")

        // Capture completion rebinds existing macro through backend.upsertBinding.
        store.beginRecording(forBindingId: "m1")
        await store.waitForPendingCommand()
        XCTAssertTrue(store.renderState.chrome.isDockRecordActive)
        XCTAssertEqual(store.renderState.macrosTab.rows[0].recordButtonTitle, "…")

        let captured = KeybindTrigger(scope: .global, key: "f17", modifiers: ["cmd"], gesture: .singleTap)
        backend.push { snap in
            snap.capture = MacrosStudioCaptureSnapshot(isActive: false, captured: captured)
        }
        await store.waitForPendingCommand()
        XCTAssertFalse(store.renderState.chrome.isDockRecordActive)
        XCTAssertEqual(backend.upsertedBindings.last?.id, "m1")
        XCTAssertEqual(backend.upsertedBindings.last?.key, "f17")
        XCTAssertEqual(store.renderState.chrome.feedbackTone, .ok)

        // Host shell effects route strictly through MacrosStudioBackend.
        XCTAssertTrue(store.copyMacro(id: "m1"))
        XCTAssertEqual(backend.copiedStrings.count, 1)
        store.revealVault()
        XCTAssertEqual(backend.revealVaultCount, 1)

        // Keypad tab & last key readout projection.
        store.selectTab(.keypad)
        XCTAssertEqual(store.renderState.chrome.selectedTab, .keypad)
        XCTAssertEqual(store.renderState.chrome.headerTitle, "KEYPAD")
        backend.push { snap in
            snap.lastKeyEventText = MacrosStudioDaemonSnapshot.formatObservedInput(
                UnifiedInputEvent(source: .hidKeypad, key: "z", phase: .down, timestampMs: 1, deviceVid: 0x31E3, devicePid: 0x1512, deviceName: "UwU")
            )
        }
        XCTAssertTrue(store.renderState.keypadTab.lastKeyEventText.contains("down"))
    }
}
