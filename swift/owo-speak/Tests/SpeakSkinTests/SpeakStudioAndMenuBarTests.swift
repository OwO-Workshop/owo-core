import AppKit
import CryptoKit
import Darwin
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
import SpeakSkin
import XCTest

final class SpeakStudioAndMenuBarTests: XCTestCase {
    private func makeTempDir(_ prefix: String) throws -> URL {
        let dir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    private func makeTestStack(
        tmpDir: URL,
        standalone: @escaping @Sendable () -> Bool = { true },
        initialSkin: String = "native-minimal",
        skinGuard: SpeakSkinGuard = SpeakSkinGuard(runtimeNativeMinimalOnly: false, environment: [:])
    ) throws -> (vault: SpeakVault, controller: SpeakController, registry: SpeakSkinRegistry, dispatcher: SpeakServiceDispatcher, lkgURL: URL) {
        let vaultRoot = tmpDir.appendingPathComponent("vault", isDirectory: true)
        let lkgURL = vaultRoot.appendingPathComponent("lkg-config.json", isDirectory: false)
        let capturesDir = tmpDir.appendingPathComponent("captures", isDirectory: true)
        let keyStore = InMemoryKeyStore()
        let vault = try SpeakVault(rootDirectory: vaultRoot, encrypt: false, keyStore: keyStore)
        let clock = ManualSpeakClock(initialMs: 1_000)
        let hardMute = HardMuteCoordinator(broker: StubStudioOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let audio = FixtureAudioCaptureSource()
        let asr = StubStudioASREngine()
        let controller = SpeakController(
            vault: vault,
            hardMute: hardMute,
            audioSource: audio,
            asrEngine: asr,
            clock: clock
        )
        let registry = SpeakSkinRegistry(initialSkin: initialSkin, skinGuard: skinGuard)
        let injector = SpeakInputInjector(controller: controller, skinRegistry: registry, fixtureAudio: audio)
        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: registry,
            injector: injector,
            capturesRoot: capturesDir,
            lkgConfigURL: lkgURL,
            initialConfig: SpeakRuntimeConfig(skin: initialSkin)
        )
        SpeakTestPlanes.bind(dispatcher, SpeakFakeControlPlane(standaloneProvider: standalone))
        return (vault, controller, registry, dispatcher, lkgURL)
    }

    @MainActor
    func testConnectedHistoryPaginatesAndIsolatesCategoryFailures() async throws {
        let dir = try makeTempDir("speak-paging")
        defer { try? FileManager.default.removeItem(at: dir) }
        let stack = try makeTestStack(tmpDir: dir, standalone: { false })
        for i in 0..<4 {
            try stack.vault.writeRecord(SpeakRecord(
                id: "row-\(i)", kind: .dictation, text: String(repeating: "a", count: 95_000),
                createdAtMs: 1, durationMs: 2
            ))
        }
        let actions = SpeakUIActions(dispatcher: stack.dispatcher) { request in
            if request.action == "meeting_list" { throw TestRoute.Failure.rejected }
            let reply = try stack.dispatcher.dispatchRequest(method: "service.call", params: JSONValue.fromEncodable(request))
            XCTAssertLessThan(try JSONValue.object(reply).encodeUTF8().count, OwoCtlConstants.maxFrameBytes)
            return reply
        }
        let model = SpeakStudioViewModel(
            actions: actions, skin: NativeMinimalSkin(), config: .defaultConfig,
            onUpdateSetting: { _, _ in .defaultConfig }
        )
        await model.refreshVault()
        XCTAssertEqual(model.dictations.map(\.id), ["row-3", "row-2", "row-1", "row-0"])
        XCTAssertTrue(model.lastErrorMessage?.contains("Meetings") == true)
    }

    @MainActor
    func testConnectedUIUsesOwnerAndNeverReplaysRejectedOrTimedOutActions() async throws {
        let dir = try makeTempDir("speak-routing")
        defer { try? FileManager.default.removeItem(at: dir) }
        let route = TestRoute()
        let local = try makeTestStack(tmpDir: dir.appendingPathComponent("ui"), standalone: { route.offline })
        let owner = try makeTestStack(tmpDir: dir.appendingPathComponent("owner"))
        let client = SpeakUIActions(dispatcher: local.dispatcher) { request in
            try route.forward(request, owner: owner.dispatcher)
        }
        let record = SpeakRecord(id: "one", kind: .dictation, text: "fixture", createdAtMs: 1, durationMs: 2)
        try local.vault.writeRecord(record)
        try owner.vault.writeRecord(record)
        let vm = SpeakStudioViewModel(
            actions: client, skin: NativeMinimalSkin(), config: .defaultConfig,
            onUpdateSetting: { _, _ in .defaultConfig }
        )
        await vm.refreshVault()
        XCTAssertEqual(vm.dictations, [record])
        XCTAssertEqual(route.calls, ["dictation_list", "meeting_list", "snippet_list"])
        route.failure = .rejected
        let rejected = await vm.deleteDictation(id: record.id)
        XCTAssertFalse(rejected)
        XCTAssertTrue(try owner.vault.listRecords(kind: .dictation).contains(record))
        route.failure = .afterCommit
        let timedOut = await vm.deleteDictation(id: record.id)
        XCTAssertFalse(timedOut)
        XCTAssertTrue(try owner.vault.listRecords(kind: .dictation).isEmpty)
        XCTAssertEqual(try local.vault.listRecords(kind: .dictation), [record])
        XCTAssertEqual(route.calls.filter { $0 == "dictation_delete" }.count, 2)
        XCTAssertNotNil(vm.lastErrorMessage)

        route.failure = nil
        route.offline = true
        _ = try client.call("dictation_start")
        XCTAssertTrue(local.controller.currentState.isListening)
        _ = try client.call("dictation_cancel")
        XCTAssertFalse(local.controller.currentState.isListening)
        route.offline = false
        _ = try client.call("dictation_start")
        XCTAssertTrue(owner.controller.currentState.isListening)
        XCTAssertFalse(local.controller.currentState.isListening)
        _ = try client.call("dictation_cancel")
        _ = try client.call("meeting_start")
        XCTAssertNotNil(owner.controller.currentMeeting)
        _ = try client.call("meeting_stop", ["override_text": .string("fixture")])
        await vm.refreshVault()
        let meeting = try XCTUnwrap(vm.meetings.first)
        let deleted = await vm.deleteMeeting(id: meeting.id)
        XCTAssertTrue(deleted)
        XCTAssertTrue(vm.meetings.isEmpty)
        XCTAssertEqual(route.calls.filter { $0 == "dictation_start" }.count, 1)
    }

    private final class TestRoute: @unchecked Sendable {
        enum Failure: Error { case rejected, afterCommit }
        private let lock = NSLock()
        private var history: [String] = []
        private var disconnected = false
        private var fault: Failure?
        var offline: Bool {
            get { lock.withLock { disconnected } }
            set { lock.withLock { disconnected = newValue } }
        }
        var failure: Failure? {
            get { lock.withLock { fault } }
            set { lock.withLock { fault = newValue } }
        }
        var calls: [String] { lock.withLock { history } }

        func forward(_ request: ServiceCallParams, owner: SpeakServiceDispatcher) throws -> [String: JSONValue] {
            XCTAssertEqual(request.serviceId, "speak")
            lock.withLock { history.append(request.action) }
            if failure == .rejected { throw Failure.rejected }
            let result = try owner.dispatchRequest(method: "service.call", params: JSONValue.fromEncodable(request))
            if failure == .afterCommit {
                offline = true
                throw Failure.afterCommit
            }
            return result
        }
    }

    @MainActor
    func testStudioNavigationOrderAndStrictLayoutInvariant() throws {
        XCTAssertEqual(
            SpeakStudioLayout.navigationOrder.map(\.rawValue),
            ["dictations", "meetings", "snippets", "settings"]
        )
        XCTAssertEqual(
            SpeakStudioViewModel.navigationOrder.map(\.rawValue),
            ["dictations", "meetings", "snippets", "settings"]
        )

        let layout = SpeakStudioLayout()
        XCTAssertEqual(layout.width, 660)
        XCTAssertEqual(layout.height, 462)
        XCTAssertEqual(layout.leftRail.width, 172)
        XCTAssertEqual(
            layout.navItems.map(\.id),
            ["nav_dictations", "nav_meetings", "nav_snippets", "nav_settings"]
        )

        // All 5 Boring palettes and 10 Fun biomes produce identical layout geometry.
        for palette in SpeakBoringPaletteID.allCases {
            let boring = NativeMinimalSkin(palette: palette)
            XCTAssertEqual(boring.themeTokens, SpeakThemeTokens.boring(palette))
            let prims = SpeakOffscreenRenderer.renderStudioPanelPrimitives(
                skin: boring,
                layout: layout,
                snapshot: SpeakStudioCaptureSnapshot()
            )
            let texts = prims.compactMap { prim -> String? in
                if case .text(_, _, _, _, let content, _, _, _, _, _) = prim { return content }
                return nil
            }
            XCTAssertFalse(
                texts.contains(where: { $0.localizedCaseInsensitiveContains("owo") || $0.localizedCaseInsensitiveContains("buddy") }),
                "Boring studio palette \(palette.rawValue) must omit OwO/Buddy jargon: \(texts)"
            )
        }

        for biome in SpeakBiomeID.allCases {
            let fun = PixelBiomeSkin(biome: biome)
            XCTAssertEqual(fun.themeTokens, SpeakThemeTokens.fun(biome))
            let prims = SpeakOffscreenRenderer.renderStudioPanelPrimitives(
                skin: fun,
                layout: layout,
                snapshot: SpeakStudioCaptureSnapshot()
            )
            XCTAssertFalse(prims.isEmpty)
        }
    }

    @MainActor
    func testStudioViewModelCopyDeleteAndAddSnippet() async throws {
        let tmpDir = try makeTempDir("owo-studio-vm")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let stack = try makeTestStack(tmpDir: tmpDir)

        try stack.vault.writeRecord(SpeakRecord(id: "d-old", kind: .dictation, text: "First note", createdAtMs: 1_700_000_000_000, durationMs: 1_100))
        try stack.vault.writeRecord(SpeakRecord(id: "d-new", kind: .dictation, text: "Newest dictation", createdAtMs: 1_700_000_005_000, durationMs: 2_300))
        try stack.vault.writeRecord(SpeakRecord(id: "m-old", kind: .meeting, text: "Standup 1", createdAtMs: 1_700_000_001_000, durationMs: 60_000))
        try stack.vault.writeRecord(SpeakRecord(id: "m-new", kind: .meeting, text: "Design review transcript", createdAtMs: 1_700_000_009_000, durationMs: 120_000))

        var copiedValues: [String] = []
        var mutations = 0
        let vm = SpeakStudioViewModel(
            actions: SpeakUIActions(dispatcher: stack.dispatcher) { _ in throw OwoCtlError.invalidParams("unexpected RPC") },
            skin: NativeMinimalSkin(),
            config: stack.dispatcher.latestConfig,
            permissionsProvider: { SpeakPermissionsSnapshot(micGranted: true, speechGranted: true, accessibilityTrusted: false) },
            copyToClipboard: { text in
                copiedValues.append(text)
                return true
            },
            onVaultMutated: { mutations += 1 },
            onUpdateSetting: { key, value in
                try stack.dispatcher.applyLocalUserSetting(key: key, value: value)
            }
        )

        await vm.refreshVault()
        // Newest-first ordering for dictations and meetings
        XCTAssertEqual(vm.dictations.map(\.id), ["d-new", "d-old"])
        XCTAssertEqual(vm.meetings.map(\.id), ["m-new", "m-old"])

        // Dictation Copy & Delete
        XCTAssertTrue(vm.copyDictation(id: "d-new"))
        XCTAssertEqual(copiedValues.last, "Newest dictation")
        let removedDictation = await vm.deleteDictation(id: "d-old")
        XCTAssertTrue(removedDictation)
        XCTAssertEqual(vm.dictations.map(\.id), ["d-new"])
        XCTAssertEqual(mutations, 1)

        // Meeting Select, Copy & Delete
        vm.toggleRecordSelection(id: "m-new")
        XCTAssertEqual(vm.selectedRecordID, "m-new")
        XCTAssertTrue(vm.copyMeeting(id: "m-new"))
        XCTAssertEqual(copiedValues.last, "Design review transcript")
        let removedMeeting = await vm.deleteMeeting(id: "m-new")
        XCTAssertTrue(removedMeeting)
        XCTAssertEqual(vm.meetings.map(\.id), ["m-old"])
        XCTAssertNil(vm.selectedRecordID)
        XCTAssertEqual(mutations, 2)

        // Snippets Add, Copy & Delete
        let invalid = await vm.addSnippet(trigger: "   ", expansion: "ignored")
        XCTAssertNil(invalid)
        XCTAssertNotNil(vm.lastErrorMessage)

        let addedRecord = await vm.addSnippet(trigger: "my email", expansion: "hello@example.com")
        let added = try XCTUnwrap(addedRecord)
        XCTAssertEqual(vm.snippets.map(\.id), [added.id])
        XCTAssertEqual(mutations, 3)

        XCTAssertTrue(vm.copySnippet(id: added.id))
        XCTAssertEqual(copiedValues.last, "hello@example.com")

        let removedSnippet = await vm.deleteSnippet(id: added.id)
        XCTAssertTrue(removedSnippet)
        XCTAssertTrue(vm.snippets.isEmpty)
        XCTAssertEqual(mutations, 4)
    }

    @MainActor
    func testStudioDictationMeetingTransitionsAndPinToggle() async throws {
        let tmpDir = try makeTempDir("owo-studio-pin")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let stack = try makeTestStack(tmpDir: tmpDir)

        var dictationToggles = 0
        var meetingToggles = 0
        let vm = SpeakStudioViewModel(
            actions: SpeakUIActions(dispatcher: stack.dispatcher) { _ in throw OwoCtlError.invalidParams("unexpected RPC") },
            skin: NativeMinimalSkin(),
            config: stack.dispatcher.latestConfig,
            permissionsProvider: { SpeakPermissionsSnapshot(micGranted: true, speechGranted: true, accessibilityTrusted: true) },
            copyToClipboard: { _ in true },
            onToggleDictation: { dictationToggles += 1 },
            onToggleMeeting: { meetingToggles += 1 },
            onUpdateSetting: { key, value in
                try stack.dispatcher.applyLocalUserSetting(key: key, value: value)
            }
        )
        let windowController = SpeakStudioWindowController(viewModel: vm)

        XCTAssertEqual(windowController.windowFrame.size, NSSize(width: 660, height: 462))
        XCTAssertFalse(vm.isPinned)
        XCTAssertEqual(windowController.windowLevel, .normal)

        // Pin toggle: .normal -> .floating -> .normal
        XCTAssertEqual(windowController.togglePin(), .floating)
        XCTAssertTrue(vm.isPinned)
        XCTAssertEqual(windowController.windowLevel, .floating)

        XCTAssertEqual(windowController.togglePin(), .normal)
        XCTAssertFalse(vm.isPinned)
        XCTAssertEqual(windowController.windowLevel, .normal)

        // Idle -> Start Dictation allowed
        XCTAssertEqual(vm.dictationButtonTitle, "Start Dictation (⌘⇧D)")
        XCTAssertEqual(vm.meetingButtonTitle, "Start Meeting")
        vm.toggleDictation()
        XCTAssertEqual(dictationToggles, 1)

        // Listening (dictation): End Dictation shown, Start Meeting blocked
        vm.apply(state: .listening(rmsBands: [0.3], elapsedMs: 1_500, activeTarget: "studio"), activeMeeting: nil)
        XCTAssertTrue(vm.isDictating)
        XCTAssertFalse(vm.isRecordingMeeting)
        XCTAssertEqual(vm.dictationButtonTitle, "End Dictation")
        XCTAssertFalse(vm.canToggleMeeting)
        vm.toggleMeeting()
        XCTAssertEqual(meetingToggles, 0)

        // Transition to Done refreshes newly persisted vault record
        try stack.vault.writeRecord(SpeakRecord(id: "d-fresh", kind: .dictation, text: "Freshly saved", createdAtMs: 1_700_000_100_000, durationMs: 1_500))
        let loaded = expectation(description: "done reloads records")
        vm.onDidChange = { if !vm.dictations.isEmpty { loaded.fulfill() } }
        vm.apply(state: .done(charCount: 13, inserted: true), activeMeeting: nil)
        await fulfillment(of: [loaded], timeout: 2)
        vm.onDidChange = nil
        XCTAssertEqual(vm.dictations.map(\.id), ["d-fresh"])

        // Idle -> Meeting active: End Meeting shown with MM:SS, Start Dictation blocked
        vm.apply(state: .idle, activeMeeting: nil)
        vm.toggleMeeting()
        XCTAssertEqual(meetingToggles, 1)

        let mtg = MeetingSession(id: "mtg-1", title: "Local Meeting", startedAtMs: 1_700_000_200_000)
        vm.apply(state: .listening(rmsBands: [0.5], elapsedMs: 125_000, activeTarget: "meeting:Local Meeting"), activeMeeting: mtg)
        XCTAssertTrue(vm.isRecordingMeeting)
        XCTAssertEqual(vm.meetingButtonTitle, "End Meeting")
        XCTAssertEqual(vm.meetingElapsedMMSS, "02:05")
        XCTAssertFalse(vm.canToggleDictation)
        vm.toggleDictation()
        XCTAssertEqual(dictationToggles, 1)
    }

    @MainActor
    func testStudioSingleClickToggleRecoversHiddenPanelAndRespectsFocus() throws {
        let tmpDir = try makeTempDir("owo-studio-toggle")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let stack = try makeTestStack(tmpDir: tmpDir)

        @MainActor final class ToggleProbe {
            var panelVisible = false
            var appActive = false
            var openRefreshCount = 0
        }
        let probe = ToggleProbe()
        func makeVM() -> SpeakStudioViewModel {
            SpeakStudioViewModel(
                actions: SpeakUIActions(dispatcher: stack.dispatcher) { _ in throw OwoCtlError.invalidParams("unexpected RPC") },
                skin: NativeMinimalSkin(),
                config: stack.dispatcher.latestConfig,
                permissionsProvider: {
                    probe.openRefreshCount += 1
                    return SpeakPermissionsSnapshot(micGranted: true, speechGranted: true, accessibilityTrusted: true)
                },
                onUpdateSetting: { key, value in
                    try stack.dispatcher.applyLocalUserSetting(key: key, value: value)
                }
            )
        }

        // 1. Live NSPanel must not hide on app deactivation, and stale viewModel.isVisible == true
        // while real panel.isVisible == false must open on click 1 instead of closing.
        let realVM = makeVM()
        let realController = SpeakStudioWindowController(viewModel: realVM, isAppActive: { true })
        XCTAssertFalse(realController.hidesOnDeactivate)
        XCTAssertFalse(realController.isPanelVisible)
        realVM.setVisible(true)
        let refreshesBeforeRealToggle = probe.openRefreshCount
        realController.toggle(activateApp: false)
        XCTAssertTrue(realController.isVisible)
        XCTAssertGreaterThan(probe.openRefreshCount, refreshesBeforeRealToggle)
        realController.close()
        XCTAssertFalse(realController.isVisible)

        // 2. Deterministic toggle state matrix with injectable visibility & app-active predicates.
        let vm = makeVM()
        let controller = SpeakStudioWindowController(
            viewModel: vm,
            isPanelVisible: { probe.panelVisible },
            isAppActive: { probe.appActive }
        )
        XCTAssertFalse(controller.hidesOnDeactivate)

        // Click 1 while hidden -> opens.
        let refreshesBeforeInitialOpen = probe.openRefreshCount
        controller.toggle(activateApp: false)
        XCTAssertTrue(controller.isVisible)
        XCTAssertGreaterThan(probe.openRefreshCount, refreshesBeforeInitialOpen)

        // Simulated OS hide (panel.isVisible == false despite stale viewModel.isVisible == true) -> click 1 opens.
        probe.panelVisible = false
        probe.appActive = true
        let refreshesBeforeRecovery = probe.openRefreshCount
        controller.toggle(activateApp: false)
        XCTAssertTrue(controller.isVisible)
        XCTAssertGreaterThan(probe.openRefreshCount, refreshesBeforeRecovery)

        // Visible & unfocused (unpinned) -> click 1 raises via open(), does not close.
        probe.panelVisible = true
        probe.appActive = false
        XCTAssertFalse(vm.isPinned)
        let refreshesBeforeRaise = probe.openRefreshCount
        controller.toggle(activateApp: false)
        XCTAssertTrue(controller.isVisible)
        XCTAssertGreaterThan(probe.openRefreshCount, refreshesBeforeRaise)

        // Visible & active -> click 1 closes.
        probe.appActive = true
        let refreshesBeforeActiveClose = probe.openRefreshCount
        controller.toggle(activateApp: false)
        XCTAssertFalse(controller.isVisible)
        XCTAssertEqual(probe.openRefreshCount, refreshesBeforeActiveClose)

        // Visible & pinned while app inactive -> click 1 closes floating Studio panel.
        probe.panelVisible = false
        probe.appActive = false
        controller.toggle(activateApp: false)
        XCTAssertTrue(controller.isVisible)
        probe.panelVisible = true
        _ = controller.togglePin()
        XCTAssertTrue(vm.isPinned)
        controller.toggle(activateApp: false)
        XCTAssertFalse(controller.isVisible)

        // OS windowWillClose syncs viewModel.isVisible back to false.
        controller.open(activateApp: false)
        XCTAssertTrue(controller.isVisible)
        controller.windowWillClose(Notification(name: NSWindow.willCloseNotification))
        XCTAssertFalse(controller.isVisible)
    }

    @MainActor
    func testStudioSettingsSyncAndNativeMinimalOnlyGuard() throws {
        let tmpDir = try makeTempDir("owo-studio-settings")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let stack = try makeTestStack(tmpDir: tmpDir)

        let vm = SpeakStudioViewModel(
            actions: SpeakUIActions(dispatcher: stack.dispatcher) { _ in throw OwoCtlError.invalidParams("unexpected RPC") },
            skin: stack.registry.currentSkin,
            config: stack.dispatcher.latestConfig,
            isNativeMinimalOnlyEnforced: stack.registry.isNativeMinimalOnlyEnforced,
            permissionsProvider: { SpeakPermissionsSnapshot(micGranted: true, speechGranted: false, accessibilityTrusted: true) },
            onUpdateSetting: { key, value in
                try stack.dispatcher.applyLocalUserSetting(key: key, value: value)
            },
            onUpdateDisplayBiome: { biome in
                try stack.dispatcher.applyGlobalDisplayBiome(biome)
            }
        )

        XCTAssertTrue(vm.updateSetting(key: "speak.position", value: .string("top")))
        XCTAssertTrue(vm.updateSetting(key: "speak.auto_paste", value: .bool(false)))
        XCTAssertTrue(vm.updateSetting(key: "speak.encrypt", value: .bool(true)))
        XCTAssertTrue(vm.updateSetting(key: "speak.compute_units", value: .string("cpuAndGPU")))
        XCTAssertFalse(vm.updateSetting(key: "speak.skin", value: .string("pixel-biome")))
        if SpeakSkinGuard.isCompileTimeNativeMinimalOnly {
            XCTAssertEqual(vm.availableDisplayBiomes, BiomeCatalog.canonicalColorSchemeIDs)
            XCTAssertFalse(vm.updateDisplayBiome("cyber-arcade"))
            XCTAssertTrue(vm.updateDisplayBiome("graphite"))
        } else {
            XCTAssertEqual(vm.availableDisplayBiomes.count, 15)
            XCTAssertTrue(vm.updateDisplayBiome("cyber-arcade"))
        }

        let lkg = try XCTUnwrap(SpeakRuntimeConfig.loadLKG(from: stack.lkgURL))
        XCTAssertEqual(lkg.panelPosition, "top")
        XCTAssertFalse(lkg.autoPaste)
        XCTAssertTrue(lkg.encrypt)
        XCTAssertTrue(stack.vault.isEncryptionEnabled)
        XCTAssertEqual(lkg.computeUnits, "cpuAndGPU")
        XCTAssertEqual(lkg.displayBiome, SpeakSkinGuard.isCompileTimeNativeMinimalOnly ? "minimal" : "cyber-arcade")
        if SpeakSkinGuard.isCompileTimeNativeMinimalOnly {
            XCTAssertEqual(lkg.displayColorScheme, "graphite")
        }
        XCTAssertNil(lkg.skinOverride)
        XCTAssertEqual(
            Set(lkg.standaloneDirtyKeys),
            ["speak.position", "speak.auto_paste", "speak.encrypt", "speak.compute_units"]
        )

        let expectedSkin: SpeakSkinID = SpeakSkinGuard.isCompileTimeNativeMinimalOnly ? .nativeMinimal : .pixelBiome
        XCTAssertEqual(stack.registry.currentSkin.id, expectedSkin)

        // Runtime native_minimal_only restricts available themes to the 5 canonical Biome #1 color schemes, forces minimal skin, and blocks pixel biomes.
        XCTAssertTrue(vm.updateSetting(key: "speak.native_minimal_only", value: .bool(true)))
        vm.apply(config: stack.dispatcher.latestConfig, isNativeMinimalOnlyEnforced: stack.registry.isNativeMinimalOnlyEnforced)
        XCTAssertTrue(stack.registry.isNativeMinimalOnlyEnforced)
        XCTAssertEqual(stack.registry.currentSkin.id, .nativeMinimal)
        XCTAssertEqual(vm.availableDisplayBiomes, BiomeCatalog.canonicalColorSchemeIDs)
        XCTAssertTrue(vm.updateDisplayBiome("nord-clean"))
        XCTAssertFalse(vm.updateDisplayBiome("cyber-arcade"))
        XCTAssertEqual(stack.dispatcher.latestConfig.displayBiome, "minimal")
        XCTAssertEqual(stack.dispatcher.latestConfig.displayColorScheme, "nord-clean")
        XCTAssertEqual(stack.registry.currentPalette, .nordClean)

        // Studio Settings Theme NSPopUpButton updates on same-family minimal biome switch (nord-clean -> paper-light)
        // and reverts selection cleanly when onUpdateDisplayBiome throws.
        let popupVM = SpeakStudioViewModel(
            actions: SpeakUIActions(dispatcher: stack.dispatcher) { _ in throw OwoCtlError.invalidParams("unexpected RPC") },
            skin: stack.registry.currentSkin,
            config: stack.dispatcher.latestConfig,
            isNativeMinimalOnlyEnforced: stack.registry.isNativeMinimalOnlyEnforced,
            permissionsProvider: { SpeakPermissionsSnapshot(micGranted: true, speechGranted: true, accessibilityTrusted: true) },
            onUpdateSetting: { key, value in try stack.dispatcher.applyLocalUserSetting(key: key, value: value) },
            onUpdateDisplayBiome: { biome in
                if biome == "graphite" {
                    throw OwoCtlError.ioError(context: "config.set", code: EPIPE, message: "simulated write error")
                }
                return try stack.dispatcher.applyGlobalDisplayBiome(biome)
            }
        )
        popupVM.selectTab(.settings)
        let popupController = SpeakStudioWindowController(viewModel: popupVM)
        func findThemePopup(in root: NSView) -> NSPopUpButton? {
            if let popup = root as? NSPopUpButton { return popup }
            for sub in root.subviews {
                if let found = findThemePopup(in: sub) { return found }
            }
            return nil
        }
        let contentRoot = try XCTUnwrap(popupController.windowContentView)
        let initialPopup = try XCTUnwrap(findThemePopup(in: contentRoot))
        XCTAssertEqual(initialPopup.selectedItem?.representedObject as? String, "nord-clean")

        XCTAssertTrue(popupVM.updateDisplayBiome("paper-light"))
        let updatedPopup = try XCTUnwrap(findThemePopup(in: contentRoot))
        XCTAssertEqual(updatedPopup.selectedItem?.representedObject as? String, "paper-light")

        // Simulate user picking "graphite" when the write fails -> popup must revert to "paper-light".
        let graphiteIdx = try XCTUnwrap(popupVM.availableDisplayBiomes.firstIndex(of: "graphite"))
        updatedPopup.selectItem(at: graphiteIdx)
        if let action = updatedPopup.action {
            _ = updatedPopup.target?.perform(action, with: updatedPopup)
        }
        XCTAssertEqual(popupVM.config.displayBiome, "minimal")
        XCTAssertEqual(popupVM.config.displayColorScheme, "paper-light")
        XCTAssertEqual(updatedPopup.selectedItem?.representedObject as? String, "paper-light")
    }

    @MainActor
    func testMenuWaveformHasFiveSeparatePeaksAndClearRecordingBadge() throws {
        let listening = SpeakState.listening(rmsBands: [0.5], elapsedMs: 65_000, activeTarget: "fixture")
        let meeting = MeetingSession(id: "fixture", title: "Sync", startedAtMs: 0)
        let skins: [any SpeakSkin] = [
            NativeMinimalSkin(palette: .paperLight), NativeMinimalSkin(reduceMotion: true),
            PixelBiomeSkin(biome: .cyberArcade),
        ]
        for skin in skins {
            for scale in [1, 2] {
                let pixels = 16 * scale
                let presentations = [
                    SpeakStatusBarPresentation.resolve(state: .idle, activeMeeting: nil, skin: skin),
                    SpeakStatusBarPresentation.resolve(state: listening, activeMeeting: nil, skin: skin),
                    SpeakStatusBarPresentation.resolve(state: listening, activeMeeting: meeting, skin: skin),
                ]
                for presentation in presentations {
                    let image = SpeakStatusItemController.renderGlyphImage(presentation: presentation, pulseHigh: true)
                    let bitmap = try XCTUnwrap(NSBitmapImageRep(
                        bitmapDataPlanes: nil, pixelsWide: pixels, pixelsHigh: pixels,
                        bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                        colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
                    ))
                    bitmap.size = image.size
                    let context = try XCTUnwrap(NSGraphicsContext(bitmapImageRep: bitmap))
                    NSGraphicsContext.saveGraphicsState()
                    NSGraphicsContext.current = context
                    image.draw(in: CGRect(origin: .zero, size: image.size))
                    NSGraphicsContext.restoreGraphicsState()
                    func opaque(_ x: Int, _ y: Int) throws -> Bool {
                        try XCTUnwrap(bitmap.colorAt(x: x * scale, y: y * scale)).alphaComponent > 0.5
                    }
                    // A 2 pt stroke every 3 pt, with clear gutters and equal side margins.
                    let row = try (0..<16).filter { try opaque($0, 8) }
                    XCTAssertEqual(row, [1, 2, 4, 5, 7, 8, 10, 11, 13, 14])
                    XCTAssertTrue(try opaque(7, 4))
                    XCTAssertFalse(try opaque(1, 3))
                    XCTAssertEqual(try opaque(13, 2), presentation.indicator != .idle)
                    if presentation.indicator != .idle {
                        XCTAssertFalse(try opaque(13, 6))
                    }
                    if presentation.indicator == .meeting {
                        let dim = SpeakStatusItemController.renderGlyphImage(presentation: presentation, pulseHigh: false)
                        XCTAssertEqual(image.tiffRepresentation == dim.tiffRepresentation, presentation.reduceMotion)
                    }
                }
            }
        }
    }

    @MainActor
    func testStatusItemGlyphsStatesAndMinimalRescueMenu() {
        var toggleStudioCount = 0
        let controller = SpeakStatusItemController(
            skin: NativeMinimalSkin(),
            installStatusItem: false,
            onToggleStudioWindow: { toggleStudioCount += 1 }
        )

        XCTAssertEqual(controller.currentPresentation.indicator, .idle)
        XCTAssertNil(controller.currentPresentation.compactTimerText)
        XCTAssertEqual(controller.currentGlyphImage.size, NSSize(width: 16, height: 16))
        XCTAssertTrue(controller.currentGlyphImage.isTemplate)

        // Left-click toggles Studio Window
        controller.triggerLeftClick()
        XCTAssertEqual(toggleStudioCount, 1)

        // Minimal 4-item rescue menu in exact order
        let idleMenu = controller.buildRescueMenu()
        XCTAssertEqual(
            idleMenu.items.map(\.title),
            ["Start Dictation (⌘⇧D)", "Start Meeting", "Open OwO Speak", "Quit"]
        )

        // Listening state
        controller.apply(state: .listening(rmsBands: [0.4], elapsedMs: 3_000, activeTarget: "hotkey:cmd_shift_d"), activeMeeting: nil)
        XCTAssertEqual(controller.currentPresentation.indicator, .listening)
        XCTAssertNil(controller.currentPresentation.compactTimerText)
        XCTAssertFalse(controller.currentGlyphImage.isTemplate)
        XCTAssertEqual(
            controller.buildRescueMenu().items.map(\.title),
            ["End Dictation (⌘⇧D)", "Start Meeting", "Open OwO Speak", "Quit"]
        )

        // Recording Meeting state shows live MM:SS timer and pulses red dot
        let meeting = MeetingSession(id: "mtg-live", title: "Sync", startedAtMs: 1_700_000_000_000)
        controller.apply(state: .listening(rmsBands: [0.5], elapsedMs: 65_000, activeTarget: "meeting:Sync"), activeMeeting: meeting)
        XCTAssertEqual(controller.currentPresentation.indicator, .meeting)
        XCTAssertEqual(controller.currentPresentation.compactTimerText, "01:05")
        XCTAssertFalse(controller.currentGlyphImage.isTemplate)
        XCTAssertEqual(
            controller.buildRescueMenu().items.map(\.title),
            ["Start Dictation (⌘⇧D)", "End Meeting", "Open OwO Speak", "Quit"]
        )

        // Top menu-bar icon remains strictly Boring (minimalist monochrome template waveform) even under Fun skins.
        controller.apply(state: .idle, activeMeeting: nil)
        let boringIdleTIFF = controller.currentGlyphImage.tiffRepresentation
        controller.apply(skin: PixelBiomeSkin(biome: .cyberArcade))
        XCTAssertTrue(controller.currentPresentation.isFunSkin)
        XCTAssertTrue(controller.currentGlyphImage.isTemplate)
        XCTAssertNotNil(boringIdleTIFF)
        XCTAssertEqual(controller.currentGlyphImage.tiffRepresentation, boringIdleTIFF)
    }

    func testOfficialAppIconResolvesFromBundleAndFallback() throws {
        // Programmatic fallback (used during raw CLI/dev launches outside OwO Speak.app) matches official pixel-head spec.
        let fallback = SpeakAppIcon.renderOfficialFallbackIcon(size: NSSize(width: 256, height: 256))
        XCTAssertEqual(fallback.size, NSSize(width: 256, height: 256))
        XCTAssertFalse(fallback.isTemplate)
        let rep = try XCTUnwrap(fallback.representations.first as? NSBitmapImageRep)
        XCTAssertEqual(rep.pixelsWide, 256)
        XCTAssertEqual(rep.pixelsHigh, 256)
        // Outer corner is transparent; tile interior is #141923; pixel-head body is #cbd5e1.
        let corner = try XCTUnwrap(rep.colorAt(x: 2, y: 2))
        XCTAssertEqual(corner.alphaComponent, 0.0, accuracy: 0.01)
        let tile = try XCTUnwrap(rep.colorAt(x: 50, y: 128))
        XCTAssertEqual(tile.alphaComponent, 1.0, accuracy: 0.01)
        XCTAssertLessThan(tile.redComponent, 0.15)
        let head = try XCTUnwrap(rep.colorAt(x: 128, y: 128))
        XCTAssertEqual(head.alphaComponent, 1.0, accuracy: 0.01)
        XCTAssertGreaterThan(head.redComponent, 0.70)

        // Bundle resolution loads AppIcon.icns when present and falls back cleanly when missing.
        let tmpDir = try makeTempDir("owo-appicon-bundle")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let emptyBundleURL = tmpDir.appendingPathComponent("Empty.bundle", isDirectory: true)
        try FileManager.default.createDirectory(at: emptyBundleURL, withIntermediateDirectories: true)
        let emptyBundle = try XCTUnwrap(Bundle(url: emptyBundleURL))
        let resolvedFallback = SpeakAppIcon.resolveApplicationIcon(bundle: emptyBundle)
        XCTAssertEqual(resolvedFallback.size, SpeakAppIcon.defaultFallbackSize)
        XCTAssertFalse(resolvedFallback.isTemplate)

        let iconBundleURL = tmpDir.appendingPathComponent("WithIcon.bundle", isDirectory: true)
        let resourcesURL = iconBundleURL.appendingPathComponent("Contents/Resources", isDirectory: true)
        try FileManager.default.createDirectory(at: resourcesURL, withIntermediateDirectories: true)
        let repoIconURL = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("Packaging/AppIcon.icns")
        try FileManager.default.copyItem(at: repoIconURL, to: resourcesURL.appendingPathComponent("AppIcon.icns"))
        let iconBundle = try XCTUnwrap(Bundle(url: iconBundleURL))
        let resolvedBundled = SpeakAppIcon.resolveApplicationIcon(bundle: iconBundle)
        XCTAssertGreaterThan(resolvedBundled.size.width, 0)
        XCTAssertGreaterThan(resolvedBundled.size.height, 0)
        XCTAssertFalse(resolvedBundled.isTemplate)
    }

    @MainActor
    func testDispatcherPanelOpenCloseRPCsAndSpeakPanelCapture() throws {
        let tmpDir = try makeTempDir("owo-panel-rpc")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let stack = try makeTestStack(tmpDir: tmpDir)

        try stack.vault.writeRecord(SpeakRecord(id: "d-1", kind: .dictation, text: "Hello from studio", createdAtMs: 1_700_000_000_000, durationMs: 900))

        let vm = SpeakStudioViewModel(
            actions: SpeakUIActions(dispatcher: stack.dispatcher) { _ in throw OwoCtlError.invalidParams("unexpected RPC") },
            skin: stack.registry.currentSkin,
            config: stack.dispatcher.latestConfig,
            permissionsProvider: { SpeakPermissionsSnapshot(micGranted: true, speechGranted: true, accessibilityTrusted: true) },
            onUpdateSetting: { key, value in
                try stack.dispatcher.applyLocalUserSetting(key: key, value: value)
            }
        )
        let studioController = SpeakStudioWindowController(viewModel: vm)

        let openExp = expectation(description: "panel_open settings")
        stack.dispatcher.onPanelOpen = SpeakDetachedDispatch.bridgeToMainActorValue { [weak studioController] tab in
            studioController?.open(tab: tab, activateApp: false)
            openExp.fulfill()
        }
        let closeExp = expectation(description: "panel_close")
        stack.dispatcher.onPanelClose = SpeakDetachedDispatch.bridgeToMainActor { [weak studioController] in
            studioController?.close()
            closeExp.fulfill()
        }

        let openReply = try stack.dispatcher.dispatchRequest(
            method: "speak.panel_open",
            params: ["tab": .string("settings")]
        )
        XCTAssertEqual(openReply["open"]?.boolValue, true)
        XCTAssertEqual(openReply["tab"]?.stringValue, "settings")
        wait(for: [openExp], timeout: 2.0)
        XCTAssertTrue(studioController.isVisible)
        XCTAssertEqual(vm.selectedTab, .settings)

        let closeReply = try stack.dispatcher.dispatchRequest(method: "speak.panel_close", params: [:])
        XCTAssertEqual(closeReply["open"]?.boolValue, false)
        wait(for: [closeExp], timeout: 2.0)
        XCTAssertFalse(studioController.isVisible)

        // Offscreen PNG capture for `surface: "speak-panel"` (Boring vs Fun Strict Layout Invariant)
        let capturesDir = tmpDir.appendingPathComponent("panel-captures", isDirectory: true)
        let snapshot = vm.makeCaptureSnapshot()

        let boringCap = try SpeakOffscreenRenderer.capture(
            request: CaptureRequest(surface: "speak-panel", includeLayoutRects: true),
            skin: NativeMinimalSkin(palette: .slateDark),
            state: .idle,
            capturesRoot: capturesDir,
            studioSnapshot: snapshot
        )
        XCTAssertEqual(boringCap.width, 660)
        XCTAssertEqual(boringCap.height, 462)
        XCTAssertEqual(boringCap.skin, "native-minimal")
        XCTAssertEqual(boringCap.displayMode, "boring")
        XCTAssertTrue(OwoCtlValidators.isValidSHA256Hex(boringCap.sha256))

        let pngBytes = try Data(contentsOf: URL(fileURLWithPath: boringCap.pngPath))
        XCTAssertEqual(pngBytes.prefix(8), Data([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]))
        XCTAssertNotNil(pngBytes.range(of: Data("IEND".utf8)))
        var st = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(boringCap.pngPath, &st), 0)
        XCTAssertEqual(st.st_mode & 0o777, 0o600)

        let funCap = try SpeakOffscreenRenderer.capture(
            request: CaptureRequest(surface: "speak-panel", includeLayoutRects: true),
            skin: PixelBiomeSkin(biome: .ancientTemple),
            state: .idle,
            capturesRoot: capturesDir,
            studioSnapshot: snapshot
        )
        XCTAssertEqual(funCap.width, 660)
        XCTAssertEqual(funCap.height, 462)
        XCTAssertEqual(funCap.skin, "pixel-biome")
        XCTAssertEqual(funCap.displayMode, "fun")
        XCTAssertNotEqual(funCap.sha256, boringCap.sha256)
        XCTAssertEqual(funCap.layoutRects, boringCap.layoutRects)

        let rectIDs = try XCTUnwrap(boringCap.layoutRects).map(\.id)
        let navIDs = rectIDs.filter { $0.hasPrefix("nav_") }
        XCTAssertEqual(navIDs, ["nav_dictations", "nav_meetings", "nav_snippets", "nav_settings"])

        // Dispatch `speak.capture` RPC with `surface: "speak-panel"` end-to-end
        let rpcCapture = try stack.dispatcher.dispatchRequest(
            method: "speak.capture",
            params: [
                "surface": .string("speak-panel"),
                "include_layout_rects": .bool(true),
            ]
        )
        XCTAssertEqual(rpcCapture["width"]?.uint64Value, 660)
        XCTAssertEqual(rpcCapture["height"]?.uint64Value, 462)
        XCTAssertTrue(OwoCtlValidators.isValidSHA256Hex(rpcCapture["sha256"]?.stringValue ?? ""))

        // Manifest advertises `speak-panel` capture surface
        let manifest = SpeakController.buildAbilityManifest()
        let panelSurface = manifest.surfaces.first { $0.surface == "speak-panel" }
        XCTAssertEqual(panelSurface?.supportsCapture, true)
    }

