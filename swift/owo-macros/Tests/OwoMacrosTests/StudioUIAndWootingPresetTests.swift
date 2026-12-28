import AppKit
import Darwin
import Foundation
import XCTest
@testable import OwoCtlSwift
@testable import OwoMacros
@testable import OwoMacrosUI

private final class PresetSpySink: ControlPlaneSink, @unchecked Sendable {
    let clientId: String? = "cli_studio_test"
    private let lock = NSLock()
    var calls: [ServiceCallParams] = []
    var logs: [LogEmitParams] = []

    func emitObservationLog(_ params: LogEmitParams) throws {
        lock.lock()
        logs.append(params)
        lock.unlock()
    }

    func invokeServiceCall(_ params: ServiceCallParams) throws -> [String: JSONValue] {
        lock.lock()
        calls.append(params)
        lock.unlock()
        return ["ok": .bool(true)]
    }

    func snapshot() -> ([ServiceCallParams], [LogEmitParams]) {
        lock.lock()
        defer { lock.unlock() }
        return (calls, logs)
    }
}

private final class MockKeystrokeActionExecutor: MacroActionExecutor, @unchecked Sendable {
    private let lock = NSLock()
    var keystrokes: [(key: String, modifiers: [String])] = []
    var shells: [(command: String, args: [String], cwd: String?)] = []
    var clipboards: [(text: String, autoPaste: Bool)] = []
    var onKeystroke: (@Sendable () -> Void)?

    func executeShellCommand(
        command: String,
        args: [String],
        cwd: String?,
        completion: @escaping @Sendable (Result<Int32, Error>) -> Void
    ) {
        lock.lock()
        shells.append((command, args, cwd))
        lock.unlock()
        completion(.success(0))
    }

    func executeClipboardText(
        text: String,
        autoPaste: Bool,
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        lock.lock()
        clipboards.append((text, autoPaste))
        lock.unlock()
        completion(.success(()))
    }

    func executeKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        lock.lock()
        keystrokes.append((key, modifiers))
        let cb = onKeystroke
        lock.unlock()
        cb?()
        completion(.success(()))
    }

    func repostKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        completion(.success(()))
    }

    func snapshotKeystrokes() -> [(key: String, modifiers: [String])] {
        lock.lock()
        defer { lock.unlock() }
        return keystrokes
    }
}

