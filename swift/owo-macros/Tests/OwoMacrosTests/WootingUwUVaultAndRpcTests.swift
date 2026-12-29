import Darwin
import Foundation
import XCTest
@testable import OwoCtlSwift
@testable import OwoMacros

private final class SpySink: ControlPlaneSink, @unchecked Sendable {
    let clientId: String? = "cli_wooting_test"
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

private final class SpyMacroActionExecutor: MacroActionExecutor, @unchecked Sendable {
    private let lock = NSLock()
    var shellInvocations: [(command: String, args: [String], cwd: String?)] = []
    var clipboardInvocations: [(text: String, autoPaste: Bool)] = []
    var onShellInvoked: (@Sendable () -> Void)?
    var onClipboardInvoked: (@Sendable () -> Void)?

    func executeShellCommand(
        command: String,
        args: [String],
        cwd: String?,
        completion: @escaping @Sendable (Result<Int32, Error>) -> Void
    ) {
        lock.lock()
        shellInvocations.append((command, args, cwd))
        let cb = onShellInvoked
        lock.unlock()
        cb?()
        completion(.success(0))
    }

    func executeClipboardText(
        text: String,
        autoPaste: Bool,
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        lock.lock()
        clipboardInvocations.append((text, autoPaste))
        let cb = onClipboardInvoked
        lock.unlock()
        cb?()
        completion(.success(()))
    }

    func executeKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        completion(.success(()))
    }

    func repostKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        completion(.success(()))
    }

    func snapshot() -> ([(command: String, args: [String], cwd: String?)], [(text: String, autoPaste: Bool)]) {
        lock.lock()
        defer { lock.unlock() }
        return (shellInvocations, clipboardInvocations)
    }
}

private final class MockHidKeypadSource: HidKeypadSource, MacroInputMonitoringProbe, @unchecked Sendable {
    private let lock = NSLock()
    private var trusted: Bool
    private var devices: [HidDeviceInfo]
    private var seizeFlag: Bool = false
    private var eventHandler: (@Sendable (UnifiedInputEvent) -> Void)?
    private var devicesHandler: (@Sendable ([HidDeviceInfo]) -> Void)?

    init(trusted: Bool = true, devices: [HidDeviceInfo] = []) {
        self.trusted = trusted
        self.devices = devices
    }

    func isInputMonitoringTrusted() -> Bool {
        lock.lock(); defer { lock.unlock() }; return trusted
    }

    func connectedDevices() -> [HidDeviceInfo] {
        lock.lock(); defer { lock.unlock() }; return devices
    }

    func seizeEnabled() -> Bool {
        lock.lock(); defer { lock.unlock() }; return seizeFlag
    }

    func setSeizeWootingUwU(_ seize: Bool) {
        lock.lock()
        seizeFlag = seize
        devices = devices.map { $0.isWootingUwU ? $0.withSeized(seize) : $0 }
        let snap = devices
        let cb = devicesHandler
        lock.unlock()
        cb?(snap)
    }

    func start(
        onEvent: @escaping @Sendable (UnifiedInputEvent) -> Void,
        onDevicesChanged: @escaping @Sendable ([HidDeviceInfo]) -> Void
    ) throws {
        lock.lock()
        guard trusted else {
            lock.unlock()
            throw HidKeypadError.inputMonitoringPermissionDenied
        }
        eventHandler = onEvent
        devicesHandler = onDevicesChanged
        let snap = devices
        lock.unlock()
        onDevicesChanged(snap)
    }

    func stop() {
        lock.lock()
        eventHandler = nil
        devicesHandler = nil
        lock.unlock()
    }

    func emitKey(
        device: HidDeviceInfo,
        key: String,
        phase: KeyEventPhase,
        timestampMs: UInt64
    ) {
        lock.lock()
        let cb = eventHandler
        lock.unlock()
        cb?(UnifiedInputEvent(
            source: .hidKeypad,
            key: key,
            modifiers: [],
            phase: phase,
            timestampMs: timestampMs,
            deviceVid: device.vendorId,
            devicePid: device.productId,
            deviceName: device.shortDisplayName
        ))
    }
}

private final class NoOpHotkeySource: GlobalHotkeySource, MacroAccessibilityProbe, @unchecked Sendable {
    private let lock = NSLock()
    var lastSwallowed: Set<GlobalShortcutMatch> = []
    func isAccessibilityTrusted() -> Bool { true }
    func isInputMonitoringTrusted() -> Bool { true }
    func updateSwallowedShortcuts(_ shortcuts: Set<GlobalShortcutMatch>) {
        lock.lock(); lastSwallowed = shortcuts; lock.unlock()
    }
    func start(handler: @escaping @Sendable (UnifiedInputEvent) -> Void) throws {}
    func stop() {}
}