    @MainActor
    func testLazySpeakStudioWindowHostDefersInstantiationUntilOpenOrToggleAndSyncsLiveUpdates() throws {
        let tmpDir = try makeTempDir("owo-lazy-studio")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let stack = try makeTestStack(tmpDir: tmpDir)
        let actions = SpeakUIActions(dispatcher: stack.dispatcher) { _ in
            throw OwoCtlError.invalidParams("unexpected RPC")
        }

        var liveSkin: any SpeakSkin = NativeMinimalSkin()
        var liveConfig: SpeakRuntimeConfig = .defaultConfig
        var liveState: SpeakState = .idle

        var createCount = 0
        let host = LazySpeakStudioWindowHost {
            createCount += 1
            let vm = SpeakStudioViewModel(
                actions: actions,
                skin: liveSkin,
                config: liveConfig,
                onUpdateSetting: { _, _ in liveConfig }
            )
            let created = SpeakStudioWindowController(viewModel: vm, isPanelVisible: { vm.isVisible }, isAppActive: { true })
            created.apply(state: liveState, activeMeeting: nil)
            return created
        }

        // Boot + updates while never opened must NOT instantiate SpeakStudioWindowController.
        XCTAssertFalse(host.isInstantiated)
        XCTAssertEqual(createCount, 0)
        host.close()
        host.refreshCameraExtensionStatus()
        liveSkin = PixelBiomeSkin(biome: .cyberArcade)
        liveConfig = SpeakRuntimeConfig(displayBiome: "cyber-arcade")
        liveState = SpeakState.listening(rmsBands: [0.2, 0.3], elapsedMs: 120, activeTarget: "Editor")
        host.apply(config: liveConfig, isNativeMinimalOnlyEnforced: false)
        host.apply(skin: liveSkin)
        host.apply(state: liveState, activeMeeting: nil)
        XCTAssertFalse(host.isInstantiated)
        XCTAssertEqual(createCount, 0)

        // First open(tab:) instantiates once with live state/skin/config and forwards subsequent updates.
        host.open(tab: .settings, activateApp: false)
        XCTAssertTrue(host.isInstantiated)
        XCTAssertEqual(createCount, 1)
        let created = try XCTUnwrap(host.currentController)
        XCTAssertEqual(created.viewModel.selectedTab, .settings)
        XCTAssertEqual(created.viewModel.skin.id, .pixelBiome)
        XCTAssertEqual(created.viewModel.config, liveConfig)
        XCTAssertEqual(created.viewModel.speakState, liveState)
        XCTAssertTrue(created.isVisible)

        let postOpenState: SpeakState = .idle
        host.apply(state: postOpenState, activeMeeting: nil)
        XCTAssertEqual(created.viewModel.speakState, postOpenState)

        // Subsequent open/toggle/close reuse the single instance without re-instantiating.
        host.toggle(activateApp: false)
        XCTAssertFalse(created.isVisible)
        XCTAssertEqual(createCount, 1)
        host.toggle(activateApp: false)
        XCTAssertTrue(created.isVisible)
        XCTAssertEqual(createCount, 1)
        host.close()
        XCTAssertFalse(created.isVisible)

        // Calling toggle() on a fresh uninstantiated host instantiates once and opens immediately.
        var toggleCreateCount = 0
        let toggleHost = LazySpeakStudioWindowHost {
            toggleCreateCount += 1
            let vm = SpeakStudioViewModel(
                actions: actions,
                skin: NativeMinimalSkin(),
                config: .defaultConfig,
                onUpdateSetting: { _, _ in .defaultConfig }
            )
            return SpeakStudioWindowController(viewModel: vm, isPanelVisible: { vm.isVisible }, isAppActive: { true })
        }
        XCTAssertFalse(toggleHost.isInstantiated)
        toggleHost.toggle(activateApp: false)
        XCTAssertTrue(toggleHost.isInstantiated)
        XCTAssertEqual(toggleCreateCount, 1)
        XCTAssertEqual(toggleHost.currentController?.isVisible, true)
        toggleHost.reset()
        XCTAssertFalse(toggleHost.isInstantiated)
    }
}