final class StudioUIAndWootingPresetTests: XCTestCase {
    private func makeTempDir(prefix: String) throws -> URL {
        let dir = URL(fileURLWithPath: "/private/tmp/\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    // MARK: - 1. Default Wooting UwU Preset Seeding & Non-Overwrite

    func testDefaultWootingUwUPresetSeedingAndNonOverwrite() throws {
        let root = try makeTempDir(prefix: "owo-uwu-preset")
        defer { try? FileManager.default.removeItem(at: root) }

        let vault = MacroVault(directoryURL: root.appendingPathComponent("products/macros", isDirectory: true))
        XCTAssertNil(try vault.loadBindings())

        let seeded = try vault.loadOrSeedDefaultBindings()
        XCTAssertEqual(seeded.count, 5, "First run seeds only the 5 device-scoped UwU preset bindings (no global ⌘O hijack)")
        XCTAssertEqual(
            seeded.map(\.id),
            [
                "uwu_left_speak_tap",
                "uwu_left_speak_double",
                "uwu_middle_tab",
                "uwu_right_enter",
                "uwu_bottom_left_ticket",
            ]
        )

        // 1. OwO Speak (Tap)
        XCTAssertEqual(seeded[0].name, "OwO Speak (Tap)")
        XCTAssertEqual(seeded[0].trigger?.scope, .device)
        XCTAssertEqual(seeded[0].trigger?.deviceVid, HidDeviceInfo.wootingVendorId)
        XCTAssertEqual(seeded[0].key, "z")
        XCTAssertEqual(seeded[0].gesture, .singleTap)
        XCTAssertEqual(seeded[0].action, .serviceCall(serviceId: "speak", action: "dictation_toggle", arguments: [:]))

        // 2. OwO Speak (Dictate)
        XCTAssertEqual(seeded[1].name, "OwO Speak (Dictate)")
        XCTAssertEqual(seeded[1].trigger?.scope, .device)
        XCTAssertEqual(seeded[1].trigger?.deviceVid, HidDeviceInfo.wootingVendorId)
        XCTAssertEqual(seeded[1].key, "z")
        XCTAssertEqual(seeded[1].gesture, .doubleTap)
        XCTAssertEqual(seeded[1].action, .serviceCall(serviceId: "speak", action: "dictation_start", arguments: [:]))

        // 3. Tab
        XCTAssertEqual(seeded[2].name, "Tab")
        XCTAssertEqual(seeded[2].trigger?.scope, .device)
        XCTAssertEqual(seeded[2].trigger?.deviceVid, HidDeviceInfo.wootingVendorId)
        XCTAssertEqual(seeded[2].key, "x")
        XCTAssertEqual(seeded[2].gesture, .singleTap)
        XCTAssertEqual(seeded[2].action, .sendKeystroke(key: "tab", modifiers: []))

        // 4. Enter
        XCTAssertEqual(seeded[3].name, "Enter")
        XCTAssertEqual(seeded[3].trigger?.scope, .device)
        XCTAssertEqual(seeded[3].trigger?.deviceVid, HidDeviceInfo.wootingVendorId)
        XCTAssertEqual(seeded[3].key, "c")
        XCTAssertEqual(seeded[3].gesture, .singleTap)
        XCTAssertEqual(seeded[3].action, .sendKeystroke(key: "return", modifiers: []))

        // 5. ticket placeholder
        XCTAssertEqual(seeded[4].name, "ticket")
        XCTAssertEqual(seeded[4].trigger?.scope, .device)
        XCTAssertEqual(seeded[4].trigger?.deviceVid, HidDeviceInfo.wootingVendorId)
        XCTAssertEqual(seeded[4].key, "f13")
        XCTAssertEqual(seeded[4].gesture, .singleTap)
        XCTAssertEqual(seeded[4].action, .observeOnly(label: "ticket"))

        // Persisted to macros.json with 0600 permissions.
        var st = stat()
        XCTAssertEqual(Darwin.lstat(vault.macrosFileURL.path, &st), 0)
        XCTAssertEqual(UInt32(st.st_mode) & 0o777, 0o600)

        // When user already has saved macros (even a single custom binding), seeding MUST NOT overwrite.
        let custom = MacroBinding(
            id: "user_custom",
            name: "Custom",
            enabled: true,
            trigger: KeybindTrigger(scope: .global, key: "f14", modifiers: ["cmd"], gesture: .singleTap),
            action: .observeOnly(label: "custom")
        )
        try vault.saveBindings([custom])
        let reloaded = try vault.loadOrSeedDefaultBindings()
        XCTAssertEqual(reloaded, [custom])

        // Even an explicitly empty user list must not be overwritten.
        try vault.saveBindings([])
        XCTAssertEqual(try vault.loadOrSeedDefaultBindings(), [])
    }

    func testUwUTriggersRecognizeSupportedModelsAndRespectExplicitProductIds() throws {
        let tab = try XCTUnwrap(MacroDispatcher.defaultWootingUwUBindings().first { $0.key == "x" })
        let custom = MacroBinding(
            id: "custom", name: "Custom",
            trigger: KeybindTrigger(scope: .device, deviceVid: 0x31E3, devicePid: 0x9999, deviceName: "Wooting UwU", key: "x"),
            action: .observeOnly(label: "custom")
        )
        for product: UInt16? in [0x1500, 0x1510, 0x1512, 0x9999, nil] {
            let tap = ResolvedGesture(
                key: "x", keys: ["x"], modifiers: [], kind: .singleTap, source: .hidKeypad,
                resolvedAtMs: 200, latencyMs: 200, deviceVid: 0x31E3, devicePid: product
            )
            XCTAssertEqual(tab.matches(tap), product != nil && product != 0x9999)
            XCTAssertEqual(custom.matches(tap), product == 0x9999)
        }
    }

    func testUwUResetPreservesCustomBindingsAndDispatchesOneEffectPerTap() throws {
        let dir = try makeTempDir(prefix: "uwu-reset")
        addTeardownBlock { try FileManager.default.removeItem(at: dir) }
        let vault = MacroVault(directoryURL: dir)
        let old = MacroBinding(
            id: "uwu_middle_session_next", name: "Next Mux Session",
            trigger: KeybindTrigger(scope: .device, deviceVid: HidDeviceInfo.wootingVendorId, devicePid: 0x1512, key: "x"),
            action: .serviceCall(serviceId: "mux", action: "session_next", arguments: [:])
        )
        let custom = MacroBinding(id: "user-key", key: "f18", gesture: .singleTap, action: .observeOnly(label: "custom"))
        let overlap = MacroBinding(
            id: "user-x", name: "Custom", trigger: try XCTUnwrap(old.trigger), action: .observeOnly(label: "custom")
        )
        let initial = [custom, overlap, old]
        try vault.saveBindings(initial)
        XCTAssertEqual(try vault.loadOrSeedDefaultBindings(), initial)
        let clock = ManualClock(initialMs: 1_000)
        let sink = PresetSpySink()
        let executor = MockKeystrokeActionExecutor()
        let owner = MacroDispatcher(
            clock: clock, baseBindings: initial, sink: sink, actionExecutor: executor, vault: vault
        )
        let expected = MacroDispatcher.defaultWootingUwUBindings() + [custom, overlap]
        for _ in 0..<2 {
            let result = try owner.handleServiceCall(action: "reset_wooting", arguments: [:])
            XCTAssertEqual(result["total"], .int(7))
            XCTAssertEqual(owner.currentBindings(), expected)
            XCTAssertEqual(try vault.loadOrSeedDefaultBindings(), expected)
        }

        clock.advance(ms: 1_000)
        XCTAssertTrue(try owner.tick().isEmpty)
        XCTAssertTrue(sink.snapshot().0.isEmpty)
        XCTAssertTrue(executor.snapshotKeystrokes().isEmpty)
        let devices: [(UInt16, UInt16)] = [(0x0001, 0x1512), (0x31E3, 0x9999), (0x31E3, 0x1512)]
        for (vendor, product) in devices {
            for usage in [UInt32(0x1D), 0x1B, 0x06] {
                let key = try XCTUnwrap(KeyCodeMap.canonicalKey(usagePage: 0x07, usage: usage))
                for phase in [KeyEventPhase.down, .up] {
                    _ = try owner.handleHidKeypadEvent(UnifiedInputEvent(
                        source: .hidKeypad, key: key, phase: phase, timestampMs: clock.nowMs(),
                        deviceVid: vendor, devicePid: product, deviceName: "UwU"
                    ))
                    clock.advance(ms: 20)
                }
                clock.advance(ms: 400)
                _ = try owner.tick()
                if vendor != HidDeviceInfo.wootingVendorId || product != 0x1512 {
                    XCTAssertTrue(sink.snapshot().0.isEmpty)
                    XCTAssertTrue(executor.snapshotKeystrokes().isEmpty)
                }
            }
        }
        let calls = sink.snapshot().0
        XCTAssertEqual(calls.map(\.serviceId), ["speak"])
        XCTAssertEqual(calls.map(\.action), ["dictation_toggle"])
        let strokes = executor.snapshotKeystrokes()
        XCTAssertEqual(strokes.map(\.key), ["tab", "return"])
        XCTAssertTrue(strokes.allSatisfy { $0.modifiers.isEmpty })
    }

    func testUwUTimingUsesOnlyAssignedGesturesOnThatDevice() throws {
        let clock = ManualClock(initialMs: 1000)
        let sink = PresetSpySink()
        func binding(_ id: String, _ gesture: GestureKind, pid: UInt16 = 0x1512, enabled: Bool = true) -> MacroBinding {
            MacroBinding(
                id: id, name: id, enabled: enabled,
                trigger: KeybindTrigger(scope: .device, deviceVid: 0x31E3, devicePid: pid, key: "f13", gesture: gesture),
                action: .serviceCall(serviceId: "speak", action: id, arguments: [:])
            )
        }
        let single = binding("dictation_toggle", .singleTap)
        let owner = MacroDispatcher(clock: clock, baseBindings: [
            single, binding("other", .hold, pid: 0x9999), binding("disabled", .doubleTap, enabled: false)
        ], sink: sink)
        func send(_ phase: KeyEventPhase, key: String = "f13", delay: UInt64 = 0) throws {
            clock.advance(ms: delay)
            _ = try owner.handleHidKeypadEvent(UnifiedInputEvent(
                source: .hidKeypad, key: key, phase: phase, timestampMs: clock.nowMs(),
                deviceVid: 0x31E3, devicePid: 0x1512, deviceName: "UwU"
            ))
        }
        func settle() throws {
            clock.advance(ms: 1000)
            _ = try owner.tick()
        }
        func actions() -> [String] { sink.snapshot().0.map(\.action) }

        // With no second gesture assigned, every release resolves immediately, including repeats and holds.
        for duration: UInt64 in [20, 20, 850] {
            let count = actions().count
            try send(.down)
            try send(.down, delay: duration)
            try send(.up)
            XCTAssertEqual(actions().count, count + 1)
        }
        try settle()
        XCTAssertEqual(actions(), Array(repeating: "dictation_toggle", count: 3))

        owner.replaceBaseBindings([single, binding("double", .doubleTap)])
        try send(.down)
        try send(.up, delay: 850)
        try settle()
        XCTAssertEqual(actions().count, 4)
        try send(.down)
        try send(.up, delay: 20)
        try send(.down, delay: 40)
        try send(.up, delay: 20)
        try settle()
        XCTAssertEqual(Array(actions().dropFirst(3)), ["dictation_toggle", "double"])

        owner.replaceBaseBindings([single, binding("held", .hold), binding("combo", .chord(keys: ["f13", "x", "c"]))])
        try send(.down)
        try send(.up, delay: 850)
        for key in ["f13", "x", "c"] { try send(.down, key: key, delay: 10) }
        for key in ["f13", "x", "c"] { try send(.up, key: key) }
        try settle()
        XCTAssertEqual(Array(actions().dropFirst(5)), ["held", "combo"])
    }

    // MARK: - 2. .sendKeystroke Action Codable & Dispatch via Mock Executor

    func testSendKeystrokeActionCodableAndDispatch() throws {
        let action = MacroAction.sendKeystroke(key: "return", modifiers: ["cmd", "shift"])
        let encoded = try JSONEncoder().encode(action)
        let decoded = try JSONDecoder().decode(MacroAction.self, from: encoded)
        XCTAssertEqual(decoded, action)

        let clock = ManualClock(initialMs: 1_000)
        let sink = PresetSpySink()
        let executor = MockKeystrokeActionExecutor()
        let dispatcher = MacroDispatcher(
            clock: clock,
            baseBindings: MacroDispatcher.defaultWootingUwUBindings(),
            sink: sink,
            actionExecutor: executor
        )

        // Main keyboard "c" MUST NOT fire device-scoped Wooting UwU Enter binding.
        _ = try dispatcher.handleGlobalHotkey(UnifiedInputEvent(
            source: .globalHotkey,
            key: "c",
            phase: .down,
            timestampMs: 1_000
        ))
        _ = try dispatcher.handleGlobalHotkey(UnifiedInputEvent(
            source: .globalHotkey,
            key: "c",
            phase: .up,
            timestampMs: 1_020
        ))
        clock.advance(ms: 400)
        _ = try dispatcher.tick()
        XCTAssertTrue(executor.snapshotKeystrokes().isEmpty)

        // Wooting UwU "c" singleTap fires .sendKeystroke(key: "return", modifiers: []).
        let keystrokeExpectation = expectation(description: "sendKeystroke executed via mock executor")
        executor.onKeystroke = { keystrokeExpectation.fulfill() }

        let t0 = clock.nowMs()
        _ = try dispatcher.handleHidKeypadEvent(UnifiedInputEvent(
            source: .hidKeypad,
            key: "c",
            phase: .down,
            timestampMs: t0,
            deviceVid: HidDeviceInfo.wootingVendorId,
            devicePid: 0x1510,
            deviceName: "UwU"
        ))
        let outcomes = try dispatcher.handleHidKeypadEvent(UnifiedInputEvent(
            source: .hidKeypad,
            key: "c",
            phase: .up,
            timestampMs: t0 + 20,
            deviceVid: HidDeviceInfo.wootingVendorId,
            devicePid: 0x1510,
            deviceName: "UwU"
        ))
        clock.advance(ms: 400)
        XCTAssertTrue(try dispatcher.tick().isEmpty)
        wait(for: [keystrokeExpectation], timeout: 2.0)

        XCTAssertEqual(outcomes.count, 1)
        let outcome = try XCTUnwrap(outcomes.first)
        XCTAssertEqual(outcome.bindingId, "uwu_right_enter")
        XCTAssertTrue(outcome.controlCallDispatched)
        XCTAssertTrue(outcome.observationEmitted)

        let strokes = executor.snapshotKeystrokes()
        XCTAssertEqual(strokes.count, 1)
        let stroke = try XCTUnwrap(strokes.first)
        XCTAssertEqual(stroke.key, "return")
        XCTAssertEqual(stroke.modifiers, [])

        // SystemMacroActionExecutor fails closed when Accessibility is denied.
        let deniedExecutor = SystemMacroActionExecutor(accessibilityChecker: { false })
        let deniedExp = expectation(description: "fail closed without accessibility")
        deniedExecutor.executeKeystroke(key: "return", modifiers: []) { result in
            if case .failure(let err) = result {
                XCTAssertEqual(err as? GlobalHotkeyError, .accessibilityPermissionDenied)
            } else {
                XCTFail("Expected accessibilityPermissionDenied")
            }
            deniedExp.fulfill()
        }
        wait(for: [deniedExp], timeout: 2.0)
    }

    // MARK: - 3. Studio Store, WindowController & RPC panel_open/panel_close

    @MainActor
    func testStudioStoreTabOrderPinCrudPauseAndPanelRpc() async throws {
        let root = try makeTempDir(prefix: "owo-studio-vm")
        defer { try? FileManager.default.removeItem(at: root) }

        let vault = MacroVault(directoryURL: root.appendingPathComponent("products/macros", isDirectory: true))
        let seeded = try vault.loadOrSeedDefaultBindings()
        let clock = ManualClock(initialMs: 5_000)
        let sink = PresetSpySink()
        let executor = MockKeystrokeActionExecutor()
        let host = ClosureMacroDispatcherHostPort()
        let dispatcher = MacroDispatcher(
            clock: clock,
            baseBindings: seeded,
            sink: sink,
            actionExecutor: executor,
            vault: vault,
            host: host
        )

        var copiedStrings: [String] = []
        var updatedSettings: [(String, JSONValue)] = []
        let backend = MacrosStudioControlBackend(
            initialSnapshot: MacrosStudioDaemonSnapshot(
                bindings: dispatcher.currentBindings(),
                isPaused: dispatcher.isPaused,
                isSyncedToOwod: false,
                appliedConfig: .default,
                vaultDisplayPath: MacrosStudioDaemonSnapshot.formatDisplayPath(vault.directoryURL.path)
            ),
            standaloneCall: { action, args in
                try dispatcher.handleServiceCall(action: action, arguments: args)
            },
            standaloneUpdateSetting: { key, value in
                updatedSettings.append((key, value))
                return try MacroLKGConfig.default.updating(key: key, value: value, markStandaloneDirty: true)
            },
            refreshProvider: { current in
                var next = current
                next.bindings = dispatcher.currentBindings()
                next.isPaused = dispatcher.isPaused
                let cap = dispatcher.captureController.status()
                next.capture = MacrosStudioCaptureSnapshot(isActive: cap.active, captured: cap.captured)
                return next
            },
            copyToClipboard: { text in
                copiedStrings.append(text)
                return true
            },
            openSystemSettings: { _ in },
            revealVault: {}
        )
        let store = MacrosStudioStore(backend: backend)

        // Exact 3-tab navigation order.
        XCTAssertEqual(MacrosStudioStore.navigationOrder.map(\.rawValue), ["macros", "keypad", "settings"])

        // Pin toggle flips .normal <-> .floating on both Store and WindowController (AppKit adapter smoke).
        let windowController = MacrosStudioWindowController(store: store)
        XCTAssertEqual(windowController.windowFrame.size, NSSize(width: 660, height: 462))
        XCTAssertEqual(windowController.layout.leftRail.width, 172)
        XCTAssertEqual(store.renderState.chrome.windowLevel, .normal)
        XCTAssertEqual(windowController.togglePin(), .floating)
        XCTAssertEqual(windowController.windowLevel, .floating)
        XCTAssertEqual(windowController.togglePin(), .normal)
        XCTAssertEqual(windowController.windowLevel, .normal)

        // Add Macro.
        let added = store.addMacro(
            name: "Quick Tab",
            trigger: KeybindTrigger(scope: .global, key: "f15", modifiers: ["cmd"], gesture: .singleTap),
            gesture: .singleTap,
            actionKind: .keystroke,
            actionTarget: "tab"
        )
        await store.waitForPendingCommand()
        XCTAssertNotNil(added)
        XCTAssertEqual(store.renderState.macrosTab.rows.count, 6)
        XCTAssertEqual(try vault.loadBindings()?.count, 6)

        // Record Keybind onto an existing macro.
        store.beginRecording(forBindingId: "uwu_bottom_left_ticket")
        await store.waitForPendingCommand()
        XCTAssertTrue(store.renderState.chrome.isDockRecordActive)
        XCTAssertTrue(dispatcher.captureController.isCapturing)
        _ = try dispatcher.handleHidKeypadEvent(UnifiedInputEvent(
            source: .hidKeypad,
            key: "f16",
            phase: .down,
            timestampMs: 5_100,
            deviceVid: HidDeviceInfo.wootingVendorId,
            devicePid: 0x1510,
            deviceName: "Wooting UwU"
        ))
        backend.refreshSnapshot()
        await store.waitForPendingCommand()
        XCTAssertFalse(store.renderState.chrome.isDockRecordActive)
        XCTAssertEqual(store.currentSnapshot.bindings.first(where: { $0.id == "uwu_bottom_left_ticket" })?.key, "f16")

        // Run Macro.
        XCTAssertTrue(store.runMacro(id: "uwu_right_enter"))
        await store.waitForPendingCommand()
        XCTAssertEqual(executor.snapshotKeystrokes().last?.key, "return")

        // Copy Macro.
        XCTAssertTrue(store.copyMacro(id: "uwu_right_enter"))
        XCTAssertEqual(copiedStrings.count, 1)
        XCTAssertTrue(copiedStrings[0].contains("Enter"))

        // Delete Macro.
        if let addedId = added?.id {
            XCTAssertTrue(store.deleteMacro(id: addedId))
            await store.waitForPendingCommand()
            XCTAssertEqual(store.renderState.macrosTab.rows.count, 5)
        }

        // Pause / Resume suppresses normal input dispatch while leaving capture usable.
        store.togglePaused()
        await store.waitForPendingCommand()
        XCTAssertTrue(store.renderState.chrome.isDockPauseActive)
        XCTAssertTrue(dispatcher.isPaused)
        let pausedOutcomes = try dispatcher.handleHidKeypadEvent(UnifiedInputEvent(
            source: .hidKeypad,
            key: "z",
            phase: .down,
            timestampMs: 5_200,
            deviceVid: HidDeviceInfo.wootingVendorId,
            devicePid: 0x1510,
            deviceName: "UwU"
        ))
        XCTAssertTrue(pausedOutcomes.isEmpty)
        store.togglePaused()
        await store.waitForPendingCommand()
        XCTAssertFalse(store.renderState.chrome.isDockPauseActive)
        XCTAssertFalse(dispatcher.isPaused)

        // Reset Wooting UwU Defaults restores the 5 UwU defaults (including f13 on ticket).
        XCTAssertTrue(store.resetWootingUwUDefaults())
        await store.waitForPendingCommand()
        XCTAssertEqual(store.renderState.macrosTab.rows.count, 5)
        XCTAssertEqual(store.currentSnapshot.bindings.first(where: { $0.id == "uwu_bottom_left_ticket" })?.key, "f13")

        // Settings update routes uniformly through backend.
        let settingOk = await store.updateSetting(key: MacroLKGConfig.seizeWootingUwUKey, value: .bool(true))
        XCTAssertTrue(settingOk)
        XCTAssertEqual(updatedSettings.last?.0, MacroLKGConfig.seizeWootingUwUKey)
        XCTAssertTrue(store.renderState.keypadTab.wootingCard.seizeEnabled)

        // Wire macros.panel_open / macros.panel_close RPCs via Task { @MainActor in ... } (never assumeIsolated).
        final class PanelRpcSpy: @unchecked Sendable {
            private let lock = NSLock()
            var openedTabs: [MacrosPanelTab?] = []
            var closeCount = 0
            func recordOpen(_ tab: MacrosPanelTab?) { lock.lock(); openedTabs.append(tab); lock.unlock() }
            func recordClose() { lock.lock(); closeCount += 1; lock.unlock() }
            func snapshot() -> ([MacrosPanelTab?], Int) { lock.lock(); defer { lock.unlock() }; return (openedTabs, closeCount) }
        }
        let spy = PanelRpcSpy()
        host.openPanelHandler = { rawTab in
            let parsed = MacrosPanelTab.parse(rawTab)
            spy.recordOpen(parsed)
            Task { @MainActor in
                windowController.open(tab: parsed, activateApp: false)
            }
            return true
        }
        host.closePanelHandler = {
            spy.recordClose()
            Task { @MainActor in
                windowController.close()
            }
            return true
        }

        let openKeypad = try dispatcher.handleServiceCall(action: "panel_open", arguments: ["tab": .string("keypad")])
        await Task.yield()
        XCTAssertEqual(openKeypad["opened"], .bool(true))
        XCTAssertEqual(store.renderState.chrome.selectedTab, .keypad)
        XCTAssertTrue(windowController.isVisible)

        let openSettings = try dispatcher.handleServiceCall(action: "panel_open", arguments: ["tab": .string("settings")])
        await Task.yield()
        XCTAssertEqual(openSettings["opened"], .bool(true))
        XCTAssertEqual(store.renderState.chrome.selectedTab, .settings)
        XCTAssertEqual(spy.snapshot().0, [.keypad, .settings])

        let closeRes = try dispatcher.handleServiceCall(action: "panel_close", arguments: [:])
        await Task.yield()
        XCTAssertEqual(closeRes["closed"], .bool(true))
        XCTAssertEqual(spy.snapshot().1, 1)
        XCTAssertFalse(windowController.isVisible)
    }

    @MainActor
    func testStudioPanelSingleClickToggleAndHidesOnDeactivate() throws {
        let backend = FakeMacrosStudioBackend()
        let store = MacrosStudioStore(backend: backend)

        @MainActor
        final class SimulatedWindowState {
            var panelVisible = false
            var appActive = false
        }
        let windowState = SimulatedWindowState()
        let controller = MacrosStudioWindowController(
            store: store,
            isPanelVisible: { windowState.panelVisible },
            isAppActive: { windowState.appActive }
        )

        // 1. Panel must not auto-hide when user switches to another app.
        XCTAssertFalse(controller.hidesOnDeactivate)

        // 2. Click 1 when closed opens on first click.
        let beforeInitialOpen = backend.refreshCount
        controller.toggle(activateApp: false)
        XCTAssertTrue(controller.isVisible)
        XCTAssertGreaterThan(backend.refreshCount, beforeInitialOpen)

        // 3. Stale store.isVisible == true while OS panel is hidden (panel.isVisible == false)
        // must still open on click 1 instead of silently calling close().
        windowState.panelVisible = false
        windowState.appActive = true
        let beforeStaleRecovery = backend.refreshCount
        controller.toggle(activateApp: false)
        XCTAssertTrue(controller.isVisible)
        XCTAssertGreaterThan(backend.refreshCount, beforeStaleRecovery)

        // 4. Visible but unfocused & unpinned panel raises on click 1 instead of closing.
        windowState.panelVisible = true
        windowState.appActive = false
        XCTAssertFalse(store.renderState.chrome.isPinned)
        let beforeUnfocusedRaise = backend.refreshCount
        controller.toggle(activateApp: false)
        XCTAssertTrue(controller.isVisible)
        XCTAssertGreaterThan(backend.refreshCount, beforeUnfocusedRaise)

        // 5. Visible and active panel closes on click 1.
        windowState.panelVisible = true
        windowState.appActive = true
        let beforeActiveClose = backend.refreshCount
        controller.toggle(activateApp: false)
        XCTAssertFalse(controller.isVisible)
        XCTAssertEqual(backend.refreshCount, beforeActiveClose)

        // 6. Visible and pinned panel closes on click 1 even when app is inactive.
        controller.open(tab: nil, activateApp: false)
        XCTAssertEqual(controller.togglePin(), .floating)
        windowState.panelVisible = true
        windowState.appActive = false
        controller.toggle(activateApp: false)
        XCTAssertFalse(controller.isVisible)

        // 7. External AppKit close (windowWillClose) resets store visibility cleanly.
        controller.open(tab: nil, activateApp: false)
        XCTAssertTrue(controller.isVisible)
        controller.windowWillClose(Notification(name: NSWindow.willCloseNotification))
        XCTAssertFalse(controller.isVisible)

        // 8. Default live predicates remain safe when called headless (NSApp may be nil).
        let liveController = MacrosStudioWindowController(store: store)
        XCTAssertFalse(liveController.hidesOnDeactivate)
        liveController.toggle(activateApp: false)
        XCTAssertTrue(liveController.isVisible)
        liveController.close()
        XCTAssertFalse(liveController.isVisible)
    }

    // MARK: - 4. StatusItemController Glyph & Minimal 3-Item Menu

    @MainActor
    func testStatusItemControllerGlyphAndThreeItemMenu() {
        var toggleCalls = 0
        let controller = MacrosStatusItemController(
            installStatusItem: false,
            onToggleStudioWindow: { toggleCalls += 1 }
        )

        XCTAssertEqual(controller.currentGlyphImage.size, NSSize(width: 16, height: 16))
        XCTAssertTrue(controller.currentGlyphImage.isTemplate, "Idle status item glyph must be monochrome template")

        // Left-click toggles Studio Window.
        controller.triggerLeftClick()
        XCTAssertEqual(toggleCalls, 1)

        // Right-click menu has strictly 3 items.
        let menu = controller.buildMenu()
        XCTAssertEqual(menu.items.map(\.title), ["Open OwO Macros", "Pause Macros", "Quit"])

        // Paused state updates item title to Resume Macros.
        controller.apply(isPaused: true, isRecording: false, wootingConnected: false)
        XCTAssertEqual(controller.buildMenu().items.map(\.title), ["Open OwO Macros", "Resume Macros", "Quit"])

        // Recording or Wooting connected shows status indicator dot (non-template 16x16 glyph).
        controller.apply(isPaused: false, isRecording: true, wootingConnected: false)
        XCTAssertEqual(controller.currentGlyphImage.size, NSSize(width: 16, height: 16))
        XCTAssertFalse(controller.currentGlyphImage.isTemplate)

        controller.apply(isPaused: false, isRecording: false, wootingConnected: true)
        XCTAssertEqual(controller.currentGlyphImage.size, NSSize(width: 16, height: 16))
        XCTAssertFalse(controller.currentGlyphImage.isTemplate)
    }

    // MARK: - 5. CLI Parsing (.app Auto-Window, -psn_*, Backwards Compatibility)

    func testCLIOptionsAppBundleAutoWindowAndPsnFiltering() throws {
        let appExe = "/Applications/OwO Macros.app/Contents/MacOS/owo-macrosd"
        let cliExe = ".build/release/owo-macrosd"

        // Launched from .app bundle with no args or LaunchServices -psn_* -> auto --window.
        XCTAssertEqual(try MacrosCLIOptions.parse([appExe]), .window(socketArg: nil))
        XCTAssertEqual(try MacrosCLIOptions.parse([appExe, "-psn_0_987654"]), .window(socketArg: nil))
        XCTAssertEqual(
            try MacrosCLIOptions.parse([appExe, "-psn_0_12345", "--socket", "/tmp/owod.sock"]),
            .window(socketArg: "/tmp/owod.sock")
        )

        // Explicit --headless / --once / --self-check / --doctor / --validate-manifest inside .app still work.
        XCTAssertEqual(
            try MacrosCLIOptions.parse([appExe, "--headless", "--socket", "/tmp/owod.sock"]),
            .headless(socketArg: "/tmp/owod.sock", once: false)
        )
        XCTAssertEqual(
            try MacrosCLIOptions.parse([appExe, "--socket", "/tmp/owod.sock", "--once"]),
            .headless(socketArg: "/tmp/owod.sock", once: true)
        )
        XCTAssertEqual(try MacrosCLIOptions.parse([appExe, "--self-check"]), .selfCheck)
        XCTAssertEqual(try MacrosCLIOptions.parse([appExe, "--doctor"]), .doctor)
        XCTAssertEqual(
            try MacrosCLIOptions.parse([appExe, "--validate-manifest", "owo-component.json"]),
            .validateManifest(path: "owo-component.json")
        )

        // Non-.app CLI invocations stay 100% backwards-compatible.
        XCTAssertEqual(try MacrosCLIOptions.parse([cliExe]), .help)
        XCTAssertEqual(
            try MacrosCLIOptions.parse([cliExe, "--socket", "/tmp/owod.sock"]),
            .headless(socketArg: "/tmp/owod.sock", once: false)
        )
        XCTAssertEqual(
            try MacrosCLIOptions.parse([cliExe, "--socket", "/tmp/owod.sock", "--once"]),
            .headless(socketArg: "/tmp/owod.sock", once: true)
        )
        XCTAssertEqual(try MacrosCLIOptions.parse([cliExe, "--window"]), .window(socketArg: nil))
        XCTAssertEqual(
            try MacrosCLIOptions.parse([cliExe, "--window", "--socket", "/tmp/owod.sock"]),
            .window(socketArg: "/tmp/owod.sock")
        )
        XCTAssertEqual(try MacrosCLIOptions.parse([cliExe, "--headless"]), .headless(socketArg: nil, once: false))
    }

    // MARK: - 6. Official AppIcon Resolution & Programmatic Fallback Badge

    @MainActor
    func testAppIconResolvesBundleIcnsAndFallsBackToProgrammaticBadge() throws {
        let root = try makeTempDir(prefix: "owo-app-icon")
        defer { try? FileManager.default.removeItem(at: root) }

        // Bundle without AppIcon.icns must fall back to the programmatic pixel-head badge.
        let emptyBundleURL = root.appendingPathComponent("Empty.bundle", isDirectory: true)
        try FileManager.default.createDirectory(at: emptyBundleURL, withIntermediateDirectories: true)
        let emptyBundle = try XCTUnwrap(Bundle(url: emptyBundleURL))

        let fallback = MacrosAppIcon.resolveApplicationIcon(bundle: emptyBundle)
        XCTAssertTrue(fallback.isValid)
        XCTAssertFalse(fallback.isTemplate)
        XCTAssertEqual(fallback.size, MacrosAppIcon.fallbackSize)

        // Rasterize fallback at 1024x1024 sRGB and verify key spec coordinates.
        let rep = try XCTUnwrap(NSBitmapImageRep(
            bitmapDataPlanes: nil,
            pixelsWide: 1024,
            pixelsHigh: 1024,
            bitsPerSample: 8,
            samplesPerPixel: 4,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: .calibratedRGB,
            bytesPerRow: 0,
            bitsPerPixel: 0
        ))
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
        fallback.draw(in: NSRect(x: 0, y: 0, width: 1024, height: 1024))
        NSGraphicsContext.restoreGraphicsState()

        func pixelHex(_ x: Int, _ y: Int) -> (r: Int, g: Int, b: Int, a: Int) {
            let color = rep.colorAt(x: x, y: y)?.usingColorSpace(.sRGB)
            let r = Int(round((color?.redComponent ?? 0) * 255))
            let g = Int(round((color?.greenComponent ?? 0) * 255))
            let b = Int(round((color?.blueComponent ?? 0) * 255))
            let a = Int(round((color?.alphaComponent ?? 0) * 255))
            return (r, g, b, a)
        }

        // Transparent corner outside rounded tile.
        XCTAssertEqual(pixelHex(10, 10).a, 0)
        // Inner border stroke (#232b3a) along top center edge (x=512, y=106).
        let borderPx = pixelHex(512, 106)
        XCTAssertEqual(borderPx.a, 255)
        XCTAssertEqual(borderPx.r, 0x23, accuracy: 2)
        XCTAssertEqual(borderPx.g, 0x2B, accuracy: 2)
        XCTAssertEqual(borderPx.b, 0x3A, accuracy: 2)
        // Dark slate tile fill (#141923) at (200, 200).
        let tilePx = pixelHex(200, 200)
        XCTAssertEqual(tilePx.a, 255)
        XCTAssertEqual(tilePx.r, 0x14, accuracy: 2)
        XCTAssertEqual(tilePx.g, 0x19, accuracy: 2)
        XCTAssertEqual(tilePx.b, 0x23, accuracy: 2)
        // Silhouette (#cbd5e1) inside left ear (3,3,2,2) -> center (384, 384).
        let earPx = pixelHex(384, 384)
        XCTAssertEqual(earPx.r, 0xCB, accuracy: 2)
        XCTAssertEqual(earPx.g, 0xD5, accuracy: 2)
        XCTAssertEqual(earPx.b, 0xE1, accuracy: 2)
        // Eyes (#0f131a) inside left eye (5,7,2,2) -> center (448, 512).
        let eyePx = pixelHex(448, 512)
        XCTAssertEqual(eyePx.r, 0x0F, accuracy: 2)
        XCTAssertEqual(eyePx.g, 0x13, accuracy: 2)
        XCTAssertEqual(eyePx.b, 0x1A, accuracy: 2)
        // Calm mouth (#7c8ba3) inside (7,10,2,1) -> center (512, 592).
        let mouthPx = pixelHex(512, 592)
        XCTAssertEqual(mouthPx.r, 0x7C, accuracy: 2)
        XCTAssertEqual(mouthPx.g, 0x8B, accuracy: 2)
        XCTAssertEqual(mouthPx.b, 0xA3, accuracy: 2)

        // Bundle containing Packaging/AppIcon.icns loads it directly.
        let repoRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let packagedIcns = repoRoot.appendingPathComponent("Packaging/AppIcon.icns")
        XCTAssertTrue(FileManager.default.fileExists(atPath: packagedIcns.path))

        let icnsBundleURL = root.appendingPathComponent("WithIcon.bundle", isDirectory: true)
        try FileManager.default.createDirectory(at: icnsBundleURL, withIntermediateDirectories: true)
        try FileManager.default.copyItem(
            at: packagedIcns,
            to: icnsBundleURL.appendingPathComponent("AppIcon.icns")
        )
        let icnsBundle = try XCTUnwrap(Bundle(url: icnsBundleURL))
        let loaded = MacrosAppIcon.resolveApplicationIcon(bundle: icnsBundle)
        XCTAssertTrue(loaded.isValid)
        XCTAssertFalse(loaded.isTemplate)
        XCTAssertGreaterThan(loaded.size.width, 0)
        XCTAssertGreaterThan(loaded.size.height, 0)
    }
}