final class WootingUwUVaultAndRpcTests: XCTestCase {
    private func makeTempDir(prefix: String) throws -> URL {
        let dir = URL(fileURLWithPath: "/private/tmp/\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    // MARK: - 1. MacroVault Atomic 0700/0600 Persistence, Permission Enforcement & Symlink Refusal

    func testMacroVaultAtomic0600PersistenceAndPermissionEnforcement() throws {
        let root = try makeTempDir(prefix: "owo-vault")
        defer { try? FileManager.default.removeItem(at: root) }

        let vaultDir = root.appendingPathComponent("products/macros", isDirectory: true)
        let vault = MacroVault(directoryURL: vaultDir)

        // Missing files return nil cleanly.
        XCTAssertNil(try vault.loadBindings())
        XCTAssertNil(try vault.loadLKGConfig())

        let uwuTrigger = KeybindTrigger(
            scope: .device,
            deviceVid: HidDeviceInfo.wootingVendorId,
            devicePid: 0x1510,
            deviceName: "Wooting UwU RGB",
            key: "z",
            modifiers: [],
            gesture: .singleTap
        )
        let globalTrigger = KeybindTrigger(
            scope: .global,
            key: "f13",
            modifiers: ["cmd", "shift"],
            gesture: .doubleTap
        )
        let bindings: [MacroBinding] = [
            MacroBinding(
                id: "uwu-z-shell",
                name: "UwU Build",
                enabled: true,
                trigger: uwuTrigger,
                action: .shellCommand(command: "/bin/echo", args: ["hi"], cwd: "/tmp")
            ),
            MacroBinding(
                id: "global-f13-clip",
                name: "Snippet Paste",
                enabled: true,
                trigger: globalTrigger,
                action: .clipboardText(text: "owo-v2", autoPaste: false)
            ),
            MacroBinding(
                id: "k1-speak",
                key: "k1",
                gesture: .singleTap,
                action: .serviceCall(serviceId: "speak", action: "dictation_toggle", arguments: [:])
            ),
            MacroBinding(
                id: "obs-only",
                key: "k3",
                gesture: .hold,
                action: .observeOnly(label: "debug")
            ),
        ]
        try vault.saveBindings(bindings)

        let lkg = MacroLKGConfig(
            chordWindowMs: 45,
            doubleTapWindowMs: 250,
            holdThresholdMs: 550,
            seizeWootingUwU: true,
            configRev: 7,
            standaloneDirtyKeys: ["macros.chord_window_ms", "macros.seize_wooting_uwu"]
        )
        try vault.saveLKGConfig(lkg)

        // Verify 0700 dir and 0600 files via lstat.
        var dirStat = stat()
        XCTAssertEqual(Darwin.lstat(vaultDir.path, &dirStat), 0)
        XCTAssertEqual(UInt32(dirStat.st_mode) & 0o777, 0o700)

        var macrosStat = stat()
        XCTAssertEqual(Darwin.lstat(vault.macrosFileURL.path, &macrosStat), 0)
        XCTAssertEqual(UInt32(macrosStat.st_mode) & 0o777, 0o600)

        var lkgStat = stat()
        XCTAssertEqual(Darwin.lstat(vault.lkgConfigFileURL.path, &lkgStat), 0)
        XCTAssertEqual(UInt32(lkgStat.st_mode) & 0o777, 0o600)

        XCTAssertEqual(try vault.loadBindings(), bindings)
        XCTAssertEqual(try vault.loadLKGConfig(), lkg)

        // Tamper permissions to 0644 -> loadBindings MUST fail closed with insecurePermissions.
        XCTAssertEqual(Darwin.chmod(vault.macrosFileURL.path, 0o644), 0)
        XCTAssertThrowsError(try vault.loadBindings()) { err in
            guard case OwoCtlError.insecurePermissions = err else {
                return XCTFail("Expected insecurePermissions, got \(err)")
            }
        }
    }

    func testMacroVaultRefusesSymlinkTargetAndAncestorSymlinks() throws {
        let root = try makeTempDir(prefix: "owo-vault-sym")
        defer { try? FileManager.default.removeItem(at: root) }

        let realDir = root.appendingPathComponent("real", isDirectory: true)
        try FileManager.default.createDirectory(at: realDir, withIntermediateDirectories: true)
        XCTAssertEqual(Darwin.chmod(realDir.path, 0o700), 0)

        let decoy = root.appendingPathComponent("decoy.json", isDirectory: false)
        try Data("{}".utf8).write(to: decoy)
        XCTAssertEqual(Darwin.chmod(decoy.path, 0o600), 0)

        // 1. Target symlink at macros.json is refused on both read and write.
        let targetVault = MacroVault(directoryURL: realDir)
        try FileManager.default.createSymbolicLink(at: targetVault.macrosFileURL, withDestinationURL: decoy)
        XCTAssertThrowsError(try targetVault.loadBindings()) { err in
            guard case OwoCtlError.symlinkRefused = err else {
                return XCTFail("Expected symlinkRefused on loadBindings, got \(err)")
            }
        }
        XCTAssertThrowsError(try targetVault.saveBindings([])) { err in
            guard case OwoCtlError.symlinkRefused = err else {
                return XCTFail("Expected symlinkRefused on saveBindings, got \(err)")
            }
        }

        // 2. Symlink ancestor directory is refused on both read and write.
        let symlinkParent = root.appendingPathComponent("linked-parent", isDirectory: true)
        try FileManager.default.createSymbolicLink(at: symlinkParent, withDestinationURL: realDir)
        let ancestorVault = MacroVault(directoryURL: symlinkParent.appendingPathComponent("macros", isDirectory: true))
        XCTAssertThrowsError(try ancestorVault.saveLKGConfig(.default)) { err in
            guard case OwoCtlError.symlinkRefused = err else {
                return XCTFail("Expected symlinkRefused for symlink ancestor, got \(err)")
            }
        }
        XCTAssertThrowsError(try ancestorVault.loadLKGConfig()) { err in
            guard case OwoCtlError.symlinkRefused = err else {
                return XCTFail("Expected symlinkRefused for symlink ancestor read, got \(err)")
            }
        }
    }

    func testMacroLKGConfigDirtyKeyReconciliationScopesToMacrosOnly() throws {
        let local = MacroLKGConfig(
            chordWindowMs: 42,
            doubleTapWindowMs: 310,
            holdThresholdMs: 900,
            seizeWootingUwU: true,
            configRev: 0,
            standaloneDirtyKeys: [
                "macros.chord_window_ms",
                "macros.seize_wooting_uwu",
                "macros.hold_threshold_ms",
                "speak.push_to_talk",
                "theme.preset",
            ]
        )
        // Remote owod explicitly configured hold_threshold_ms (750), left chord_window_ms & seize unset.
        let remote: [String: JSONValue] = [
            "config_rev": .int(12),
            "config": .object([
                "macros.hold_threshold_ms": .int(750),
                "speak.push_to_talk": .bool(true),
            ]),
        ]

        let plan = MacroLKGConfig.reconcileStandalone(localLKG: local, remoteConfigResult: remote)
        let seededMap = Dictionary(uniqueKeysWithValues: plan.entriesToSeed.map { ($0.key, $0.value) })

        // Only unset macros.* dirty keys are seeded; non-macros.* keys and already-set remote keys are excluded.
        XCTAssertEqual(Set(seededMap.keys), ["macros.chord_window_ms", "macros.seize_wooting_uwu"])
        XCTAssertEqual(seededMap["macros.chord_window_ms"], .int(42))
        XCTAssertEqual(seededMap["macros.seize_wooting_uwu"], .bool(true))

        // Merged config retains remote hold_threshold_ms (750), applies seeded local values, and clears dirty keys.
        XCTAssertEqual(plan.mergedConfig.chordWindowMs, 42)
        XCTAssertEqual(plan.mergedConfig.seizeWootingUwU, true)
        XCTAssertEqual(plan.mergedConfig.holdThresholdMs, 750)
        XCTAssertEqual(plan.mergedConfig.configRev, 12)
        XCTAssertTrue(plan.mergedConfig.standaloneDirtyKeys.isEmpty)
    }

    // MARK: - 2. KeyCodeMap Round-Trips & Human Display Labels

    func testKeyCodeMapUsbHidAndMacVirtualKeyRoundTripsAndLabels() {
        // USB HID Keyboard/Keypad (0x07) incl. Wooting UwU default keys (z, x, c) & F13-F24.
        let keyboardSamples: [(UInt32, String)] = [
            (0x04, "a"), (0x1D, "z"), (0x1B, "x"), (0x06, "c"),
            (0x1E, "1"), (0x27, "0"), (0x28, "return"), (0x29, "esc"), (0x2C, "space"),
            (0x3A, "f1"), (0x45, "f12"), (0x4F, "arrow_right"), (0x52, "arrow_up"),
            (0x68, "f13"), (0x69, "f14"), (0x6F, "f20"), (0x73, "f24"),
        ]
        for (usage, slug) in keyboardSamples {
            XCTAssertEqual(KeyCodeMap.canonicalKey(usagePage: 0x07, usage: usage), slug)
            XCTAssertEqual(KeyCodeMap.hidUsage(forCanonicalKey: slug), HidUsageCode(usagePage: 0x07, usage: usage))
        }

        // USB HID Consumer (0x0C) media keys.
        let consumerSamples: [(UInt32, String)] = [
            (0xCD, "media_play_pause"), (0xB5, "media_next"), (0xB6, "media_prev"),
            (0xE2, "media_mute"), (0xE9, "media_volume_up"), (0xEA, "media_volume_down"),
        ]
        for (usage, slug) in consumerSamples {
            XCTAssertEqual(KeyCodeMap.canonicalKey(usagePage: 0x0C, usage: usage), slug)
            XCTAssertEqual(KeyCodeMap.hidUsage(forCanonicalKey: slug), HidUsageCode(usagePage: 0x0C, usage: usage))
        }

        // macOS virtual keycodes (`vk_*`) <-> canonical slugs incl. F13-F20.
        let macSamples: [(UInt16, String)] = [
            (6, "z"), (7, "x"), (8, "c"), (49, "space"), (36, "return"), (53, "esc"),
            (105, "f13"), (107, "f14"), (113, "f15"), (106, "f16"),
            (64, "f17"), (79, "f18"), (80, "f19"), (90, "f20"),
        ]
        for (vk, slug) in macSamples {
            XCTAssertEqual(KeyCodeMap.canonicalKey(fromMacKeyCode: vk), slug)
            XCTAssertEqual(KeyCodeMap.macKeyCode(forCanonicalKey: slug), vk)
            XCTAssertEqual(KeyCodeMap.normalizeKey("vk_\(vk)"), slug)
        }

        // Human display labels.
        let uwuTrigger = KeybindTrigger(
            scope: .device,
            deviceVid: 0x31E3,
            devicePid: 0x1510,
            deviceName: "Wooting UwU RGB",
            key: "z",
            gesture: .singleTap
        )
        XCTAssertEqual(uwuTrigger.displayLabel, "UwU · Z")

        let globalTrigger = KeybindTrigger(
            scope: .global,
            key: "f13",
            modifiers: ["cmd", "shift"],
            gesture: .singleTap
        )
        XCTAssertEqual(globalTrigger.displayLabel, "⌘⇧F13")
    }

    // MARK: - 3. Wooting UwU Device-Scoped Trigger vs MacBook Keyboard Isolation

    func testWootingUwUDeviceScopedBindingNeverCollidesWithNormalKeyboard() throws {
        let uwuRgb = HidDeviceInfo(vendorId: 0x31E3, productId: 0x1510, productName: "Wooting UwU RGB")
        let uwuBase = HidDeviceInfo(vendorId: 0x31E3, productId: 0x1500, productName: "Wooting UwU")
        let otherPad = HidDeviceInfo(vendorId: 0x1234, productId: 0x5678, productName: "Generic Pad")
        XCTAssertTrue(uwuRgb.isWootingUwU)
        XCTAssertTrue(uwuBase.isWootingUwU)
        XCTAssertEqual(uwuRgb.shortDisplayName, "UwU")
        XCTAssertFalse(otherPad.isWootingUwU)

        let clock = ManualClock(initialMs: 1_000)
        let sink = SpySink()
        let uwuBinding = MacroBinding(
            id: "uwu-z-dictate",
            name: "UwU Z Dictate",
            enabled: true,
            trigger: KeybindTrigger(
                scope: .device,
                deviceVid: 0x31E3,
                devicePid: 0x1510,
                deviceName: "UwU",
                key: "z",
                modifiers: [],
                gesture: .singleTap
            ),
            action: .serviceCall(serviceId: "speak", action: "dictation_toggle", arguments: [:])
        )
        let dispatcher = MacroDispatcher(
            clock: clock,
            gestureEngine: GestureEngine(keyCapabilities: ["z": [.singleTap]]),
            baseBindings: [uwuBinding],
            sink: sink
        )

        // 1. Normal MacBook keyboard "z" MUST NEVER trigger the Wooting UwU device-scoped binding.
        _ = try dispatcher.handleGlobalHotkey(UnifiedInputEvent(
            source: .globalHotkey, key: "z", phase: .down, timestampMs: clock.nowMs()
        ))
        clock.advance(ms: 20)
        let macOutcomes = try dispatcher.handleGlobalHotkey(UnifiedInputEvent(
            source: .globalHotkey, key: "z", phase: .up, timestampMs: clock.nowMs()
        ))
        XCTAssertTrue(macOutcomes.allSatisfy { $0.bindingId == nil && !$0.controlCallDispatched })
        XCTAssertTrue(sink.snapshot().0.isEmpty)

        // 2. Different USB keypad "z" MUST NOT trigger the Wooting UwU binding.
        clock.advance(ms: 100)
        _ = try dispatcher.handleHidKeypadEvent(UnifiedInputEvent(
            source: .hidKeypad, key: "z", phase: .down, timestampMs: clock.nowMs(),
            deviceVid: otherPad.vendorId, devicePid: otherPad.productId, deviceName: otherPad.shortDisplayName
        ))
        clock.advance(ms: 20)
        let otherOutcomes = try dispatcher.handleHidKeypadEvent(UnifiedInputEvent(
            source: .hidKeypad, key: "z", phase: .up, timestampMs: clock.nowMs(),
            deviceVid: otherPad.vendorId, devicePid: otherPad.productId, deviceName: otherPad.shortDisplayName
        ))
        XCTAssertTrue(otherOutcomes.allSatisfy { $0.bindingId == nil })
        XCTAssertTrue(sink.snapshot().0.isEmpty)

        // 3. Wooting UwU "z" (even while MacBook "z" is simultaneously held!) MUST fire the UwU binding cleanly.
        clock.advance(ms: 100)
        _ = try dispatcher.handleGlobalHotkey(UnifiedInputEvent(
            source: .globalHotkey, key: "z", phase: .down, timestampMs: clock.nowMs()
        ))
        let mockHid = MockHidKeypadSource(trusted: true, devices: [uwuRgb])
        final class FiredBox: @unchecked Sendable {
            private let lock = NSLock()
            var list: [DispatchOutcome] = []
            func add(_ o: [DispatchOutcome]) { lock.lock(); list.append(contentsOf: o); lock.unlock() }
            func get() -> [DispatchOutcome] { lock.lock(); defer { lock.unlock() }; return list }
        }
        let fired = FiredBox()
        try mockHid.start(
            onEvent: { ev in
                if let out = try? dispatcher.handleHidKeypadEvent(ev) {
                    fired.add(out)
                }
            },
            onDevicesChanged: { _ in }
        )
        mockHid.emitKey(device: uwuRgb, key: "z", phase: .down, timestampMs: clock.nowMs())
        clock.advance(ms: 15)
        mockHid.emitKey(device: uwuRgb, key: "z", phase: .up, timestampMs: clock.nowMs())
        mockHid.stop()

        let uwuOutcomes = fired.get()
        XCTAssertEqual(uwuOutcomes.count, 1)
        XCTAssertEqual(uwuOutcomes[0].bindingId, "uwu-z-dictate")
        XCTAssertTrue(uwuOutcomes[0].controlCallDispatched)
        XCTAssertEqual(sink.snapshot().0.count, 1)
        XCTAssertEqual(sink.snapshot().0[0].action, "dictation_toggle")
    }

    // MARK: - 4. Selective CGEventTap Swallowing & Fail-Closed TCC

    func testCGEventTapSelectiveSwallowingAndFailClosedInputMonitoring() {
        let tap = CGEventTapHotkeySource(trustChecker: { true })

        // Empty swallow table never blocks anything.
        XCTAssertFalse(tap.shouldSwallow(key: "z", modifiers: []))

        // Bound global shortcut ⌘⇧F13 is selectively swallowed (canonical & vk_105).
        tap.updateSwallowedShortcuts([GlobalShortcutMatch(key: "f13", modifiers: ["cmd", "shift"])])
        XCTAssertTrue(tap.shouldSwallow(key: "f13", modifiers: ["cmd", "shift"]))
        XCTAssertTrue(tap.shouldSwallow(key: "vk_105", modifiers: ["cmd", "shift"]))

        // Normal typing & other modifier combos are NEVER swallowed.
        XCTAssertFalse(tap.shouldSwallow(key: "z", modifiers: []))
        XCTAssertFalse(tap.shouldSwallow(key: "space", modifiers: []))
        XCTAssertFalse(tap.shouldSwallow(key: "f13", modifiers: []))
        XCTAssertFalse(tap.shouldSwallow(key: "f13", modifiers: ["cmd"]))

        // IOHIDManagerKeypadSource fails closed when Input Monitoring TCC is denied.
        let deniedHid = IOHIDManagerKeypadSource(trustChecker: { false })
        XCTAssertThrowsError(try deniedHid.start(onEvent: { _ in }, onDevicesChanged: { _ in })) { err in
            XCTAssertEqual(err as? HidKeypadError, .inputMonitoringPermissionDenied)
        }
    }

    // MARK: - 5. KeybindCaptureController Press-to-Record (Device vs Global & Cancel)

    func testKeybindCaptureControllerAutoScopesDeviceVsGlobalAndCancel() throws {
        let clock = ManualClock(initialMs: 1_000)
        let sink = SpySink()
        let capture = KeybindCaptureController()
        let dispatcher = MacroDispatcher(
            clock: clock,
            gestureEngine: GestureEngine(keyCapabilities: ["z": [.singleTap]]),
            baseBindings: [
                MacroBinding(id: "existing-z", key: "z", gesture: .singleTap, action: .observeOnly(label: "should-not-fire"))
            ],
            sink: sink,
            captureController: capture
        )

        // 1. Arm capture -> ignore pure modifier -> Wooting UwU "z" auto-scopes to .device and suppresses dispatch.
        _ = capture.startCapture(nowMs: clock.nowMs())
        XCTAssertTrue(capture.isCapturing)

        let modOut = try dispatcher.processInput(UnifiedInputEvent(
            source: .globalHotkey, key: "cmd", modifiers: ["cmd"], phase: .down, timestampMs: clock.nowMs()
        ))
        XCTAssertTrue(modOut.isEmpty)
        XCTAssertTrue(capture.isCapturing)

        let uwuOut = try dispatcher.processInput(UnifiedInputEvent(
            source: .hidKeypad, key: "z", phase: .down, timestampMs: clock.nowMs(),
            deviceVid: 0x31E3, devicePid: 0x1510, deviceName: "UwU"
        ))
        XCTAssertTrue(uwuOut.isEmpty)
        XCTAssertFalse(capture.isCapturing, "Capture must auto-disarm after one-shot trigger")
        XCTAssertTrue(sink.snapshot().1.isEmpty, "Bound macro must NOT fire during capture")

        let uwuCaptured = capture.status().captured
        XCTAssertEqual(uwuCaptured?.scope, .device)
        XCTAssertEqual(uwuCaptured?.deviceVid, 0x31E3)
        XCTAssertEqual(uwuCaptured?.devicePid, 0x1510)
        XCTAssertEqual(uwuCaptured?.key, "z")
        XCTAssertEqual(uwuCaptured?.displayLabel, "UwU · Z")

        // 2. Re-arm capture -> main keyboard CGEventTap vk_105 + cmd+shift auto-scopes to .global ("⌘⇧F13").
        _ = capture.startCapture(nowMs: clock.nowMs())
        _ = try dispatcher.processInput(UnifiedInputEvent(
            source: .globalHotkey, key: "vk_105", modifiers: ["cmd", "shift"], phase: .down, timestampMs: clock.nowMs()
        ))
        let globalCaptured = capture.status().captured
        XCTAssertEqual(globalCaptured?.scope, .global)
        XCTAssertNil(globalCaptured?.deviceVid)
        XCTAssertEqual(globalCaptured?.key, "f13")
        XCTAssertEqual(globalCaptured?.modifiers, ["cmd", "shift"])
        XCTAssertEqual(globalCaptured?.displayLabel, "⌘⇧F13")

        // 3. Re-arm capture -> stopCapture cancels cleanly.
        _ = capture.startCapture(nowMs: clock.nowMs())
        let cancelled = capture.stopCapture()
        XCTAssertFalse(cancelled.active)
        XCTAssertNil(cancelled.captured)
    }

    // MARK: - 6. All New `macros.*` RPCs & Off-Lock `MacroActionExecutor`

    func testAllMacrosRpcsAndOffLockActionExecutor() throws {
        let root = try makeTempDir(prefix: "owo-rpcs")
        defer { try? FileManager.default.removeItem(at: root) }
        let vault = MacroVault(directoryURL: root.appendingPathComponent("macros", isDirectory: true))

        let clock = ManualClock(initialMs: 5_000)
        let sink = SpySink()
        let executor = SpyMacroActionExecutor()

        final class PanelState: @unchecked Sendable {
            private let lock = NSLock()
            var opens = 0
            var closes = 0
            func incOpen() -> Bool { lock.lock(); opens += 1; lock.unlock(); return true }
            func incClose() -> Bool { lock.lock(); closes += 1; lock.unlock(); return true }
            func counts() -> (Int, Int) { lock.lock(); defer { lock.unlock() }; return (opens, closes) }
        }
        let panel = PanelState()

        let uwu = HidDeviceInfo(vendorId: 0x31E3, productId: 0x1510, productName: "Wooting UwU RGB", seized: true)
        let host = ClosureMacroDispatcherHostPort()
        host.devicesHandler = { [uwu] }
        host.trustStatusHandler = { (accessibility: true, inputMonitoring: true) }
        let dispatcher = MacroDispatcher(
            clock: clock,
            baseBindings: [],
            sink: sink,
            actionExecutor: executor,
            vault: vault,
            host: host,
            onPanelOpen: { panel.incOpen() },
            onPanelClose: { panel.incClose() }
        )

        // 1. macros.list (initially empty)
        let emptyList = try dispatcher.handleServiceCall(action: "list", arguments: [:])
        XCTAssertEqual(emptyList["bindings"]?.arrayValue?.count, 0)

        // 2. macros.upsert (shell + clipboard) persists to MacroVault
        let shellBinding = MacroBinding(
            id: "uwu-x-shell",
            name: "Run Echo",
            enabled: true,
            trigger: KeybindTrigger(scope: .device, deviceVid: 0x31E3, devicePid: 0x1510, deviceName: "UwU", key: "x"),
            action: .shellCommand(command: "/bin/echo", args: ["uwu"], cwd: "/tmp")
        )
        let clipBinding = MacroBinding(
            id: "global-c-clip",
            name: "Paste Signature",
            enabled: true,
            trigger: KeybindTrigger(scope: .global, key: "f14", modifiers: ["cmd", "shift"]),
            action: .clipboardText(text: "OwO!", autoPaste: true)
        )
        let upsert1 = try dispatcher.handleServiceCall(
            action: "upsert",
            arguments: ["binding": .object(try encodeToJSONObject(shellBinding))]
        )
        XCTAssertEqual(upsert1["total"]?.intValue, 1)
        let upsert2 = try dispatcher.handleServiceCall(
            action: "upsert",
            arguments: ["binding": .object(try encodeToJSONObject(clipBinding))]
        )
        XCTAssertEqual(upsert2["total"]?.intValue, 2)
        XCTAssertEqual(try vault.loadBindings()?.count, 2)

        let listed = try dispatcher.handleServiceCall(action: "list", arguments: [:])
        XCTAssertEqual(listed["bindings"]?.arrayValue?.count, 2)

        // 3. macros.trigger executes shellCommand & clipboardText through MacroActionExecutor
        let trigShell = try dispatcher.handleServiceCall(action: "trigger", arguments: ["id": .string("uwu-x-shell")])
        XCTAssertEqual(trigShell["triggered"]?.boolValue, true)
        XCTAssertEqual(trigShell["control_dispatched"]?.boolValue, true)

        let trigClip = try dispatcher.handleServiceCall(action: "trigger", arguments: ["id": .string("global-c-clip")])
        XCTAssertEqual(trigClip["triggered"]?.boolValue, true)

        let (shells, clips) = executor.snapshot()
        XCTAssertEqual(shells.count, 1)
        XCTAssertEqual(shells[0].command, "/bin/echo")
        XCTAssertEqual(shells[0].args, ["uwu"])
        XCTAssertEqual(clips.count, 1)
        XCTAssertEqual(clips[0].text, "OwO!")
        XCTAssertEqual(clips[0].autoPaste, true)

        // 4. macros.devices
        let devicesRes = try dispatcher.handleServiceCall(action: "devices", arguments: [:])
        XCTAssertEqual(devicesRes["devices"]?.arrayValue?.count, 1)
        XCTAssertEqual(devicesRes["input_monitoring_trusted"]?.boolValue, true)

        // 5. macros.capture_start / macros.capture_stop
        let capStart = try dispatcher.handleServiceCall(action: "capture_start", arguments: ["timeout_ms": .int(5_000)])
        XCTAssertEqual(capStart["active"]?.boolValue, true)
        _ = try dispatcher.processInput(UnifiedInputEvent(
            source: .hidKeypad, key: "c", phase: .down, timestampMs: clock.nowMs(),
            deviceVid: 0x31E3, devicePid: 0x1510, deviceName: "UwU"
        ))
        let capStop = try dispatcher.handleServiceCall(action: "capture_stop", arguments: [:])
        XCTAssertEqual(capStop["active"]?.boolValue, false)
        XCTAssertEqual(capStop["captured"]?.objectValue?["key"]?.stringValue, "c")

        // 6. macros.panel_open / macros.panel_close
        let openRes = try dispatcher.handleServiceCall(action: "panel_open", arguments: [:])
        let closeRes = try dispatcher.handleServiceCall(action: "panel_close", arguments: [:])
        XCTAssertEqual(openRes["opened"]?.boolValue, true)
        XCTAssertEqual(closeRes["closed"]?.boolValue, true)
        XCTAssertEqual(panel.counts().0, 1)
        XCTAssertEqual(panel.counts().1, 1)

        // 7. macros.status reports binding count, devices, and trust
        let statusRes = try dispatcher.handleServiceCall(action: "status", arguments: [:])
        XCTAssertEqual(statusRes["binding_count"]?.intValue, 2)
        XCTAssertEqual(statusRes["connected_devices"]?.intValue, 1)
        XCTAssertEqual(statusRes["accessibility_trusted"]?.boolValue, true)
        XCTAssertEqual(statusRes["input_monitoring_trusted"]?.boolValue, true)

        // 8. macros.delete persists removal
        let delRes = try dispatcher.handleServiceCall(action: "delete", arguments: ["id": .string("uwu-x-shell")])
        XCTAssertEqual(delRes["deleted"]?.boolValue, true)
        XCTAssertEqual(try vault.loadBindings()?.count, 1)

        // 9. Verify AbilityManifest v2 exposes all expected commands cleanly
        let manifest = MacroDispatcher.defaultAbilityManifest()
        try manifest.validate()
        let cmdNames = Set(manifest.commands.map(\.name))
        for expected in [
            "macros.inject", "macros.list_layers", "macros.status",
            "macros.list", "macros.upsert", "macros.delete", "macros.trigger",
            "macros.devices", "macros.capture_start", "macros.capture_stop",
            "macros.panel_open", "macros.panel_close", "macros.request_permission", "macros.relaunch",
        ] {
            XCTAssertTrue(cmdNames.contains(expected), "AbilityManifest missing command \(expected)")
        }
    }

    // MARK: - 7. Standalone Boot Fallback Without `owod.sock` + Reconnect Reconciliation + Live `config.changed`

    func testStandaloneBootFallbackWithoutOwodSockAndReconnectReconciliation() throws {
        let root = try makeTempDir(prefix: "owo-standalone")
        defer { try? FileManager.default.removeItem(at: root) }

        let sockPath = "/tmp/owo-st-\(UUID().uuidString.prefix(8))/owod.sock"
        let sockDir = URL(fileURLWithPath: sockPath).deletingLastPathComponent().path
        defer { try? FileManager.default.removeItem(atPath: sockDir) }

        let vault = MacroVault(directoryURL: root.appendingPathComponent("products/macros", isDirectory: true))
        let uwu = HidDeviceInfo(vendorId: 0x31E3, productId: 0x1510, productName: "Wooting UwU RGB")

        // Pre-populate vault with a Wooting UwU local shell macro and dirty standalone LKG config.
        let uwuBinding = MacroBinding(
            id: "uwu-offline-shell",
            name: "Offline UwU",
            enabled: true,
            trigger: KeybindTrigger(
                scope: .device,
                deviceVid: 0x31E3,
                devicePid: 0x1510,
                deviceName: "UwU",
                key: "z",
                gesture: .singleTap
            ),
            action: .shellCommand(command: "/bin/echo", args: ["offline-ok"], cwd: nil)
        )
        try vault.saveBindings([uwuBinding])
        try vault.saveLKGConfig(MacroLKGConfig(
            chordWindowMs: 45,
            doubleTapWindowMs: 120,
            holdThresholdMs: 500,
            seizeWootingUwU: true,
            configRev: 0,
            standaloneDirtyKeys: ["macros.chord_window_ms", "macros.seize_wooting_uwu"]
        ))

        let executor = SpyMacroActionExecutor()
        let offlineShellFired = expectation(description: "Wooting UwU shell macro fired offline without owod.sock")
        executor.onShellInvoked = { offlineShellFired.fulfill() }

        let mockHid = MockHidKeypadSource(trusted: true, devices: [uwu])
        let mockHotkey = NoOpHotkeySource()

        final class LoopControl: @unchecked Sendable {
            private let lock = NSLock()
            var keepRunning = true
            var dispatcher: MacroDispatcher?
            var errorEvents: [String] = []
            func stop() { lock.lock(); keepRunning = false; lock.unlock() }
            func shouldRun() -> Bool { lock.lock(); defer { lock.unlock() }; return keepRunning }
            func setDispatcher(_ d: MacroDispatcher) { lock.lock(); dispatcher = d; lock.unlock() }
            func getDispatcher() -> MacroDispatcher? { lock.lock(); defer { lock.unlock() }; return dispatcher }
            func addError(_ ev: String) { lock.lock(); errorEvents.append(ev); lock.unlock() }
            func errors() -> [String] { lock.lock(); defer { lock.unlock() }; return errorEvents }
        }
        let control = LoopControl()
        let dispatcherReady = expectation(description: "standalone dispatcher booted")

        let runnerDone = expectation(description: "daemon exited cleanly")
        DispatchQueue.global(qos: .userInitiated).async {
            let code = MacroDaemonRunner.run(
                socketPath: sockPath,
                once: false,
                hotkeySource: mockHotkey,
                hidSource: mockHid,
                vault: vault,
                actionExecutor: executor,
                standaloneFallback: true,
                reconnectOnDisconnect: false,
                shouldContinue: { control.shouldRun() },
                onDispatcherReady: { d in
                    control.setDispatcher(d)
                    dispatcherReady.fulfill()
                },
                onError: { ev, _, _ in control.addError(ev) }
            )
            XCTAssertEqual(code, 0)
            runnerDone.fulfill()
        }

        // 1. Daemon boots cleanly in standalone mode despite missing owod.sock!
        wait(for: [dispatcherReady], timeout: 3.0)
        XCTAssertTrue(control.errors().contains("standalone_fallback"))
        XCTAssertTrue(mockHid.seizeEnabled(), "Standalone LKG seize_wooting_uwu=true must be applied on boot")

        // 2. Press Wooting UwU "z" offline -> fires shellCommand without owod.sock!
        let nowMs = UptimeClock().nowMs()
        mockHid.emitKey(device: uwu, key: "z", phase: .down, timestampMs: nowMs)
        mockHid.emitKey(device: uwu, key: "z", phase: .up, timestampMs: nowMs + 10)
        wait(for: [offlineShellFired], timeout: 2.0)

        // 3. Now bring up a mock `owod` at `sockPath` -> ReconnectMachine auto-connects, reconciles dirty keys,
        //    and applies live `config.changed` hot-reload!
        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        final class ServerCapture: @unchecked Sendable {
            private let lock = NSLock()
            var seededKeys: [String: JSONValue] = [:]
            var err: Error?
            func setSeeded(_ m: [String: JSONValue]) { lock.lock(); seededKeys = m; lock.unlock() }
            func setErr(_ e: Error) { lock.lock(); err = e; lock.unlock() }
            func snapshot() -> ([String: JSONValue], Error?) { lock.lock(); defer { lock.unlock() }; return (seededKeys, err) }
        }
        let serverCap = ServerCapture()
        let reconnectVerified = expectation(description: "owod reconnect reconciled dirty keys and pushed config.changed")

        DispatchQueue.global(qos: .userInitiated).async {
            do {
                let conn = try listener.acceptVerified(timeoutMs: 4_000)
                defer { conn.close() }

                func recv() throws -> WireEnvelope {
                    let hdr = try conn.readExact(count: FRAME_HEADER_LEN)
                    let len = try WireCodec.validateJsonFrameHeader(WireCodec.readHeaderWord(hdr))
                    return try WireCodec.decodePayload(try conn.readExact(count: len))
                }
                func send(_ env: WireEnvelope) throws {
                    try conn.writeAll(try WireCodec.encodeEnvelope(env))
                }

                guard case .req(let hId, "hello", _) = try recv() else { throw OwoCtlError.invalidFrame("hello") }
                try send(.resOk(id: hId, result: try encodeToJSONObject(HelloResult(
                    daemonVersion: "2.0.0", sessionId: "ses_1122334455667788",
                    pingIntervalMs: 0, idleTimeoutMs: 45_000, clientId: "cli_reconn", hubEpoch: 1
                ))))
                guard case .req(let rId, "service.register", _) = try recv() else { throw OwoCtlError.invalidFrame("service.register") }
                try send(.resOk(id: rId, result: try encodeToJSONObject(RegisterResult(registered: true, serviceId: "macros", registryRev: 1))))
                guard case .req(let publishId, "state.publish", let stateParams) = try recv(),
                      stateParams["key"] == .string("macros.paused"),
                      stateParams["payload"]?.objectValue?["paused"] == .bool(false) else {
                    throw OwoCtlError.invalidFrame("expected initial pause state")
                }
                try send(.resOk(id: publishId, result: [:]))
                guard case .req(let permPubId, "state.publish", let permParams) = try recv(),
                      permParams["key"] == .string("permissions"),
                      permParams["payload"]?.objectValue?["schema_version"] == .int(1) else {
                    throw OwoCtlError.invalidFrame("expected initial permissions state")
                }
                try send(.resOk(id: permPubId, result: [:]))
                guard case .req(let sId, "events.subscribe", _) = try recv() else { throw OwoCtlError.invalidFrame("events.subscribe") }
                try send(.resOk(id: sId, result: try encodeToJSONObject(EventSubscribeResult(subscribed: ["hw.input.key", "config.changed"], hubEpoch: 1, seq: 1))))
                guard case .req(let wId, "state.watch", _) = try recv() else { throw OwoCtlError.invalidFrame("watch") }
                try send(.resOk(id: wId, result: try encodeToJSONObject(StateWatchResult(subscribed: true, snapshot: [], hubEpoch: 1, seq: 1))))
                guard case .req(let dId, "service.discover", _) = try recv() else { throw OwoCtlError.invalidFrame("discover") }
                try send(.resOk(id: dId, result: try encodeToJSONObject(ServiceDiscoverResult(products: []))))

                // First-connect reconciliation: config.get followed by config.set seeding dirty macros.* keys!
                guard case .req(let g1Id, "config.get", _) = try recv() else { throw OwoCtlError.invalidFrame("config.get 1") }
                try send(.resOk(id: g1Id, result: ["config_rev": .int(1), "config": .object([:])]))

                guard case .req(let setId, "config.set", let setParams) = try recv() else { throw OwoCtlError.invalidFrame("config.set") }
                var seeded: [String: JSONValue] = [:]
                for item in setParams["entries"]?.arrayValue ?? [] {
                    if let k = item.objectValue?["key"]?.stringValue, let v = item.objectValue?["value"] {
                        seeded[k] = v
                    }
                }
                serverCap.setSeeded(seeded)
                try send(.resOk(id: setId, result: ["config_rev": .int(2), "changed_keys": .array(seeded.keys.map { .string($0) })]))
                guard case .req(let cfgPub1Id, "state.publish", let cfgPub1Params) = try recv(),
                      cfgPub1Params["key"] == .string("macros.applied_config") else {
                    throw OwoCtlError.invalidFrame("macros.applied_config 1")
                }
                try send(.resOk(id: cfgPub1Id, result: [:]))

                // Push live config.changed updating macros.hold_threshold_ms -> 420 and seize -> false!
                try send(.notify(method: "event.emit", seq: 2, tsMs: 1_700_000_000_000, params: [
                    "topic": .string("config.changed"),
                    "source_service": .string("owod"),
                    "payload": .object([
                        "config_rev": .int(3),
                        "changed_keys": .array([.string("macros.hold_threshold_ms"), .string("macros.seize_wooting_uwu")]),
                        "origin_client_id": .string("cli_other"),
                    ]),
                ]))

                guard case .req(let d2Id, "service.discover", _) = try recv() else { throw OwoCtlError.invalidFrame("discover 2") }
                try send(.resOk(id: d2Id, result: try encodeToJSONObject(ServiceDiscoverResult(products: []))))

                guard case .req(let g2Id, "config.get", _) = try recv() else { throw OwoCtlError.invalidFrame("config.get 2") }
                try send(.resOk(id: g2Id, result: [
                    "config_rev": .int(3),
                    "config": .object([
                        "macros.chord_window_ms": .int(45),
                        "macros.double_tap_window_ms": .int(120),
                        "macros.hold_threshold_ms": .int(420),
                        "macros.seize_wooting_uwu": .bool(false),
                    ]),
                ]))
                guard case .req(let cfgPub2Id, "state.publish", let cfgPub2Params) = try recv(),
                      cfgPub2Params["key"] == .string("macros.applied_config") else {
                    throw OwoCtlError.invalidFrame("macros.applied_config 2")
                }
                try send(.resOk(id: cfgPub2Id, result: [:]))

                for (offset, paused) in [true, true, false].enumerated() {
                    let id = UInt64(10 + offset)
                    try send(.req(id: id, method: "service.call", params: [
                        "service_id": .string("macros"),
                        "action": .string("set_paused"),
                        "arguments": .object(["paused": .bool(paused)]),
                    ]))
                    guard case .req(let pub, "state.publish", let params) = try recv(),
                          params["payload"]?.objectValue?["paused"] == .bool(paused) else {
                        throw OwoCtlError.invalidFrame("expected published pause state")
                    }
                    try send(.resOk(id: pub, result: [:]))
                    guard case .resOk(let replyId, let result) = try recv(), replyId == id,
                          result["paused"] == .bool(paused) else {
                        throw OwoCtlError.invalidFrame("expected pause acknowledgement")
                    }
                }

                // Confirm RPC parity live over socket (`macros.list`) before ending.
                try send(.req(id: 2, method: "service.call", params: [
                    "service_id": .string("macros"),
                    "action": .string("list"),
                    "arguments": .object([:]),
                ]))
                guard case .resOk(let listId, let listRes) = try recv(), listId == 2,
                    listRes["bindings"]?.arrayValue?.count == 1
                else {
                    throw OwoCtlError.invalidFrame("macros.list reply mismatch")
                }
            } catch {
                serverCap.setErr(error)
            }
            reconnectVerified.fulfill()
        }

        wait(for: [reconnectVerified], timeout: 5.0)
        control.stop()
        wait(for: [runnerDone], timeout: 3.0)

        let (seeded, serverErr) = serverCap.snapshot()
        XCTAssertNil(serverErr, "Mock owod error: \(String(describing: serverErr))")
        XCTAssertEqual(seeded["macros.chord_window_ms"], .int(45))
        XCTAssertEqual(seeded["macros.seize_wooting_uwu"], .bool(true))

        // Verify hot-reloaded timing + seize flag + clean LKG persisted on disk.
        XCTAssertEqual(control.getDispatcher()?.gestureEngine.config.holdThresholdMs, 420)
        XCTAssertFalse(mockHid.seizeEnabled())
        let savedLKG = try vault.loadLKGConfig()
        XCTAssertEqual(savedLKG?.holdThresholdMs, 420)
        XCTAssertEqual(savedLKG?.seizeWootingUwU, false)
        XCTAssertEqual(savedLKG?.standaloneDirtyKeys, [])
    }
}