private final class StubStudioOverlayBroker: HardwareOverlayBroker, @unchecked Sendable {
    func acquireOverlayLease(
        config: OverlayLeaseConfig,
        title: String,
        activeTarget: String?,
        nowMs: UInt64,
        context: CallContext?
    ) throws -> ActiveOverlayLease {
        ActiveOverlayLease(
            leaseId: "stub-\(nowMs)",
            tier: config.tier,
            layer: config.layer,
            audioPolicy: config.audioPolicy,
            acquiredAtMs: nowMs,
            ttlMs: config.ttlMs
        )
    }

    func renewOverlayLease(
        leaseId: String,
        config: OverlayLeaseConfig,
        nowMs: UInt64,
        context: CallContext?
    ) throws -> ActiveOverlayLease {
        ActiveOverlayLease(
            leaseId: leaseId,
            tier: config.tier,
            layer: config.layer,
            audioPolicy: config.audioPolicy,
            acquiredAtMs: nowMs,
            ttlMs: config.ttlMs
        )
    }

    func releaseOverlayLease(leaseId: String, owner: String) throws {}
    func setMuxHardMute(muted: Bool, reason: String, context: CallContext?) throws {}
    func setHardwareHardMute(muted: Bool, reason: String, context: CallContext?) throws {}
    func publishAudioMuteState(muted: Bool, reason: String, leaseId: String?) throws {}
}

private struct StubStudioASREngine: ASREngine {
    let computeUnitsName = "cpuAndNeuralEngine"
    func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        TranscriptionResult(text: "stub transcript", language: language, computeUnits: computeUnitsName, confidence: 1.0)
    }
}
