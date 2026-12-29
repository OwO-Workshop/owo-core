import AppKit
import Darwin
import Foundation
import OwoKit
import XCTest
@testable import OwoCtlSwift
@testable import OwoMacros
@testable import OwoMacrosUI

private final class MutableMockHotkeySource: GlobalHotkeySource, MacroAccessibilityProbe, @unchecked Sendable {
    private let lock = NSLock()
    private var axTrusted: Bool
    private var imTrusted: Bool
    private var promptGrantsOnCall: Bool
    private(set) var promptCallCount = 0
    private(set) var startAttempts = 0
    private(set) var startedCount = 0
    private(set) var stopCount = 0

    init(axTrusted: Bool = false, imTrusted: Bool = false, promptGrantsOnCall: Bool = false) {
        self.axTrusted = axTrusted
        self.imTrusted = imTrusted
        self.promptGrantsOnCall = promptGrantsOnCall
    }

    func setAccessibilityTrusted(_ trusted: Bool) {
        lock.lock()
        axTrusted = trusted
        lock.unlock()
    }

    func isAccessibilityTrusted() -> Bool {
        lock.lock(); defer { lock.unlock() }; return axTrusted
    }

    func isInputMonitoringTrusted() -> Bool {
        lock.lock(); defer { lock.unlock() }; return imTrusted
    }

    func requestAccessibilityAccess() -> Bool {
        lock.lock()
        promptCallCount += 1
        if promptGrantsOnCall {
            axTrusted = true
        }
        let result = axTrusted
        lock.unlock()
        return result
    }

    func start(handler: @escaping @Sendable (UnifiedInputEvent) -> Void) throws {
        lock.lock()
        startAttempts += 1
        let ok = axTrusted
        if ok {
            startedCount += 1
        }
        lock.unlock()
        guard ok else {
            throw GlobalHotkeyError.accessibilityPermissionDenied
        }
    }

    func stop() {
        lock.lock()
        stopCount += 1
        lock.unlock()
    }

    func counts() -> (prompts: Int, attempts: Int, started: Int) {
        lock.lock(); defer { lock.unlock() }
        return (promptCallCount, startAttempts, startedCount)
    }
}

private final class MutableMockHidSource: HidKeypadSource, MacroInputMonitoringProbe, @unchecked Sendable {
    private let lock = NSLock()
    private var status: MacroPermissionStatus
    private var forceOpenDenied: Bool
    private var promptGrantsOnCall: Bool
    private(set) var promptCallCount = 0
    private(set) var startAttempts = 0
    private(set) var startedCount = 0

    init(
        status: MacroPermissionStatus = .denied,
        forceOpenDenied: Bool = false,
        promptGrantsOnCall: Bool = false
    ) {
        self.status = status
        self.forceOpenDenied = forceOpenDenied
        self.promptGrantsOnCall = promptGrantsOnCall
    }

    func setStatus(_ newStatus: MacroPermissionStatus, forceOpenDenied: Bool = false) {
        lock.lock()
        self.status = newStatus
        self.forceOpenDenied = forceOpenDenied
        lock.unlock()
    }

    func isInputMonitoringTrusted() -> Bool {
        lock.lock(); defer { lock.unlock() }; return status == .granted
    }

    func inputMonitoringAccessStatus() -> MacroPermissionStatus {
        lock.lock(); defer { lock.unlock() }; return status
    }

    func requestInputMonitoringAccess() -> Bool {
        lock.lock()
        promptCallCount += 1
        if promptGrantsOnCall {
            status = .granted
        }
        let ok = status == .granted
        lock.unlock()
        return ok
    }

    func connectedDevices() -> [HidDeviceInfo] { [] }
    func setSeizeWootingUwU(_ seize: Bool) {}

    func start(
        onEvent: @escaping @Sendable (UnifiedInputEvent) -> Void,
        onDevicesChanged: @escaping @Sendable ([HidDeviceInfo]) -> Void
    ) throws {
        lock.lock()
        startAttempts += 1
        let allow = (status == .granted && !forceOpenDenied)
        if allow {
            startedCount += 1
        }
        lock.unlock()
        guard allow else {
            throw HidKeypadError.inputMonitoringPermissionDenied
        }
    }

    func stop() {}

    func counts() -> (prompts: Int, attempts: Int, started: Int) {
        lock.lock(); defer { lock.unlock() }
        return (promptCallCount, startAttempts, startedCount)
    }
}

private final class ToggleableKeystrokeExecutor: MacroActionExecutor, @unchecked Sendable {
    private let lock = NSLock()
    private var trusted: Bool
    private var executedKeystrokes: [String] = []
    private var executedAutoPastes: [String] = []

    init(trusted: Bool) {
        self.trusted = trusted
    }

    func setTrusted(_ trusted: Bool) {
        lock.lock()
        self.trusted = trusted
        lock.unlock()
    }

    func executeShellCommand(
        command: String,
        args: [String],
        cwd: String?,
        completion: @escaping @Sendable (Result<Int32, Error>) -> Void
    ) {
        completion(.success(0))
    }

    func executeClipboardText(
        text: String,
        autoPaste: Bool,
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        lock.lock()
        let ok = trusted
        if ok || !autoPaste {
            executedAutoPastes.append(text)
        }
        lock.unlock()
        if autoPaste && !ok {
            completion(.failure(GlobalHotkeyError.accessibilityPermissionDenied))
        } else {
            completion(.success(()))
        }
    }

    func executeKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        lock.lock()
        let ok = trusted
        if ok {
            executedKeystrokes.append(key)
        }
        lock.unlock()
        if ok {
            completion(.success(()))
        } else {
            completion(.failure(GlobalHotkeyError.accessibilityPermissionDenied))
        }
    }

    func repostKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        completion(.success(()))
    }

    func snapshot() -> (keystrokes: [String], autoPastes: [String]) {
        lock.lock(); defer { lock.unlock() }
        return (executedKeystrokes, executedAutoPastes)
    }
}

final class PermissionsSigningReconnectTests: XCTestCase {
    // MARK: - Shared Mock `owod` Handshake Helper

    private static func recvEnvelope(_ conn: UnixSocketStream) throws -> WireEnvelope {
        let hdr = try conn.readExact(count: FRAME_HEADER_LEN)
        let len = try WireCodec.validateJsonFrameHeader(WireCodec.readHeaderWord(hdr))
        return try WireCodec.decodePayload(try conn.readExact(count: len))
    }

    private static func sendEnvelope(_ conn: UnixSocketStream, _ env: WireEnvelope) throws {
        try conn.writeAll(try WireCodec.encodeEnvelope(env))
    }

    private static func performMockOwodHandshake(
        _ conn: UnixSocketStream,
        clientId: String,
        failOnDiscover: Bool = false,
        expectConfigGet: Bool = true
    ) throws {
        guard case .req(let hId, "hello", _) = try recvEnvelope(conn) else {
            throw OwoCtlError.invalidFrame("hello")
        }
        try sendEnvelope(conn, .resOk(id: hId, result: try encodeToJSONObject(HelloResult(
            daemonVersion: "2.0.0", sessionId: "ses_1111222233334444",
            pingIntervalMs: 0, idleTimeoutMs: 45_000, clientId: clientId, hubEpoch: 1
        ))))
        guard case .req(let rId, "service.register", _) = try recvEnvelope(conn) else {
            throw OwoCtlError.invalidFrame("service.register")
        }
        try sendEnvelope(conn, .resOk(id: rId, result: try encodeToJSONObject(RegisterResult(
            registered: true, serviceId: "macros", registryRev: 1
        ))))
        guard case .req(let pId, "state.publish", _) = try recvEnvelope(conn) else {
            throw OwoCtlError.invalidFrame("pause state.publish")
        }
        try sendEnvelope(conn, .resOk(id: pId, result: [:]))
        guard case .req(let permId, "state.publish", let permParams) = try recvEnvelope(conn),
              permParams["key"] == .string("permissions"),
              permParams["payload"]?.objectValue?["schema_version"] == .int(1)
        else {
            throw OwoCtlError.invalidFrame("permissions state.publish")
        }
        try sendEnvelope(conn, .resOk(id: permId, result: [:]))
        guard case .req(let sId, "events.subscribe", _) = try recvEnvelope(conn) else {
            throw OwoCtlError.invalidFrame("events.subscribe")
        }
        try sendEnvelope(conn, .resOk(id: sId, result: try encodeToJSONObject(EventSubscribeResult(
            subscribed: ["hw.input.key", "config.changed"], hubEpoch: 1, seq: 1
        ))))
        guard case .req(let wId, "state.watch", _) = try recvEnvelope(conn) else {
            throw OwoCtlError.invalidFrame("state.watch")
        }
        try sendEnvelope(conn, .resOk(id: wId, result: try encodeToJSONObject(StateWatchResult(
            subscribed: true, snapshot: [], hubEpoch: 1, seq: 1
        ))))
        guard case .req(let dId, "service.discover", _) = try recvEnvelope(conn) else {
            throw OwoCtlError.invalidFrame("service.discover")
        }
        if failOnDiscover {
            return
        }
        try sendEnvelope(conn, .resOk(id: dId, result: try encodeToJSONObject(ServiceDiscoverResult(products: []))))
        if expectConfigGet {
            guard case .req(let gId, "config.get", _) = try recvEnvelope(conn) else {
                throw OwoCtlError.invalidFrame("config.get")
            }
            try sendEnvelope(conn, .resOk(id: gId, result: ["config_rev": .int(1), "config": .object([:])]))
        }
        guard case .req(let cfgPubId, "state.publish", let cfgPubParams) = try recvEnvelope(conn),
              cfgPubParams["key"] == .string("macros.applied_config")
        else {
            throw OwoCtlError.invalidFrame("macros.applied_config state.publish")
        }
        try sendEnvelope(conn, .resOk(id: cfgPubId, result: [:]))
    }

    // MARK: - 1. MacroPermissionRuntime auto-rearm with dumb DaemonInputLoop (Zero-Restart & 0% Idle CPU Once Armed)

    func testDaemonInputLoopStaysAliveWhenDeniedAutoRearmsOnNotificationsAndStopsTimerOnceArmed() {
        let hotkey = MutableMockHotkeySource(axTrusted: false)
        let hid = MutableMockHidSource(status: .denied)
        let distCenter = NotificationCenter()
        let appCenter = NotificationCenter()

        final class EventCollector: @unchecked Sendable {
            private let lock = NSLock()
            var errors: [String] = []
            var transitions: [(Bool, Bool, Bool)] = []
            func addError(_ ev: String) { lock.lock(); errors.append(ev); lock.unlock() }
            func addTransition(_ ax: Bool, _ hid: Bool, _ restart: Bool) {
                lock.lock(); transitions.append((ax, hid, restart)); lock.unlock()
            }
            func snapshot() -> ([String], [(Bool, Bool, Bool)]) {
                lock.lock(); defer { lock.unlock() }; return (errors, transitions)
            }
        }
        let collector = EventCollector()
        let axArmedExp = expectation(description: "Accessibility re-armed via com.apple.accessibility.api")
        let allArmedExp = expectation(description: "Input Monitoring re-armed via didBecomeActive and timer stopped")

        let loop = DaemonInputLoop(
            hotkeySource: hotkey,
            hidSource: hid,
            rearmIntervalSec: 10.0, // Long timer proves notifications drive instant re-arm.
            onEvent: { _ in },
            onDevicesChanged: { _ in },
            onError: { ev, _, _ in collector.addError(ev) }
        )
        let runtime = MacroPermissionRuntime(
            adapter: SourceBackedSystemTCCAdapter(hotkeySource: hotkey, hidSource: hid),
            arming: loop,
            guiCapable: true,
            hasHidSource: true,
            onSnapshotChanged: { snap in
                let ax = snap.item(for: .accessibility)?.status == .granted
                let im = snap.item(for: .inputMonitoring)?.status == .granted
                let restart = snap.item(for: .inputMonitoring)?.requiresRestart ?? false
                collector.addTransition(ax, im, restart)
                if ax && !im { axArmedExp.fulfill() }
                if ax && im && !restart { allArmedExp.fulfill() }
            }
        )
        loop.setArmingPass { runtime.performArmingPass() }
        let observers = runtime.installObservers(
            distributedNotificationCenter: distCenter,
            appNotificationCenter: appCenter
        )
        defer { observers.remove() }
        loop.start()
        defer { loop.stop() }

        // Even with BOTH denied, the input loop MUST stay alive with the unarmed timer active.
        XCTAssertTrue(loop.isRunning, "DaemonInputLoop must not exit when both sources start denied")
        XCTAssertTrue(loop.isUnarmedTimerActive)
        XCTAssertEqual(loop.armingState.hotkeyArmed, false)
        XCTAssertEqual(loop.armingState.hidArmed, false)
        XCTAssertFalse(loop.armingState.hotkeyArmed)
        XCTAssertFalse(loop.armingState.hidArmed)

        // 1. Grant Accessibility and post synthetic com.apple.accessibility.api -> instant zero-restart re-arm.
        hotkey.setAccessibilityTrusted(true)
        distCenter.post(name: DaemonInputLoop.accessibilityNotificationName, object: nil)
        wait(for: [axArmedExp], timeout: 2.0)
        XCTAssertTrue(loop.armingState.hotkeyArmed)
        XCTAssertFalse(loop.armingState.hidArmed)
        XCTAssertTrue(loop.isUnarmedTimerActive, "timer remains active while HID is still unarmed")

        // 2. Grant Input Monitoring and post synthetic didBecomeActive -> HID arms and unarmed timer invalidates (0% idle CPU).
        hid.setStatus(.granted)
        appCenter.post(name: NSApplication.didBecomeActiveNotification, object: nil)
        wait(for: [allArmedExp], timeout: 2.0)
        XCTAssertTrue(loop.armingState.hotkeyArmed)
        XCTAssertTrue(loop.armingState.hidArmed)
        XCTAssertFalse(runtime.hidRequiresRestart)
        XCTAssertFalse(loop.isUnarmedTimerActive, "unarmed timer must invalidate once all sources are armed")
        loop.stop()

        // 3. Live Accessibility revocation -> notification tears down dead tap and resumes unarmed timer, then re-grant re-arms.
        let revokedHotkey = MutableMockHotkeySource(axTrusted: true)
        let revokedDistCenter = NotificationCenter()
        let revokedExp = expectation(description: "Accessibility live revocation detected")
        let regrantedExp = expectation(description: "Accessibility re-granted after live revocation")
        let revokedLoop = DaemonInputLoop(
            hotkeySource: revokedHotkey,
            hidSource: nil,
            rearmIntervalSec: 10.0,
            onEvent: { _ in },
            onDevicesChanged: { _ in },
            onError: { _, _, _ in }
        )
        let revokedRuntime = MacroPermissionRuntime(
            adapter: SourceBackedSystemTCCAdapter(hotkeySource: revokedHotkey),
            arming: revokedLoop,
            guiCapable: true,
            onSnapshotChanged: { snap in
                let ax = snap.item(for: .accessibility)?.status == .granted
                if !ax { revokedExp.fulfill() }
                else if revokedHotkey.counts().started >= 2 { regrantedExp.fulfill() }
            }
        )
        revokedLoop.setArmingPass { revokedRuntime.performArmingPass() }
        let revokedObservers = revokedRuntime.installObservers(
            distributedNotificationCenter: revokedDistCenter,
            appNotificationCenter: NotificationCenter()
        )
        defer { revokedObservers.remove() }
        revokedLoop.start()
        defer { revokedLoop.stop() }
        XCTAssertTrue(revokedLoop.armingState.hotkeyArmed)
        revokedHotkey.setAccessibilityTrusted(false)
        revokedDistCenter.post(name: DaemonInputLoop.accessibilityNotificationName, object: nil)
        wait(for: [revokedExp], timeout: 2.0)
        XCTAssertFalse(revokedLoop.armingState.hotkeyArmed)
        XCTAssertTrue(revokedLoop.isUnarmedTimerActive)

        revokedHotkey.setAccessibilityTrusted(true)
        revokedDistCenter.post(name: DaemonInputLoop.accessibilityNotificationName, object: nil)
        wait(for: [regrantedExp], timeout: 2.0)
        XCTAssertTrue(revokedLoop.armingState.hotkeyArmed)
        XCTAssertFalse(revokedLoop.isUnarmedTimerActive)
    }

    func testDaemonInputLoopDetectsMacOS15CachedInputMonitoringDenialAsRequiresRestart() {
        let hotkey = MutableMockHotkeySource(axTrusted: true)
        // Simulates macOS 15: IOHIDCheckAccess reports .granted, yet IOHIDManagerOpen throws kIOReturnNotPermitted.
        let hid = MutableMockHidSource(status: .granted, forceOpenDenied: true)
        let restartExp = expectation(description: "requires_restart flagged on cached HID denial")

        let loop = DaemonInputLoop(
            hotkeySource: hotkey,
            hidSource: hid,
            rearmIntervalSec: 0.05,
            onEvent: { _ in },
            onDevicesChanged: { _ in },
            onError: { _, _, _ in }
        )
        let runtime = MacroPermissionRuntime(
            adapter: SourceBackedSystemTCCAdapter(hotkeySource: hotkey, hidSource: hid),
            arming: loop,
            guiCapable: true,
            hasHidSource: true,
            onSnapshotChanged: { snap in
                let ax = snap.item(for: .accessibility)?.status == .granted
                let im = snap.item(for: .inputMonitoring)?.status == .granted
                let restart = snap.item(for: .inputMonitoring)?.requiresRestart ?? false
                if ax && im && restart {
                    restartExp.fulfill()
                }
            }
        )
        loop.setArmingPass { runtime.performArmingPass() }
        loop.start()
        defer { loop.stop() }

        wait(for: [restartExp], timeout: 2.0)
        XCTAssertTrue(loop.armingState.hotkeyArmed)
        XCTAssertFalse(loop.armingState.hidArmed)
        XCTAssertTrue(runtime.hidRequiresRestart)
        XCTAssertFalse(loop.isUnarmedTimerActive, "timer should stop spinning once restart is required")
    }

    // MARK: - 2. macros.request_permission modes, schemas, and fail-closed validation

    func testRequestPermissionCoversAllModesAndSchemasWithoutRealTCCPopups() throws {
        let clock = ManualClock(initialMs: 10_000)
        let hotkey = MutableMockHotkeySource(axTrusted: false, promptGrantsOnCall: false)
        let hid = MutableMockHidSource(status: .notDetermined, promptGrantsOnCall: false)

        final class SpyState: @unchecked Sendable {
            private let lock = NSLock()
            var openedURLs: [String] = []
            var activations = 0
            var snapshots: [MacroPermissionsSnapshot] = []
            func recordOpen(_ u: String) { lock.lock(); openedURLs.append(u); lock.unlock() }
            func recordActivate() { lock.lock(); activations += 1; lock.unlock() }
            func recordSnap(_ s: MacroPermissionsSnapshot) { lock.lock(); snapshots.append(s); lock.unlock() }
            func read() -> ([String], Int, [MacroPermissionsSnapshot]) {
                lock.lock(); defer { lock.unlock() }; return (openedURLs, activations, snapshots)
            }
        }
        let spy = SpyState()
        let coordinator = MacroPermissionCoordinator(
            hotkeySource: hotkey,
            hidSource: hid,
            clock: clock,
            guiCapable: true,
            openSettingsURL: { url in spy.recordOpen(url); return true },
            activateAppBeforePrompt: { spy.recordActivate() },
            unixTimeProvider: { 1_700_000_000_000 },
            onSnapshotChanged: { spy.recordSnap($0) }
        )

        let host = ClosureMacroDispatcherHostPort()
        host.requestPermissionHandler = { perm, mode in
            coordinator.requestPermission(permission: perm, mode: mode)
        }
        host.permissionsSnapshotHandler = { coordinator.currentSnapshot() }
        let dispatcher = MacroDispatcher(clock: clock, sink: StandaloneControlPlaneSink(), host: host)

        // 1. Accessibility auto -> activates GUI app and calls injectable prompt.
        let axAuto = try dispatcher.handleServiceCall(
            action: "request_permission",
            arguments: ["permission": .string("accessibility"), "mode": .string("auto")]
        )
        XCTAssertEqual(axAuto["permission"], .string("accessibility"))
        XCTAssertEqual(axAuto["status"], .string("denied"))
        XCTAssertEqual(axAuto["action_taken"], .string("prompted"))
        XCTAssertEqual(axAuto["watching"], .bool(true))
        XCTAssertEqual(axAuto["requires_restart"], .bool(false))
        XCTAssertEqual(axAuto["settings_url"], .string(MacroPermissionId.accessibility.settingsURL))
        XCTAssertEqual(hotkey.counts().prompts, 1)

        // 2. Input Monitoring not_determined + auto -> calls injectable IOHIDRequestAccess.
        let hidUnknown = try dispatcher.handleServiceCall(
            action: "request_permission",
            arguments: ["permission": .string("input_monitoring"), "mode": .string("auto")]
        )
        XCTAssertEqual(hidUnknown["status"], .string("not_determined"))
        XCTAssertEqual(hidUnknown["action_taken"], .string("prompted"))
        XCTAssertEqual(hidUnknown["watching"], .bool(true))
        XCTAssertEqual(hid.counts().prompts, 1)

        // 3. Input Monitoring denied + auto -> opens Privacy_ListenEvent Settings instead of futile re-prompt.
        hid.setStatus(.denied)
        let hidDenied = try dispatcher.handleServiceCall(
            action: "request_permission",
            arguments: ["permission": .string("input_monitoring"), "mode": .string("auto")]
        )
        XCTAssertEqual(hidDenied["status"], .string("denied"))
        XCTAssertEqual(hidDenied["action_taken"], .string("opened_settings"))
        XCTAssertEqual(hid.counts().prompts, 1, "denied Input Monitoring must deep-link instead of re-prompting")
        XCTAssertEqual(spy.read().0, [MacroPermissionId.inputMonitoring.settingsURL])

        // 4. Grant Accessibility + recheck -> already_granted and watching clears.
        hotkey.setAccessibilityTrusted(true)
        let axGranted = try dispatcher.handleServiceCall(
            action: "request_permission",
            arguments: ["permission": .string("accessibility"), "mode": .string("recheck")]
        )
        XCTAssertEqual(axGranted["status"], .string("granted"))
        XCTAssertEqual(axGranted["action_taken"], .string("already_granted"))
        XCTAssertEqual(axGranted["watching"], .bool(false))

        // 5. mode: "open_settings" MUST open System Settings even when status == .granted (incl. requires_restart).
        let axOpenGranted = try dispatcher.handleServiceCall(
            action: "request_permission",
            arguments: ["permission": .string("accessibility"), "mode": .string("open_settings")]
        )
        XCTAssertEqual(axOpenGranted["status"], .string("granted"))
        XCTAssertEqual(axOpenGranted["action_taken"], .string("opened_settings"))
        XCTAssertEqual(axOpenGranted["watching"], .bool(false))
        XCTAssertEqual(spy.read().0.last, MacroPermissionId.accessibility.settingsURL)

        hid.setStatus(.granted)
        coordinator.updateHidRequiresRestart(true)
        let hidOpenRestart = try dispatcher.handleServiceCall(
            action: "request_permission",
            arguments: ["permission": .string("input_monitoring"), "mode": .string("open_settings")]
        )
        XCTAssertEqual(hidOpenRestart["status"], .string("granted"))
        XCTAssertEqual(hidOpenRestart["action_taken"], .string("opened_settings"))
        XCTAssertEqual(hidOpenRestart["requires_restart"], .bool(true))
        XCTAssertEqual(hidOpenRestart["watching"], .bool(true))

        // 6. Headless guiCapable == false MUST NEVER invoke OS TCC prompt APIs or openSettingsURL.
        let headlessAx = MutableMockHotkeySource(axTrusted: false)
        let headlessHid = MutableMockHidSource(status: .notDetermined)
        let headlessCoord = MacroPermissionCoordinator(
            hotkeySource: headlessAx,
            hidSource: headlessHid,
            clock: clock,
            guiCapable: false
        )
        let headlessAxRes = headlessCoord.requestPermission(permission: .accessibility, mode: .auto)
        let headlessHidRes = headlessCoord.requestPermission(permission: .inputMonitoring, mode: .auto)
        XCTAssertEqual(headlessAxRes.actionTaken, "settings_url_returned")
        XCTAssertEqual(headlessHidRes.actionTaken, "settings_url_returned")
        XCTAssertEqual(headlessAx.counts().prompts, 0, "headless mode must never pop Accessibility prompt")
        XCTAssertEqual(headlessHid.counts().prompts, 0, "headless mode must never pop Input Monitoring prompt")
        XCTAssertEqual(headlessCoord.currentSnapshot().item(for: .accessibility)?.canPrompt, false)
        XCTAssertEqual(headlessCoord.currentSnapshot().item(for: .inputMonitoring)?.canPrompt, false)

        // 7. Invalid permission/mode fail closed with invalidParams.
        XCTAssertThrowsError(try dispatcher.handleServiceCall(
            action: "request_permission",
            arguments: ["permission": .string("camera")]
        ))
        XCTAssertThrowsError(try dispatcher.handleServiceCall(
            action: "request_permission",
            arguments: ["permission": .string("accessibility"), "mode": .string("bogus")]
        ))

        // 8. Snapshot conforms to schema_version: 1 and missingItems respects item.required.
        hid.setStatus(.denied)
        coordinator.updateHidRequiresRestart(false)
        let snap = coordinator.currentSnapshot()
        XCTAssertEqual(snap.schemaVersion, 1)
        XCTAssertEqual(snap.serviceId, "macros")
        XCTAssertEqual(snap.guiCapable, true)
        XCTAssertEqual(snap.items.map(\.id), ["accessibility", "input_monitoring", "automation"])
        XCTAssertEqual(snap.summaryState, .alert)

        let optionalHidSnap = MacroPermissionsSnapshot.make(
            accessibilityTrusted: true,
            inputMonitoringStatus: .denied,
            guiCapable: true,
            inputMonitoringRequired: false
        )
        XCTAssertEqual(optionalHidSnap.summaryState, .idle)
        XCTAssertTrue(optionalHidSnap.missingItems.isEmpty)
    }

    // MARK: - 3. Action-Time Guards: 15s Pending Retry TTL & capture_start

    func testActionTimeSendKeystrokeAndAutoPasteRetryWithin15sTTLAndExpireAfter15s() throws {
        let clock = ManualClock(initialMs: 1_000)
        let executor = ToggleableKeystrokeExecutor(trusted: false)
        final class TestState: @unchecked Sendable {
            private let lock = NSLock()
            var trusted = false
            var requiredCalls: [MacroPermissionId] = []
            func setTrusted(_ val: Bool) { lock.lock(); trusted = val; lock.unlock() }
            func isTrusted() -> Bool { lock.lock(); defer { lock.unlock() }; return trusted }
            func appendRequired(_ p: MacroPermissionId) { lock.lock(); requiredCalls.append(p); lock.unlock() }
            func snapshotRequired() -> [MacroPermissionId] { lock.lock(); defer { lock.unlock() }; return requiredCalls }
        }
        let state = TestState()

        let keystrokeBinding = MacroBinding(
            id: "send-enter",
            name: "Enter",
            key: "c",
            gesture: .singleTap,
            action: .sendKeystroke(key: "return", modifiers: [])
        )
        let pasteBinding = MacroBinding(
            id: "paste-sig",
            name: "Paste",
            key: "v",
            gesture: .singleTap,
            action: .clipboardText(text: "hello", autoPaste: true)
        )
        let host = ClosureMacroDispatcherHostPort()
        host.trustStatusHandler = { (accessibility: state.isTrusted(), inputMonitoring: true) }
        host.permissionRequiredHandler = { perm in state.appendRequired(perm) }
        let dispatcher = MacroDispatcher(
            clock: clock,
            baseBindings: [keystrokeBinding, pasteBinding],
            sink: StandaloneControlPlaneSink(),
            actionExecutor: executor,
            host: host
        )

        // Fire both actions while Accessibility is denied -> queued + permission prompt triggered.
        _ = try dispatcher.triggerBinding(id: "send-enter")
        _ = try dispatcher.triggerBinding(id: "paste-sig")
        XCTAssertEqual(dispatcher.pendingPermissionRetryCount, 2)
        XCTAssertEqual(state.snapshotRequired(), [.accessibility, .accessibility])
        XCTAssertEqual(executor.snapshot().keystrokes, [])
        XCTAssertEqual(executor.snapshot().autoPastes, [])

        // Grant Accessibility 5 seconds later (within 15s TTL): paused dispatcher MUST NOT replay yet.
        clock.advance(ms: 5_000)
        state.setTrusted(true)
        executor.setTrusted(true)
        dispatcher.setPaused(true)
        _ = try dispatcher.tick()
        XCTAssertEqual(dispatcher.pendingPermissionRetryCount, 2, "paused dispatcher must not replay pending retries")
        XCTAssertEqual(executor.snapshot().keystrokes, [])

        // Unpause -> tick replays both once.
        dispatcher.setPaused(false)
        _ = try dispatcher.tick()
        XCTAssertEqual(dispatcher.pendingPermissionRetryCount, 0)
        XCTAssertEqual(executor.snapshot().keystrokes, ["return"])
        XCTAssertEqual(executor.snapshot().autoPastes, ["hello"])

        // If a replayed retry still fails with accessibilityPermissionDenied, it MUST NOT re-enqueue infinitely.
        state.setTrusted(false)
        executor.setTrusted(false)
        _ = try dispatcher.triggerBinding(id: "send-enter")
        XCTAssertEqual(dispatcher.pendingPermissionRetryCount, 1)
        state.setTrusted(true) // provider says trusted, executor still denies
        _ = try dispatcher.tick()
        XCTAssertEqual(dispatcher.pendingPermissionRetryCount, 0, "failed replay must not re-enqueue")

        // Deny again, trigger, advance past 15s TTL -> expired action MUST NOT replay when granted later.
        state.setTrusted(false)
        executor.setTrusted(false)
        _ = try dispatcher.triggerBinding(id: "send-enter")
        XCTAssertEqual(dispatcher.pendingPermissionRetryCount, 1)
        clock.advance(ms: MacroDispatcher.pendingPermissionActionTTLMs + 1)
        state.setTrusted(true)
        executor.setTrusted(true)
        _ = try dispatcher.tick()
        XCTAssertEqual(dispatcher.pendingPermissionRetryCount, 0)
        XCTAssertEqual(executor.snapshot().keystrokes, ["return"], "expired pending action must not replay")
    }

    func testCaptureStartTriggersPermissionGuardWhenAccessibilityMissing() throws {
        let clock = ManualClock(initialMs: 1_000)
        final class ReqBox: @unchecked Sendable {
            private let lock = NSLock()
            var items: [MacroPermissionId] = []
            func append(_ p: MacroPermissionId) { lock.lock(); items.append(p); lock.unlock() }
            func snapshot() -> [MacroPermissionId] { lock.lock(); defer { lock.unlock() }; return items }
        }
        let requested = ReqBox()
        let host = ClosureMacroDispatcherHostPort()
        host.trustStatusHandler = { (accessibility: false, inputMonitoring: true) }
        host.permissionRequiredHandler = { requested.append($0) }
        let dispatcher = MacroDispatcher(clock: clock, sink: StandaloneControlPlaneSink(), host: host)

        let res = try dispatcher.handleServiceCall(action: "capture_start", arguments: ["timeout_ms": .int(3_000)])
        XCTAssertEqual(res["active"], .bool(true))
        XCTAssertEqual(requested.snapshot(), [.accessibility])
    }

    // MARK: - 4. Studio UI Missing-Permission Banner & Tier 5 Parity Wiring

    @MainActor
    func testStudioBannerVisibilityAndRequestPermissionRoutingThroughControlPlane() async throws {
        var capturedCalls: [ServiceCallParams] = []
        let backend = MacrosStudioControlBackend(
            initialSnapshot: MacrosStudioDaemonSnapshot(isSyncedToOwod: true),
            controlCall: { call in
                capturedCalls.append(call)
                return [
                    "permission": call.arguments["permission"] ?? .string("accessibility"),
                    "status": .string("denied"),
                    "action_taken": .string("prompted"),
                    "watching": .bool(true),
                    "requires_restart": .bool(false),
                    "settings_url": .string(MacroPermissionId.accessibility.settingsURL),
                ]
            },
            openSystemSettings: { _ in },
            revealVault: {}
        )
        let store = MacrosStudioStore(backend: backend)

        let initialBanner = try XCTUnwrap(store.renderState.macrosTab.permissionBanner)
        XCTAssertTrue(initialBanner.summaryText.contains("Accessibility"))
        XCTAssertEqual(initialBanner.primaryPermissionId, .accessibility)

        // Connected Studio routes Allow / Settings strictly through service.call("macros", "request_permission").
        XCTAssertTrue(store.requestPermission(.accessibility, mode: .auto))
        await store.waitForPendingCommand()
        XCTAssertTrue(store.requestPermission(.inputMonitoring, mode: .openSettings))
        await store.waitForPendingCommand()
        XCTAssertEqual(capturedCalls.map(\.action), ["request_permission", "request_permission"])
        XCTAssertEqual(capturedCalls[0].arguments["permission"], .string("accessibility"))
        XCTAssertEqual(capturedCalls[0].arguments["mode"], .string("auto"))
        XCTAssertEqual(capturedCalls[1].arguments["permission"], .string("input_monitoring"))
        XCTAssertEqual(capturedCalls[1].arguments["mode"], .string("open_settings"))

        // When Accessibility is denied AND Input Monitoring requires restart, banner text must match primary (Accessibility).
        backend.pushPermissions(MacroPermissionsSnapshot.make(
            accessibilityTrusted: false,
            inputMonitoringStatus: .granted,
            guiCapable: true,
            inputMonitoringRequiresRestart: true
        ))
        let axBanner = try XCTUnwrap(store.renderState.macrosTab.permissionBanner)
        XCTAssertTrue(axBanner.summaryText.contains("Accessibility"))

        // When only Input Monitoring requires restart, banner surfaces the restart notice.
        backend.pushPermissions(MacroPermissionsSnapshot.make(
            accessibilityTrusted: true,
            inputMonitoringStatus: .granted,
            guiCapable: true,
            inputMonitoringRequiresRestart: true
        ))
        let restartBanner = try XCTUnwrap(store.renderState.macrosTab.permissionBanner)
        XCTAssertTrue(restartBanner.summaryText.contains("restart"))
        XCTAssertTrue(restartBanner.showRelaunchButton)

        // All granted without restart clears the banner automatically.
        backend.pushPermissions(MacroPermissionsSnapshot.make(
            accessibilityTrusted: true,
            inputMonitoringStatus: .granted,
            guiCapable: true,
            inputMonitoringRequiresRestart: false
        ))
        XCTAssertNil(store.renderState.macrosTab.permissionBanner)
    }

    // MARK: - 5. Reconnect Fixes: Half-Open Cleanup, service_call_reply_error Recovery & Dir/Wake Hooks

    func testPartialConnectDiscoverErrorDoesNotLeakActiveClientAndRecoversOnReconnect() throws {
        let baseDir = "/tmp/owo-rec-partial-\(UUID().uuidString.prefix(8))"
        let sockPath = "\(baseDir)/owod.sock"
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        final class Control: @unchecked Sendable {
            private let lock = NSLock()
            var keepRunning = true
            var connStates: [Bool] = []
            var errors: [String] = []
            func stop() { lock.lock(); keepRunning = false; lock.unlock() }
            func shouldRun() -> Bool { lock.lock(); defer { lock.unlock() }; return keepRunning }
            func recordConn(_ c: Bool) { lock.lock(); connStates.append(c); lock.unlock() }
            func recordErr(_ e: String) { lock.lock(); errors.append(e); lock.unlock() }
            func snapshot() -> ([Bool], [String]) { lock.lock(); defer { lock.unlock() }; return (connStates, errors) }
        }
        let control = Control()
        let hostAdapter = RecordingMacroSessionHostAdapter()
        let sessionBox = MacroDaemonSessionBox()
        let secondConnected = expectation(description: "recovered cleanly after partial connect error")
        hostAdapter.onConnectionChanged = { connected in
            control.recordConn(connected)
            if connected { secondConnected.fulfill() }
        }

        final class ServerErrBox: @unchecked Sendable {
            private let lock = NSLock()
            var err: Error?
            func set(_ e: Error) { lock.lock(); err = e; lock.unlock() }
            func get() -> Error? { lock.lock(); defer { lock.unlock() }; return err }
        }
        let serverErr = ServerErrBox()
        let serverDone = expectation(description: "server served broken attempt 1 and healthy attempt 2")

        DispatchQueue.global(qos: .userInitiated).async {
            do {
                let conn1 = try listener.acceptVerified(timeoutMs: 3_000)
                try Self.performMockOwodHandshake(conn1, clientId: "cli_p", failOnDiscover: true)
                conn1.close()

                let conn2 = try listener.acceptVerified(timeoutMs: 4_000)
                defer { conn2.close() }
                try Self.performMockOwodHandshake(conn2, clientId: "cli_p", failOnDiscover: false)
                try Self.sendEnvelope(conn2, .req(id: 99, method: "service.call", params: [
                    "service_id": .string("macros"),
                    "action": .string("status"),
                    "arguments": .object([:]),
                ]))
                guard case .resOk(let replyId, _) = try Self.recvEnvelope(conn2), replyId == 99 else {
                    throw OwoCtlError.invalidFrame("expected status reply on recovered session")
                }
            } catch {
                serverErr.set(error)
            }
            serverDone.fulfill()
        }

        let runnerDone = expectation(description: "runner exited cleanly")
        DispatchQueue.global(qos: .userInitiated).async {
            let code = MacroDaemonRunner.run(
                socketPath: sockPath,
                once: false,
                hotkeySource: MutableMockHotkeySource(axTrusted: true),
                standaloneFallback: true,
                reconnectOnDisconnect: true,
                distributedNotificationCenter: NotificationCenter(),
                appNotificationCenter: NotificationCenter(),
                wakeNotificationCenter: NotificationCenter(),
                hostAdapter: hostAdapter,
                shouldContinue: { control.shouldRun() },
                onSessionReady: { sessionBox.attach($0) },
                onError: { ev, _, _ in control.recordErr(ev) }
            )
            XCTAssertEqual(code, 0)
            runnerDone.fulfill()
        }

        wait(for: [secondConnected, serverDone], timeout: 6.0)
        control.stop()
        wait(for: [runnerDone], timeout: 3.0)

        XCTAssertNil(serverErr.get())
        let (conns, errs) = control.snapshot()
        XCTAssertTrue(errs.contains("standalone_fallback"))
        XCTAssertEqual(
            Array(conns.prefix(2)),
            [false, true],
            "initial partial failure must demote to false before clean true on attempt 2"
        )
    }

    func testServiceCallReplyErrorDemotesAndReconnectsInsteadOfExiting() throws {
        let baseDir = "/tmp/owo-rec-reply-\(UUID().uuidString.prefix(8))"
        let sockPath = "\(baseDir)/owod.sock"
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        final class Control: @unchecked Sendable {
            private let lock = NSLock()
            var keepRunning = true
            var errors: [String] = []
            func stop() { lock.lock(); keepRunning = false; lock.unlock() }
            func shouldRun() -> Bool { lock.lock(); defer { lock.unlock() }; return keepRunning }
            func recordErr(_ e: String) { lock.lock(); errors.append(e); lock.unlock() }
            func allErrors() -> [String] { lock.lock(); defer { lock.unlock() }; return errors }
        }
        let control = Control()
        let reconnectedAfterReplyErr = expectation(description: "reconnected after service_call_reply_error")
        let serverDone = expectation(description: "mock server completed both sessions")
        final class ErrBox: @unchecked Sendable {
            private let lock = NSLock()
            var err: Error?
            func set(_ e: Error) { lock.lock(); err = e; lock.unlock() }
            func get() -> Error? { lock.lock(); defer { lock.unlock() }; return err }
        }
        let errBox = ErrBox()

        DispatchQueue.global(qos: .userInitiated).async {
            do {
                // Session 1: send service.call("set_paused") and close immediately so reply/publish write hits EPIPE/EOF.
                let conn1 = try listener.acceptVerified(timeoutMs: 3_000)
                try Self.performMockOwodHandshake(conn1, clientId: "cli_r", expectConfigGet: false)
                try Self.sendEnvelope(conn1, .req(id: 7, method: "service.call", params: [
                    "service_id": .string("macros"),
                    "action": .string("set_paused"),
                    "arguments": .object(["paused": .bool(true)]),
                ]))
                conn1.close()

                // Session 2: daemon MUST still be alive and reconnect cleanly!
                let conn2 = try listener.acceptVerified(timeoutMs: 4_000)
                defer { conn2.close() }
                try Self.performMockOwodHandshake(conn2, clientId: "cli_r", expectConfigGet: true)
                reconnectedAfterReplyErr.fulfill()
            } catch {
                errBox.set(error)
            }
            serverDone.fulfill()
        }

        let runnerDone = expectation(description: "runner exited after stop")
        DispatchQueue.global(qos: .userInitiated).async {
            let code = MacroDaemonRunner.run(
                socketPath: sockPath,
                once: false,
                hotkeySource: MutableMockHotkeySource(axTrusted: true),
                standaloneFallback: true,
                reconnectOnDisconnect: true,
                distributedNotificationCenter: NotificationCenter(),
                appNotificationCenter: NotificationCenter(),
                wakeNotificationCenter: NotificationCenter(),
                shouldContinue: { control.shouldRun() },
                onError: { ev, _, _ in control.recordErr(ev) }
            )
            XCTAssertEqual(code, 0)
            runnerDone.fulfill()
        }

        wait(for: [reconnectedAfterReplyErr, serverDone], timeout: 6.0)
        control.stop()
        wait(for: [runnerDone], timeout: 3.0)

        XCTAssertNil(errBox.get())
        XCTAssertTrue(control.allErrors().contains("service_call_reply_error"))
    }

    func testSocketDirectoryWatcherAndWakeNotificationAccelerateReconnect() throws {
        let baseDir = "/tmp/owo-rec-wake-\(UUID().uuidString.prefix(8))"
        let sockPath = "\(baseDir)/owod.sock"
        try FileManager.default.createDirectory(atPath: baseDir, withIntermediateDirectories: true)
        XCTAssertEqual(Darwin.chmod(baseDir, 0o700), 0)
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let dirFired = expectation(description: "SocketDirectoryWatcher observed initial directory change")
        let recreatedDirFired = expectation(description: "SocketDirectoryWatcher survived directory delete + recreate at same path")
        final class EventCounter: @unchecked Sendable {
            private let lock = NSLock()
            private var stage = 0
            func record(onFirst: () -> Void, onAfterRecreate: () -> Void) {
                lock.lock()
                let current = stage
                if current == 0 { stage = 1 }
                else if current == 2 { stage = 3 }
                lock.unlock()
                if current == 0 { onFirst() }
                else if current == 2 { onAfterRecreate() }
            }
            func armRecreateStage() {
                lock.lock(); stage = 2; lock.unlock()
            }
        }
        let counter = EventCounter()
        let watcher = SocketDirectoryWatcher(socketPath: sockPath) {
            counter.record(
                onFirst: { dirFired.fulfill() },
                onAfterRecreate: { recreatedDirFired.fulfill() }
            )
        }
        watcher.start()
        defer { watcher.stop() }

        let probeFile = "\(baseDir)/probe"
        try Data("ok".utf8).write(to: URL(fileURLWithPath: probeFile))
        wait(for: [dirFired], timeout: 2.0)

        // Delete and recreate the exact directory path (new inode) -> watcher must reopen and observe new writes!
        try FileManager.default.removeItem(atPath: baseDir)
        try FileManager.default.createDirectory(atPath: baseDir, withIntermediateDirectories: true)
        XCTAssertEqual(Darwin.chmod(baseDir, 0o700), 0)
        usleep(100_000)
        counter.armRecreateStage()
        try Data("ok2".utf8).write(to: URL(fileURLWithPath: "\(baseDir)/probe2"))
        wait(for: [recreatedDirFired], timeout: 2.0)

        // End-to-end wake notification triggers prompt reconnect in MacroDaemonRunner.
        let wakeCenter = NotificationCenter()
        final class Control: @unchecked Sendable {
            private let lock = NSLock()
            var keepRunning = true
            func stop() { lock.lock(); keepRunning = false; lock.unlock() }
            func shouldRun() -> Bool { lock.lock(); defer { lock.unlock() }; return keepRunning }
        }
        let control = Control()
        let hostAdapter = RecordingMacroSessionHostAdapter()
        let sessionBox = MacroDaemonSessionBox()
        let bootedOffline = expectation(description: "booted in standalone")
        bootedOffline.assertForOverFulfill = false
        let wokeConnected = expectation(description: "reconnected quickly after wake + socket appearance")
        wokeConnected.assertForOverFulfill = false
        hostAdapter.onConnectionChanged = { connected in
            if !connected { bootedOffline.fulfill() }
            else { wokeConnected.fulfill() }
        }

        let runnerDone = expectation(description: "runner stopped")
        DispatchQueue.global(qos: .userInitiated).async {
            let code = MacroDaemonRunner.run(
                socketPath: sockPath,
                once: false,
                hotkeySource: MutableMockHotkeySource(axTrusted: true),
                standaloneFallback: true,
                reconnectOnDisconnect: true,
                distributedNotificationCenter: NotificationCenter(),
                appNotificationCenter: NotificationCenter(),
                wakeNotificationCenter: wakeCenter,
                hostAdapter: hostAdapter,
                shouldContinue: { control.shouldRun() },
                onSessionReady: { sessionBox.attach($0) },
                onError: { _, _, _ in }
            )
            XCTAssertEqual(code, 0)
            runnerDone.fulfill()
        }

        wait(for: [bootedOffline], timeout: 3.0)
        usleep(400_000)
        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        final class ErrBox: @unchecked Sendable {
            private let lock = NSLock()
            var err: Error?
            func set(_ e: Error) { lock.lock(); err = e; lock.unlock() }
            func get() -> Error? { lock.lock(); defer { lock.unlock() }; return err }
        }
        let serverErr = ErrBox()
        let serverDone = expectation(description: "server accepted wake-accelerated reconnect")
        DispatchQueue.global(qos: .userInitiated).async {
            do {
                let conn = try listener.acceptVerified(timeoutMs: 3_000)
                defer { conn.close() }
                try Self.performMockOwodHandshake(conn, clientId: "cli_w", expectConfigGet: true)
            } catch {
                serverErr.set(error)
            }
            serverDone.fulfill()
        }

        wakeCenter.post(name: NSWorkspace.didWakeNotification, object: nil)
        wait(for: [wokeConnected, serverDone], timeout: 3.0)
        control.stop()
        wait(for: [runnerDone], timeout: 3.0)
        XCTAssertNil(serverErr.get())
    }

    func testDoctorReportExplicitlyReportsInputMonitoringTrustedAndStatus() {
        let axYes = MutableMockHotkeySource(axTrusted: true)
        let hidUnknown = MutableMockHidSource(status: .notDetermined)
        let reportUnknown = MacroDaemonRunner.doctorReport(
            hotkeySource: axYes,
            hidSource: hidUnknown,
            socketPath: "/tmp/owod.sock",
            verifySocket: { _ in true }
        )
        XCTAssertEqual(reportUnknown["ok"], .bool(false))
        XCTAssertEqual(reportUnknown["status"], .string("input_monitoring_denied"))
        XCTAssertEqual(reportUnknown["accessibility_trusted"], .bool(true))
        XCTAssertEqual(reportUnknown["input_monitoring_trusted"], .bool(false))
        XCTAssertEqual(reportUnknown["input_monitoring_status"], .string("not_determined"))
        XCTAssertEqual(reportUnknown["permissions"]?.objectValue?["schema_version"], .int(1))

        let hidGranted = MutableMockHidSource(status: .granted)
        let reportOk = MacroDaemonRunner.doctorReport(
            hotkeySource: axYes,
            hidSource: hidGranted,
            socketPath: "/tmp/owod.sock",
            verifySocket: { _ in true }
        )
        XCTAssertEqual(reportOk["ok"], .bool(true))
        XCTAssertEqual(reportOk["status"], .string("ok"))
        XCTAssertEqual(reportOk["input_monitoring_trusted"], .bool(true))
        XCTAssertEqual(reportOk["input_monitoring_status"], .string("granted"))
    }

    // MARK: - 6. bundle-app.sh Unified Signing Contract & Info.plist Metadata

    private static var packageRepoRoot: URL {
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
    }

    private static func runSubprocess(
        executable: String,
        args: [String],
        env: [String: String] = ["PATH": "/usr/bin:/bin"]
    ) throws -> (Int32, String) {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: executable)
        p.arguments = args
        p.environment = env
        let pipe = Pipe()
        p.standardOutput = pipe
        p.standardError = pipe
        try p.run()
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        p.waitUntilExit()
        return (p.terminationStatus, String(decoding: data, as: UTF8.self))
    }

    func testPackagingInfoPlistHasNonEmptyMicrophoneUsageDescription() throws {
        let repoRoot = Self.packageRepoRoot
        let plistURL = repoRoot.appendingPathComponent("Packaging/Info.plist")
        let plistData = try Data(contentsOf: plistURL)
        let plist = try XCTUnwrap(
            try PropertyListSerialization.propertyList(from: plistData, format: nil) as? [String: Any]
        )
        let usageDescription = try XCTUnwrap(
            plist["NSMicrophoneUsageDescription"] as? String,
            "Packaging/Info.plist must declare NSMicrophoneUsageDescription so macOS TCC prompts instead of aborting mic-recording shell macros"
        )
        XCTAssertFalse(
            usageDescription.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
            "NSMicrophoneUsageDescription must not be empty"
        )

        let entitlementsURL = repoRoot.appendingPathComponent("Packaging/OwOMacros.entitlements")
        let entitlementsData = try Data(contentsOf: entitlementsURL)
        let entitlements = try XCTUnwrap(
            try PropertyListSerialization.propertyList(from: entitlementsData, format: nil) as? [String: Any]
        )
        XCTAssertEqual(
            entitlements["com.apple.security.device.audio-input"] as? Bool,
            true,
            "Packaging/OwOMacros.entitlements must enable com.apple.security.device.audio-input for Hardened Runtime TCC microphone prompts"
        )
        let appleEventsUsage = try XCTUnwrap(
            plist["NSAppleEventsUsageDescription"] as? String,
            "Packaging/Info.plist must declare NSAppleEventsUsageDescription so Automation / osascript macros do not fail with -1743"
        )
        XCTAssertFalse(
            appleEventsUsage.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
            "NSAppleEventsUsageDescription must not be empty"
        )
        XCTAssertEqual(
            entitlements["com.apple.security.automation.apple-events"] as? Bool,
            true,
            "Packaging/OwOMacros.entitlements must enable com.apple.security.automation.apple-events for Hardened Runtime AppleEvents"
        )
    }

    func testBundleAppScriptEnforcesSignOrderCanonicalIdUnifiedDRAndNoSignMode() throws {
        let repoRoot = Self.packageRepoRoot
        let scriptPath = repoRoot.appendingPathComponent("scripts/bundle-app.sh").path
        let tmpRoot = URL(fileURLWithPath: "/private/tmp/owo-bundle-test-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: tmpRoot, withIntermediateDirectories: true)
        addTeardownBlock { try? FileManager.default.removeItem(at: tmpRoot) }

        let fakeBin = tmpRoot.appendingPathComponent("owo-macrosd")
        try "#!/bin/sh\nexit 0\n".write(to: fakeBin, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o777], ofItemAtPath: fakeBin.path)

        // Attach detritus xattrs on the source binary to ensure bundle-app.sh strips xattrs and go+w bits.
        for (attr, val) in [("com.apple.quarantine", "0081;00000000;Safari;"), ("user.owo.detritus", "stale")] {
            let (xattrWriteRc, xattrWriteOut) = try Self.runSubprocess(
                executable: "/usr/bin/xattr",
                args: ["-w", attr, val, fakeBin.path]
            )
            XCTAssertEqual(xattrWriteRc, 0, xattrWriteOut)
        }

        func runBundle(args: [String], env: [String: String]) throws -> (Int32, String) {
            try Self.runSubprocess(executable: "/bin/bash", args: [scriptPath] + args, env: env)
        }

        // 1. --no-sign builds valid bundle with NSHighResolutionCapable = true, NSMicrophoneUsageDescription,
        //    canonical CFBundleIdentifier, zero removable xattrs, and zero group/world-writable bits.
        let (noSignRc, noSignOut) = try runBundle(
            args: ["--no-sign", fakeBin.path, tmpRoot.path],
            env: ["PATH": "/usr/bin:/bin"]
        )
        XCTAssertEqual(noSignRc, 0, noSignOut)
        XCTAssertTrue(noSignOut.contains("Skipped codesigning (--no-sign)"), noSignOut)
        let bundleURL = tmpRoot.appendingPathComponent("OwO Macros.app")
        let (xattrListRc, xattrListOut) = try Self.runSubprocess(executable: "/usr/bin/xattr", args: ["-r", bundleURL.path])
        XCTAssertEqual(xattrListRc, 0, xattrListOut)
        let remainingXattrs = xattrListOut
            .split(separator: "\n")
            .filter { !$0.hasSuffix(": com.apple.provenance") && $0 != "com.apple.provenance" }
        XCTAssertTrue(remainingXattrs.isEmpty, "bundle must have zero removable xattrs: \(remainingXattrs.joined(separator: "\n"))")
        let (permRc, permOut) = try Self.runSubprocess(executable: "/usr/bin/find", args: [bundleURL.path, "-perm", "+022"])
        XCTAssertEqual(permRc, 0, permOut)
        XCTAssertTrue(permOut.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, "bundle must have zero go+w entries: \(permOut)")
        let plistURL = bundleURL.appendingPathComponent("Contents/Info.plist")
        let plistData = try Data(contentsOf: plistURL)
        let plist = try XCTUnwrap(
            try PropertyListSerialization.propertyList(from: plistData, format: nil) as? [String: Any]
        )
        XCTAssertEqual(plist["CFBundleIdentifier"] as? String, "dev.owo.macrosd")
        XCTAssertEqual(plist["NSHighResolutionCapable"] as? Bool, true)
        XCTAssertFalse(
            ((plist["NSMicrophoneUsageDescription"] as? String) ?? "")
                .trimmingCharacters(in: .whitespacesAndNewlines)
                .isEmpty
        )

        // Build hermetic fake security shim so root scripts/codesign-owo.sh resolves test identities without Keychain certs.
        let fakeBinDir = tmpRoot.appendingPathComponent("fake-bin", isDirectory: true)
        try FileManager.default.createDirectory(at: fakeBinDir, withIntermediateDirectories: true)
        let devIdSha = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
        let appleDevSha = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"
        let fakeSecurity = fakeBinDir.appendingPathComponent("security")
        try """
        #!/usr/bin/env bash
        set -euo pipefail
        if [ "${1:-}" = "find-identity" ]; then
          printf '  1) %s "Developer ID Application: Example Corp (TEAM123456)"\\n' "\(devIdSha)"
          printf '  2) %s "Apple Development: Example Dev (TEAM123456)"\\n' "\(appleDevSha)"
          exit 0
        fi
        exit 1
        """.write(to: fakeSecurity, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeSecurity.path)
        let testPath = "\(fakeBinDir.path):/usr/bin:/bin"

        // 2. Developer ID dry-run: works without a built binary, does NOT wipe an existing bundle, puts --sign before
        //    --options runtime, includes --timestamp, --identifier dev.owo.macrosd, and passes normalized leading '=' DR.
        let keepSentinel = bundleURL.appendingPathComponent("keep-sentinel.txt")
        try "preserved".write(to: keepSentinel, atomically: true, encoding: .utf8)
        let missingBin = tmpRoot.appendingPathComponent("does-not-exist-yet")
        let (devIdRc, devIdOut) = try runBundle(
            args: ["--dry-run-sign", missingBin.path, tmpRoot.path],
            env: [
                "PATH": testPath,
                "OWO_CODESIGN_IDENTITY": "Developer ID Application: Example Corp (TEAM123456)",
                "OWO_TEAM_ID": "TEAM123456",
            ]
        )
        XCTAssertEqual(devIdRc, 0, devIdOut)
        XCTAssertTrue(FileManager.default.fileExists(atPath: keepSentinel.path), "--dry-run-sign must not wipe existing bundle")
        let signRange = try XCTUnwrap(devIdOut.range(of: "--sign "))
        let runtimeRange = try XCTUnwrap(devIdOut.range(of: "--options runtime"))
        XCTAssertLessThan(signRange.lowerBound, runtimeRange.lowerBound, "--sign MUST come before --options runtime")
        XCTAssertTrue(devIdOut.contains("--timestamp "), devIdOut)
        XCTAssertTrue(devIdOut.contains("--entitlements \(repoRoot.appendingPathComponent("Packaging/OwOMacros.entitlements").path)"), devIdOut)
        XCTAssertTrue(devIdOut.contains("--identifier dev.owo.macrosd"), devIdOut)
        XCTAssertTrue(devIdOut.contains("dry-run: dr==designated => identifier \"dev.owo.macrosd\""), devIdOut)
        XCTAssertFalse(devIdOut.contains("-r=="), devIdOut)
        XCTAssertTrue(devIdOut.contains("certificate leaf[subject.OU] = \"TEAM123456\""), devIdOut)
        XCTAssertTrue(devIdOut.contains("1.2.840.113635.100.6.2.6") && devIdOut.contains("1.2.840.113635.100.6.1.13"), devIdOut)
        XCTAssertTrue(devIdOut.contains("1.2.840.113635.100.6.2.1") && devIdOut.contains("1.2.840.113635.100.6.1.2"), devIdOut)

        // 3. Apple Development dry-run: defaults to --timestamp=none, while explicit --timestamp opts in.
        let (appleDevRc, appleDevOut) = try runBundle(
            args: ["--dry-run-sign", fakeBin.path, tmpRoot.path],
            env: [
                "PATH": testPath,
                "OWO_CODESIGN_IDENTITY": "Apple Development: Example Dev (TEAM123456)",
                "OWO_TEAM_ID": "TEAM123456",
            ]
        )
        XCTAssertEqual(appleDevRc, 0, appleDevOut)
        XCTAssertTrue(appleDevOut.contains("--timestamp=none"), appleDevOut)
        XCTAssertTrue(appleDevOut.contains("--entitlements \(repoRoot.appendingPathComponent("Packaging/OwOMacros.entitlements").path)"), appleDevOut)
        XCTAssertTrue(appleDevOut.contains("--identifier dev.owo.macrosd"), appleDevOut)
        XCTAssertTrue(appleDevOut.contains("dry-run: dr==designated => identifier \"dev.owo.macrosd\""), appleDevOut)
        XCTAssertTrue(appleDevOut.contains("1.2.840.113635.100.6.2.6") && appleDevOut.contains("1.2.840.113635.100.6.2.1"), appleDevOut)

        let (appleDevTsRc, appleDevTsOut) = try runBundle(
            args: ["--dry-run-sign", "--timestamp", fakeBin.path, tmpRoot.path],
            env: [
                "PATH": testPath,
                "OWO_CODESIGN_IDENTITY": "Apple Development: Example Dev (TEAM123456)",
                "OWO_TEAM_ID": "TEAM123456",
            ]
        )
        XCTAssertEqual(appleDevTsRc, 0, appleDevTsOut)
        XCTAssertTrue(appleDevTsOut.contains("--timestamp "), appleDevTsOut)
        XCTAssertFalse(appleDevTsOut.contains("--timestamp=none"), appleDevTsOut)

        // 4. Fail-closed: refuses silent ad-hoc "-" signing when --no-sign / --allow-adhoc is omitted.
        let (adhocRc, adhocOut) = try runBundle(
            args: [fakeBin.path, tmpRoot.path],
            env: [
                "PATH": testPath,
                "OWO_CODESIGN_IDENTITY": "-",
                "OWO_TEAM_ID": "TEAM123456",
            ]
        )
        XCTAssertNotEqual(adhocRc, 0, "ad-hoc signing must fail closed without --no-sign / --allow-adhoc")
        XCTAssertTrue(adhocOut.contains("ad-hoc"), adhocOut)

        // 5. Fail-closed: rejects malformed and multi-line OWO_TEAM_ID (injection / invalid length).
        for badTeam in ["BAD\"INJECT", "TEAM123456\ninjected"] {
            let (badTeamRc, badTeamOut) = try runBundle(
                args: ["--dry-run-sign", fakeBin.path, tmpRoot.path],
                env: [
                    "PATH": testPath,
                    "OWO_CODESIGN_IDENTITY": "Developer ID Application: Example Corp (TEAM123456)",
                    "OWO_TEAM_ID": badTeam,
                ]
            )
            XCTAssertNotEqual(badTeamRc, 0, "malformed OWO_TEAM_ID must fail closed: \(badTeam)")
            XCTAssertTrue(badTeamOut.contains("10-character alphanumeric"), badTeamOut)
        }
    }

    func testBundleAppScriptPostSignVerificationHandlesLetterAndDigitTeamIDsAndFailsClosed() throws {
        let scriptPath = Self.packageRepoRoot.appendingPathComponent("scripts/bundle-app.sh").path
        let tmpRoot = URL(fileURLWithPath: "/private/tmp/owo-bundle-verify-\(UUID().uuidString.prefix(8))", isDirectory: true)
        let fakeBinDir = tmpRoot.appendingPathComponent("bin", isDirectory: true)
        try FileManager.default.createDirectory(at: fakeBinDir, withIntermediateDirectories: true)
        addTeardownBlock { try? FileManager.default.removeItem(at: tmpRoot) }

        let fakeTarget = tmpRoot.appendingPathComponent("owo-macrosd")
        try "#!/bin/sh\nexit 0\n".write(to: fakeTarget, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o777], ofItemAtPath: fakeTarget.path)
        let (seedRc, seedOut) = try Self.runSubprocess(
            executable: "/usr/bin/xattr",
            args: ["-w", "user.owo.detritus", "stale", fakeTarget.path]
        )
        XCTAssertEqual(seedRc, 0, seedOut)

        let fakeSecurity = fakeBinDir.appendingPathComponent("security")
        try """
        #!/usr/bin/env bash
        set -euo pipefail
        if [ "${1:-}" = "find-identity" ]; then
          printf '  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA "Apple Development: Example Dev (TEAM123456)"\\n'
          printf '  2) BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB "Apple Development: Example Dev (9TEAM12345)"\\n'
          exit 0
        fi
        exit 1
        """.write(to: fakeSecurity, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeSecurity.path)

        let fakeCodesign = fakeBinDir.appendingPathComponent("codesign")
        let fakeCodesignScript = """
        #!/usr/bin/env bash
        set -euo pipefail
        if [ "${1:-}" = "--force" ]; then
          # Verify pre-sign hygiene: bundle must have zero removable xattrs and zero go+w permissions.
          target="${!#}"
          if /usr/bin/xattr -r "$target" | grep -Ev '(^|: )com\\.apple\\.provenance$' | grep -q .; then
            echo "FAKE_CODESIGN_ERR: removable xattrs still present" >&2
            exit 91
          fi
          if [ -n "$(/usr/bin/find "$target" -perm +022)" ]; then
            echo "FAKE_CODESIGN_ERR: go+w permissions still present" >&2
            exit 92
          fi
          # Verify --requirements receives literal '=designated => ...' argument.
          saw_r=0
          prev=""
          for arg in "$@"; do
            if [ "$prev" = "--requirements" ] || [ "$prev" = "-r" ]; then
              case "$arg" in
                "=designated => "*) saw_r=1 ;;
                *) echo "FAKE_CODESIGN_ERR: bad --requirements value: $arg" >&2; exit 93 ;;
              esac
            fi
            prev="$arg"
          done
          if [ "$saw_r" -ne 1 ]; then
            echo "FAKE_CODESIGN_ERR: missing --requirements '=designated => ...' arg" >&2
            exit 94
          fi
          exit 0
        fi
        if [ "${1:-}" = "--verify" ]; then
          exit 0
        fi
        if [ "${1:-}" = "-d" ] && [ "${2:-}" = "-r-" ]; then
          target="${!#}"
          echo "Executable=${target}/Contents/MacOS/owo-macrosd" >&2
          if [ -n "${FAKE_DR_STDERR:-}" ]; then
            printf '%s\\n' "$FAKE_DR_STDERR" >&2
          fi
          if [ -n "${FAKE_DR_STDOUT:-}" ]; then
            printf '%s\\n' "$FAKE_DR_STDOUT"
          fi
          exit 0
        fi
        if [ "${1:-}" = "-dvv" ]; then
          printf '%s\\n' "${FAKE_DVV_OUT:-}" >&2
          exit 0
        fi
        echo "FAKE_CODESIGN_ERR: unexpected args: $*" >&2
        exit 99
        """
        try fakeCodesignScript.write(to: fakeCodesign, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeCodesign.path)

        func runWithFakeCodesign(teamId: String, drStdout: String, drStderr: String = "", dvvOut: String) throws -> (Int32, String) {
            try Self.runSubprocess(
                executable: "/bin/bash",
                args: [scriptPath, fakeTarget.path, tmpRoot.path],
                env: [
                    "PATH": "\(fakeBinDir.path):/usr/bin:/bin",
                    "OWO_CODESIGN_IDENTITY": "Apple Development: Example Dev (\(teamId))",
                    "OWO_TEAM_ID": teamId,
                    "FAKE_DR_STDOUT": drStdout,
                    "FAKE_DR_STDERR": drStderr,
                    "FAKE_DVV_OUT": dvvOut,
                ]
            )
        }

        let unifiedOids = "(certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ or certificate 1[field.1.2.840.113635.100.6.2.1] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.2] /* exists */)"
        let validDvv = { (team: String, flags: String, id: String) in
            """
            Executable=\(tmpRoot.path)/OwO Macros.app/Contents/MacOS/owo-macrosd
            Identifier=\(id)
            CodeDirectory v=20500 size=1000 flags=\(flags) hashes=10+5 location=embedded
            TeamIdentifier=\(team)
            """
        }

        // 1. Letter-leading Team ID (unquoted subject.OU from macOS csreq) passes cleanly.
        let letterDr = "designated => identifier \"dev.owo.macrosd\" and anchor apple generic and certificate leaf[subject.OU] = TEAM123456 and \(unifiedOids)"
        let (letterRc, letterOut) = try runWithFakeCodesign(
            teamId: "TEAM123456",
            drStdout: letterDr,
            dvvOut: validDvv("TEAM123456", "0x10000(runtime)", "dev.owo.macrosd")
        )
        XCTAssertEqual(letterRc, 0, letterOut)
        XCTAssertTrue(letterOut.contains("team=TEAM123456"), letterOut)

        // 2. Digit-leading Team ID (quoted subject.OU from macOS csreq) passes cleanly.
        let digitDr = "designated => identifier \"dev.owo.macrosd\" and anchor apple generic and certificate leaf[subject.OU] = \"9TEAM12345\" and \(unifiedOids)"
        let (digitRc, digitOut) = try runWithFakeCodesign(
            teamId: "9TEAM12345",
            drStdout: digitDr,
            dvvOut: validDvv("9TEAM12345", "0x10200(kill,runtime)", "dev.owo.macrosd")
        )
        XCTAssertEqual(digitRc, 0, digitOut)
        XCTAssertTrue(digitOut.contains("team=9TEAM12345"), digitOut)

        // 3. Fail-closed cases: assert both non-zero exit and exact verification diagnostic from root scripts/codesign-owo.sh.
        let negativeCases: [(label: String, drStdout: String, drStderr: String, dvvOut: String, expectedError: String)] = [
            (
                "stderr-only DR",
                "",
                letterDr,
                validDvv("TEAM123456", "0x10000(runtime)", "dev.owo.macrosd"),
                "Designated Requirement"
            ),
            (
                "prefix Team ID in DR",
                "designated => identifier \"dev.owo.macrosd\" and anchor apple generic and certificate leaf[subject.OU] = TEAM1234567 and \(unifiedOids)",
                "",
                validDvv("TEAM123456", "0x10000(runtime)", "dev.owo.macrosd"),
                "subject.OU mismatch"
            ),
            (
                "multi-OU smuggling in DR",
                "\(letterDr) or certificate leaf[subject.OU] = OTHER99999",
                "",
                validDvv("TEAM123456", "0x10000(runtime)", "dev.owo.macrosd"),
                "subject.OU mismatch"
            ),
            (
                "cdhash in DR",
                "\(letterDr) and cdhash H\"deadbeef\"",
                "",
                validDvv("TEAM123456", "0x10000(runtime)", "dev.owo.macrosd"),
                "cdhash"
            ),
            (
                "wrong Identifier in -dvv",
                letterDr,
                "",
                validDvv("TEAM123456", "0x10000(runtime)", "dev.owo.other"),
                "signed identifier mismatch"
            ),
            (
                "missing Hardened Runtime flag",
                letterDr,
                "",
                validDvv("TEAM123456", "0x0(nonruntime)", "dev.owo.macrosd"),
                "Hardened Runtime flag missing"
            ),
            (
                "mismatched TeamIdentifier",
                letterDr,
                "",
                validDvv("OTHER99999", "0x10000(runtime)", "dev.owo.macrosd"),
                "subject.OU mismatch"
            ),
        ]

        for neg in negativeCases {
            let (rc, out) = try runWithFakeCodesign(
                teamId: "TEAM123456",
                drStdout: neg.drStdout,
                drStderr: neg.drStderr,
                dvvOut: neg.dvvOut
            )
            XCTAssertNotEqual(rc, 0, "\(neg.label) must fail closed: \(out)")
            XCTAssertTrue(out.contains(neg.expectedError), "\(neg.label): expected '\(neg.expectedError)' in output: \(out)")
        }
    }

    func testHeadlessLoadBindingsStripsLegacyCmdOButPreservesCustomizedSameIdBinding() throws {
        let root = URL(fileURLWithPath: "/private/tmp/owo-headless-mig-\(UUID().uuidString.prefix(8))", isDirectory: true)
        addTeardownBlock { try? FileManager.default.removeItem(at: root) }
        let vault = MacroVault(directoryURL: root.appendingPathComponent("products/macros", isDirectory: true))

        let stockLegacy = MacroBinding(
            id: "global_cmd_o_compare_wispr",
            name: "Compare Wispr start (⌘O ×2)",
            trigger: KeybindTrigger(scope: .global, key: "o", modifiers: ["cmd"], gesture: .doubleTap),
            action: .shellScript("echo old")
        )
        let editedSameId = MacroBinding(
            id: "global_cmd_o_compare_wispr_stop",
            name: "User Rebound Compare",
            trigger: KeybindTrigger(scope: .global, key: "f18", modifiers: ["cmd", "shift"], gesture: .singleTap),
            action: .shellScript("echo custom")
        )
        try vault.saveBindings([])
        let encoder = JSONEncoder()
        let v2Data = try encoder.encode(MacroVaultDocument(
            schemaVersion: 2,
            bindings: [stockLegacy, editedSameId]
        ))
        try v2Data.write(to: vault.macrosFileURL)
        XCTAssertEqual(Darwin.chmod(vault.macrosFileURL.path, 0o600), 0)

        let loaded = try XCTUnwrap(try vault.migrateBindingsIfNeeded())
        XCTAssertEqual(loaded, [editedSameId], "migrateBindingsIfNeeded must strip stock Cmd+O hijack while preserving user-rebound keys")
    }

    // MARK: - 7. Issue #42: AppleEvents Pre-flight, Zero Focus-Steal Accessibility, One-Click Relaunch & auth.perm_report

    func testAppleEventsPreflightStatusMappingAndOsascriptPreflight() {
        XCTAssertEqual(AppleEventsPreflight.mapStatus(noErr), .granted)
        XCTAssertEqual(AppleEventsPreflight.mapStatus(OSStatus(errAEEventWouldRequireUserConsent)), .notDetermined)
        XCTAssertEqual(AppleEventsPreflight.mapStatus(OSStatus(procNotFound)), .notDetermined)
        XCTAssertEqual(AppleEventsPreflight.mapStatus(OSStatus(paramErr)), .notDetermined)
        XCTAssertEqual(AppleEventsPreflight.mapStatus(OSStatus(errAEEventNotPermitted)), .denied)

        XCTAssertEqual(
            AppleEventsPreflight.inferredTargetBundleId(
                command: "/usr/bin/osascript",
                args: ["-e", "tell application \"System Events\" to keystroke \"a\""]
            ),
            "com.apple.systemevents"
        )
        XCTAssertEqual(
            AppleEventsPreflight.inferredTargetBundleId(
                command: "/bin/zsh",
                args: ["-lc", "osascript -e 'tell application \"Finder\" to activate'"]
            ),
            "com.apple.finder"
        )
        XCTAssertEqual(
            AppleEventsPreflight.inferredTargetBundleId(
                command: "/bin/sh",
                args: ["-c", "osascript -e \"tell application \\\"Finder\\\" to activate\""]
            ),
            "com.apple.finder"
        )
        XCTAssertEqual(
            AppleEventsPreflight.inferredTargetBundleId(
                command: "osascript",
                args: ["-e", "tell application id \"com.example.App\" to activate"]
            ),
            "com.example.App"
        )
        XCTAssertNil(
            AppleEventsPreflight.inferredTargetBundleId(
                command: "osascript",
                args: ["-e", "tell application id \"..\" to activate"]
            )
        )
        XCTAssertNil(
            AppleEventsPreflight.inferredTargetBundleId(command: "/bin/echo", args: ["osascript", "System Events"])
        )

        // Healthy snapshot with optional automation == .notDetermined omits automation from auth.perm_report
        // so owo-authd does not pin auth:permissions.local to Alert on Macs with no AppleScript history.
        let healthySnap = MacroPermissionsSnapshot.make(
            accessibilityTrusted: true,
            inputMonitoringStatus: .granted,
            automationStatus: .notDetermined
        )
        let healthyReport = AuthPermReport.arguments(
            bundleId: MacroPermissionId.canonicalBundleId,
            snapshot: healthySnap
        )
        XCTAssertEqual(
            healthyReport["permissions"],
            .array([
                .object(["permission": .string("accessibility"), "status": .string("granted")]),
                .object(["permission": .string("input_monitoring"), "status": .string("granted")]),
            ])
        )
        let deniedAutoSnap = MacroPermissionsSnapshot.make(
            accessibilityTrusted: true,
            inputMonitoringStatus: .granted,
            automationStatus: .denied
        )
        XCTAssertEqual(
            AuthPermReport.arguments(
                bundleId: MacroPermissionId.canonicalBundleId,
                snapshot: deniedAutoSnap
            )["permissions"]?.arrayValue?.count,
            3
        )

        final class CheckedBox: @unchecked Sendable {
            private let lock = NSLock()
            var targets: [String] = []
            func append(_ t: String) { lock.lock(); targets.append(t); lock.unlock() }
            func all() -> [String] { lock.lock(); defer { lock.unlock() }; return targets }
        }
        let checked = CheckedBox()
        let deniedExecutor = SystemMacroActionExecutor(
            accessibilityChecker: { true },
            appleEventsChecker: { bundleId in
                checked.append(bundleId)
                return .denied
            }
        )
        let deniedExp = expectation(description: "osascript preflight fails closed on denied Automation")
        deniedExecutor.executeShellCommand(
            command: "/usr/bin/osascript",
            args: ["-e", "tell application \"System Events\" to return 1"],
            cwd: nil
        ) { result in
            if case .failure(let err) = result,
               let aeErr = err as? MacroAutomationError,
               aeErr == .appleEventsPermissionDenied(targetBundleId: "com.apple.systemevents")
            {
                deniedExp.fulfill()
            } else {
                XCTFail("Expected appleEventsPermissionDenied, got \(result)")
            }
        }
        wait(for: [deniedExp], timeout: 2.0)
        XCTAssertEqual(checked.all(), ["com.apple.systemevents"])
    }

    func testAccessibilityRetriesNeverStealFocusOrLoopPromptsAcross5SecondIntervals() {
        let clock = ManualClock(initialMs: 1_000)
        let hotkey = MutableMockHotkeySource(axTrusted: false, promptGrantsOnCall: false)
        let hid = MutableMockHidSource(status: .denied)

        final class FocusSpy: @unchecked Sendable {
            private let lock = NSLock()
            var activations = 0
            var settingsOpens: [String] = []
            func recordActivate() { lock.lock(); activations += 1; lock.unlock() }
            func recordOpen(_ u: String) { lock.lock(); settingsOpens.append(u); lock.unlock() }
            func snapshot() -> (activations: Int, opens: [String]) {
                lock.lock(); defer { lock.unlock() }; return (activations, settingsOpens)
            }
        }
        let spy = FocusSpy()
        let coordinator = MacroPermissionCoordinator(
            hotkeySource: hotkey,
            hidSource: hid,
            clock: clock,
            guiCapable: true,
            appleEventsStatusChecker: { .notDetermined },
            openSettingsURL: { url in spy.recordOpen(url); return true },
            activateAppBeforePrompt: { spy.recordActivate() }
        )

        // 1. Background action-time retry MUST NOT call activateAppBeforePrompt or open Settings,
        //    and MUST NOT re-prompt every 5 seconds while denied.
        let first = coordinator.handleActionTimeMissingPermission(.accessibility)
        XCTAssertEqual(first?.actionTaken, "prompted")
        XCTAssertEqual(hotkey.counts().prompts, 1)
        XCTAssertEqual(spy.snapshot().activations, 0, "background retry must never steal focus")
        XCTAssertEqual(spy.snapshot().opens, [], "background retry must never launch System Settings")

        for _ in 0..<4 {
            clock.advance(ms: 6_000)
            let retry = coordinator.handleActionTimeMissingPermission(.accessibility)
            XCTAssertEqual(retry?.actionTaken, "rechecked", "subsequent retries past 5s must only non-prompting recheck")
        }
        XCTAssertEqual(hotkey.counts().prompts, 1, "Accessibility prompt must never loop every 5 seconds")
        XCTAssertEqual(spy.snapshot().activations, 0, "focus must never be stolen across retry loop")
        XCTAssertEqual(spy.snapshot().opens, [])

        // 2. Explicit user Allow after already prompted deep-links Settings instead of re-prompting.
        let explicitAuto = coordinator.requestPermission(permission: .accessibility, mode: .auto)
        XCTAssertEqual(explicitAuto.actionTaken, "opened_settings")
        XCTAssertEqual(hotkey.counts().prompts, 1)
        XCTAssertEqual(spy.snapshot().opens, [MacroPermissionId.accessibility.settingsURL])

        // 3. Granting Accessibility resets the latch cleanly.
        hotkey.setAccessibilityTrusted(true)
        let grantedSnap = coordinator.currentSnapshot()
        XCTAssertEqual(grantedSnap.item(for: .accessibility)?.status, .granted)
        hotkey.setAccessibilityTrusted(false)
        XCTAssertEqual(coordinator.currentSnapshot().item(for: .accessibility)?.canPrompt, true)
    }

    @MainActor
    func testOneClickRelaunchInStudioBannerKeypadRowAndTier5ControlPlane() async throws {
        // 1. Pure command planner uses positional args (zero shell injection), bounded wait, non-focus-stealing `-g`, and forwards CLI args.
        let appCmd = ProcessRelauncher.planCommand(
            currentPid: 4242,
            bundlePath: "/Applications/OwO Macros's \"Test\".app",
            executablePath: "/Applications/OwO Macros.app/Contents/MacOS/owo-macrosd",
            processArguments: ["-psn_0_123", "--socket", "/tmp/custom.sock"]
        )
        XCTAssertEqual(appCmd.executablePath, "/bin/sh")
        XCTAssertEqual(appCmd.arguments.prefix(3), ["-c", appCmd.arguments[1], "_"])
        XCTAssertEqual(appCmd.arguments[3], "4242")
        XCTAssertEqual(appCmd.arguments[4], "/Applications/OwO Macros's \"Test\".app")
        XCTAssertEqual(Array(appCmd.arguments.dropFirst(5)), ["--socket", "/tmp/custom.sock"])
        XCTAssertTrue(appCmd.arguments[1].contains("-lt 100"), "wait loop must be bounded")
        XCTAssertTrue(appCmd.arguments[1].contains("/usr/bin/open -g"), "must use non-focus-stealing /usr/bin/open -g")
        XCTAssertFalse(appCmd.arguments[1].contains("4242"), "pid must be passed positionally, not interpolated")
        XCTAssertFalse(appCmd.arguments[1].contains("Test"), "bundle path must be passed positionally, not interpolated")

        var spawnedCmd: ProcessRelauncher.LaunchCommand?
        var shutdownCalled = false
        let ok = ProcessRelauncher.relaunchCurrentProcess(
            serviceLabel: MacroPermissionId.canonicalBundleId,
            currentPid: 99,
            bundlePath: "/Applications/OwO Macros.app",
            executablePath: "/Applications/OwO Macros.app/Contents/MacOS/owo-macrosd",
            processArguments: [],
            environment: [:],
            spawn: { spawnedCmd = $0 },
            initiateShutdown: { shutdownCalled = true }
        )
        XCTAssertTrue(ok)
        XCTAssertNotNil(spawnedCmd)
        XCTAssertTrue(shutdownCalled)

        // Under launchd KeepAlive supervision (dev.owo.macrosd), skip spawning `open` and exit cleanly for respawn.
        var launchdSpawned = false
        var launchdShutdown = false
        let launchdOk = ProcessRelauncher.relaunchCurrentProcess(
            serviceLabel: MacroPermissionId.canonicalBundleId,
            currentPid: 99,
            bundlePath: "/Applications/OwO Macros.app",
            executablePath: "/Applications/OwO Macros.app/Contents/MacOS/owo-macrosd",
            processArguments: ["--socket", "/tmp/owod.sock"],
            environment: ["LAUNCH_JOB_LABEL": "dev.owo.macrosd"],
            spawn: { _ in launchdSpawned = true },
            initiateShutdown: { launchdShutdown = true }
        )
        XCTAssertTrue(launchdOk)
        XCTAssertFalse(launchdSpawned, "launchd-supervised job should exit cleanly without racing open")
        XCTAssertTrue(launchdShutdown)

        // 2. Tier 5 manifest & owner handler for macros.relaunch.
        let manifest = MacroDispatcher.defaultAbilityManifest()
        try manifest.validate()
        XCTAssertTrue(manifest.commands.contains(where: { $0.name == "macros.relaunch" }))

        final class RelaunchFlag: @unchecked Sendable {
            private let lock = NSLock()
            var count = 0
            func bump() -> Bool { lock.lock(); count += 1; lock.unlock(); return true }
            func value() -> Int { lock.lock(); defer { lock.unlock() }; return count }
        }
        let relaunchFlag = RelaunchFlag()
        let host = ClosureMacroDispatcherHostPort()
        let dispatcher = MacroDispatcher(clock: ManualClock(), sink: StandaloneControlPlaneSink(), host: host)
        XCTAssertEqual(
            try dispatcher.handleServiceCall(action: "relaunch", arguments: [:])["relaunching"],
            .bool(false)
        )
        host.relaunchHandler = { relaunchFlag.bump() }
        let relaunchRes = try dispatcher.handleServiceCall(action: "relaunch", arguments: [:])
        XCTAssertEqual(relaunchRes["relaunching"], .bool(true))
        XCTAssertEqual(relaunchRes["reason"], .string("relaunch_scheduled"))
        XCTAssertEqual(relaunchFlag.value(), 1)

        // 3. Studio Banner & Keypad row project one-click Relaunch actions when requiresRestart == true
        //    and route strictly through service.call("macros", "relaunch") with zero NSWindow spies.
        var capturedCalls: [ServiceCallParams] = []
        let backend = MacrosStudioControlBackend(
            initialSnapshot: MacrosStudioDaemonSnapshot(isSyncedToOwod: true),
            controlCall: { call in
                capturedCalls.append(call)
                return ["relaunching": .bool(true), "reason": .string("relaunch_scheduled")]
            },
            openSystemSettings: { _ in },
            revealVault: {}
        )
        let store = MacrosStudioStore(backend: backend)
        backend.pushPermissions(MacroPermissionsSnapshot.make(
            accessibilityTrusted: true,
            inputMonitoringStatus: .granted,
            automationStatus: .notDetermined,
            guiCapable: true,
            inputMonitoringRequiresRestart: true
        ))
        XCTAssertEqual(store.renderState.macrosTab.permissionBanner?.showRelaunchButton, true)
        XCTAssertTrue(store.relaunchApp())
        await store.waitForPendingCommand()

        store.selectTab(.keypad)
        XCTAssertTrue(store.renderState.keypadTab.inputMonitoringRow.showRelaunchButton)
        XCTAssertTrue(store.relaunchApp())
        await store.waitForPendingCommand()

        XCTAssertEqual(capturedCalls.map(\.serviceId), ["macros", "macros"])
        XCTAssertEqual(capturedCalls.map(\.action), ["relaunch", "relaunch"])
        XCTAssertEqual(store.renderState.chrome.feedbackText, "Relaunching OwO Macros…")
    }

    func testDaemonReportsLiveTCCStatusToAuthdAndHandlesRelaunchOverSocket() throws {
        let baseDir = "/tmp/owo-auth-rep-\(UUID().uuidString.prefix(8))"
        let sockPath = "\(baseDir)/owod.sock"
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        let hotkey = MutableMockHotkeySource(axTrusted: false)
        let hid = MutableMockHidSource(status: .notDetermined)
        let distCenter = NotificationCenter()

        final class SharedState: @unchecked Sendable {
            private let lock = NSLock()
            var keepRunning = true
            var authReports: [[String: JSONValue]] = []
            var relaunchCount = 0
            var serverErr: Error?
            func stop() { lock.lock(); keepRunning = false; lock.unlock() }
            func shouldRun() -> Bool { lock.lock(); defer { lock.unlock() }; return keepRunning }
            func addReport(_ args: [String: JSONValue]) { lock.lock(); authReports.append(args); lock.unlock() }
            func bumpRelaunch() -> Bool { lock.lock(); relaunchCount += 1; lock.unlock(); return true }
            func setErr(_ e: Error) { lock.lock(); serverErr = e; lock.unlock() }
            func snapshot() -> ([[String: JSONValue]], Int, Error?) {
                lock.lock(); defer { lock.unlock() }; return (authReports, relaunchCount, serverErr)
            }
        }
        let shared = SharedState()
        let firstReportExp = expectation(description: "initial auth.perm_report received on connect")
        let updatedReportExp = expectation(description: "live updated auth.perm_report received after TCC grant")
        let serverDone = expectation(description: "mock owod completed auth.perm_report and macros.relaunch")

        DispatchQueue.global(qos: .userInitiated).async {
            do {
                let conn = try listener.acceptVerified(timeoutMs: 3_000)
                defer { conn.close() }

                // Handshake + advertise online `auth` service in service.discover.
                guard case .req(let hId, "hello", _) = try Self.recvEnvelope(conn) else {
                    throw OwoCtlError.invalidFrame("hello")
                }
                try Self.sendEnvelope(conn, .resOk(id: hId, result: try encodeToJSONObject(HelloResult(
                    daemonVersion: "2.0.0", sessionId: "ses_aaaa1111bbbb2222",
                    pingIntervalMs: 0, idleTimeoutMs: 45_000, clientId: "cli_auth_t", hubEpoch: 1
                ))))
                guard case .req(let rId, "service.register", _) = try Self.recvEnvelope(conn) else {
                    throw OwoCtlError.invalidFrame("service.register")
                }
                try Self.sendEnvelope(conn, .resOk(id: rId, result: try encodeToJSONObject(RegisterResult(
                    registered: true, serviceId: "macros", registryRev: 1
                ))))
                guard case .req(let pId, "state.publish", _) = try Self.recvEnvelope(conn) else {
                    throw OwoCtlError.invalidFrame("pause state.publish")
                }
                try Self.sendEnvelope(conn, .resOk(id: pId, result: [:]))
                guard case .req(let permId, "state.publish", _) = try Self.recvEnvelope(conn) else {
                    throw OwoCtlError.invalidFrame("permissions state.publish")
                }
                try Self.sendEnvelope(conn, .resOk(id: permId, result: [:]))
                guard case .req(let sId, "events.subscribe", _) = try Self.recvEnvelope(conn) else {
                    throw OwoCtlError.invalidFrame("events.subscribe")
                }
                try Self.sendEnvelope(conn, .resOk(id: sId, result: try encodeToJSONObject(EventSubscribeResult(
                    subscribed: ["hw.input.key", "config.changed"], hubEpoch: 1, seq: 1
                ))))
                guard case .req(let wId, "state.watch", _) = try Self.recvEnvelope(conn) else {
                    throw OwoCtlError.invalidFrame("state.watch")
                }
                try Self.sendEnvelope(conn, .resOk(id: wId, result: try encodeToJSONObject(StateWatchResult(
                    subscribed: true, snapshot: [], hubEpoch: 1, seq: 1
                ))))
                guard case .req(let dId, "service.discover", _) = try Self.recvEnvelope(conn) else {
                    throw OwoCtlError.invalidFrame("service.discover")
                }
                let authProduct = ProductAbilitiesRecord(
                    serviceId: "auth",
                    version: "2.0.0",
                    online: true,
                    capabilities: ["commands", "state"],
                    abilities: AbilityManifest()
                )
                try Self.sendEnvelope(conn, .resOk(id: dId, result: try encodeToJSONObject(
                    ServiceDiscoverResult(products: [authProduct])
                )))

                // Expect initial service.call("auth", "perm_report") immediately after discover!
                guard case .req(let rep1Id, "service.call", let rep1Params) = try Self.recvEnvelope(conn),
                      rep1Params["service_id"] == .string("auth"),
                      rep1Params["action"] == .string("perm_report"),
                      let rep1Args = rep1Params["arguments"]?.objectValue
                else {
                    throw OwoCtlError.invalidFrame("expected initial auth.perm_report")
                }
                shared.addReport(rep1Args)
                try Self.sendEnvelope(conn, .resOk(id: rep1Id, result: ["reported_count": .int(3)]))
                firstReportExp.fulfill()

                // Flip Accessibility to granted and post com.apple.accessibility.api -> expect state.publish + updated auth.perm_report.
                hotkey.setAccessibilityTrusted(true)
                distCenter.post(name: DaemonInputLoop.accessibilityNotificationName, object: nil)

                var gotUpdatedReport = false
                while !gotUpdatedReport {
                    let env = try Self.recvEnvelope(conn)
                    switch env {
                    case .req(let id, "state.publish", _):
                        try Self.sendEnvelope(conn, .resOk(id: id, result: [:]))
                    case .req(let id, "service.call", let params)
                        where params["service_id"] == .string("auth") && params["action"] == .string("perm_report"):
                        if let args = params["arguments"]?.objectValue {
                            shared.addReport(args)
                        }
                        // Return a remoteError on update to also verify fail-soft behavior (daemon stays connected).
                        try Self.sendEnvelope(conn, .resErr(id: id, error: ErrorObject(
                            code: .unavailable, message: "authd restarting"
                        )))
                        gotUpdatedReport = true
                        updatedReportExp.fulfill()
                    default:
                        continue
                    }
                }

                // Verify daemon stayed connected and serves macros.relaunch cleanly.
                try Self.sendEnvelope(conn, .req(id: 77, method: "service.call", params: [
                    "service_id": .string("macros"),
                    "action": .string("relaunch"),
                    "arguments": .object([:]),
                ]))
                guard case .resOk(let replyId, let replyObj) = try Self.recvEnvelope(conn),
                      replyId == 77,
                      replyObj["relaunching"] == .bool(true)
                else {
                    throw OwoCtlError.invalidFrame("expected macros.relaunch resOk")
                }
            } catch {
                shared.setErr(error)
            }
            serverDone.fulfill()
        }

        let runnerDone = expectation(description: "runner exited cleanly")
        DispatchQueue.global(qos: .userInitiated).async {
            let code = MacroDaemonRunner.run(
                socketPath: sockPath,
                once: false,
                hotkeySource: hotkey,
                hidSource: hid,
                baseBindings: MacroDispatcher.defaultWootingUwUBindings(),
                appleEventsStatusChecker: { .granted },
                distributedNotificationCenter: distCenter,
                appNotificationCenter: NotificationCenter(),
                onRelaunch: { shared.bumpRelaunch() },
                shouldContinue: { shared.shouldRun() },
                onError: { _, _, _ in }
            )
            XCTAssertEqual(code, 0)
            runnerDone.fulfill()
        }

        wait(for: [firstReportExp, updatedReportExp, serverDone], timeout: 6.0)
        shared.stop()
        wait(for: [runnerDone], timeout: 3.0)

        let (reports, relaunchCount, serverErr) = shared.snapshot()
        XCTAssertNil(serverErr)
        XCTAssertEqual(relaunchCount, 1)
        XCTAssertEqual(reports.count, 2)

        // Verify strict owo-authd PermReportRequest schema (bundle_id + permissions[{permission, status}], zero unknown keys).
        let first = reports[0]
        XCTAssertEqual(Set(first.keys), ["bundle_id", "permissions"])
        XCTAssertEqual(first["bundle_id"], .string("dev.owo.macrosd"))
        let firstEntries = try XCTUnwrap(first["permissions"]?.arrayValue)
        XCTAssertEqual(firstEntries.count, 3)
        XCTAssertEqual(firstEntries[0], .object(["permission": .string("accessibility"), "status": .string("denied")]))
        XCTAssertEqual(firstEntries[1], .object(["permission": .string("input_monitoring"), "status": .string("not_determined")]))
        XCTAssertEqual(firstEntries[2], .object(["permission": .string("automation"), "status": .string("granted")]))

        let secondEntries = try XCTUnwrap(reports[1]["permissions"]?.arrayValue)
        XCTAssertEqual(secondEntries[0], .object(["permission": .string("accessibility"), "status": .string("granted")]))
    }

    // MARK: - 8. Issue #48: Single-Instance InstanceLock Guard & Coordinated Shutdown

    func testOwoMacrosdSingleInstanceFlockGuardExitsCleanlyOnContention() throws {
        let tmpRoot = URL(fileURLWithPath: "/private/tmp/owo-macros-lock-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: tmpRoot, withIntermediateDirectories: true)
        addTeardownBlock { try? FileManager.default.removeItem(at: tmpRoot) }

        let env: [String: String] = [
            "PATH": "/usr/bin:/bin",
            "OWO_HOME": tmpRoot.path,
            "HOME": tmpRoot.path,
        ]
        let lockURL = InstanceLock.defaultLockURL(
            serviceId: MacroDispatcher.canonicalServiceId,
            environment: env
        )

        let bundleDirBin = Bundle(for: type(of: self)).bundleURL
            .deletingLastPathComponent()
            .appendingPathComponent("owo-macrosd")
        let debugBin = Self.packageRepoRoot.appendingPathComponent(".build/debug/owo-macrosd")
        let binURL = FileManager.default.isExecutableFile(atPath: bundleDirBin.path) ? bundleDirBin : debugBin
        guard FileManager.default.isExecutableFile(atPath: binURL.path) else {
            return XCTFail("Expected compiled owo-macrosd binary at \(binURL.path)")
        }

        // Hold the isolated temp lock to simulate an active owo-macrosd instance (never touches live ~/.owo).
        let heldLock = try InstanceLock.acquire(at: lockURL, pid: 42424)
        defer { heldLock.release() }

        let runDir = tmpRoot.appendingPathComponent("run", isDirectory: true)
        try FileManager.default.createDirectory(at: runDir, withIntermediateDirectories: true)
        XCTAssertEqual(Darwin.chmod(runDir.path, mode_t(0o700)), 0)
        let sockPath = runDir.appendingPathComponent("unused-owod.sock").path

        // 1. Both --headless and --window exit cleanly (status 0 for launchd KeepAlive) with redacted ALREADY_RUNNING JSON.
        for modeFlag in ["--headless", "--window"] {
            let (rc, output) = try Self.runSubprocess(
                executable: binURL.path,
                args: [modeFlag, "--socket", sockPath],
                env: env
            )
            XCTAssertEqual(rc, 0, "Duplicate \(modeFlag) owo-macrosd must exit 0 cleanly when lock is held; output=\(output)")
            XCTAssertFalse(output.contains(tmpRoot.path), "stderr JSON must redact $HOME paths: \(output)")
            let payload = try XCTUnwrap(
                try JSONDecoder().decode([String: JSONValue].self, from: Data(output.trimmingCharacters(in: .whitespacesAndNewlines).utf8))
            )
            XCTAssertEqual(payload["ok"], .bool(false))
            XCTAssertEqual(payload["code"], .string("ALREADY_RUNNING"))
            XCTAssertEqual(payload["event"], .string("instance_lock_held"))
            XCTAssertEqual(payload["pid"], .int(42424))
            XCTAssertEqual(payload["lock_path"], .string("~/products/macros/macros.lock"))
        }

        // 2. Diagnostic, self-check, and one-shot --once invocations must NOT contend on the daemon InstanceLock.
        let (selfCheckRc, selfCheckOut) = try Self.runSubprocess(
            executable: binURL.path,
            args: ["--self-check"],
            env: env
        )
        XCTAssertEqual(selfCheckRc, 0, selfCheckOut)

        let (doctorRc, doctorOut) = try Self.runSubprocess(
            executable: binURL.path,
            args: ["--doctor"],
            env: env
        )
        let doctorPayload = try XCTUnwrap(
            try JSONDecoder().decode([String: JSONValue].self, from: Data(doctorOut.trimmingCharacters(in: .whitespacesAndNewlines).utf8))
        )
        XCTAssertEqual(doctorRc, MacroDaemonRunner.doctorExitCode(report: doctorPayload), doctorOut)

        let onceSockPath = runDir.appendingPathComponent("once-owod.sock").path
        let onceListener = try UnixSocketListener.bind(path: onceSockPath)
        defer { onceListener.close() }
        let onceServerDone = expectation(description: "mock owod handled --once while daemon lock held")
        DispatchQueue.global(qos: .userInitiated).async {
            if let conn = try? onceListener.acceptVerified(timeoutMs: 3_000) {
                defer { conn.close() }
                try? Self.performMockOwodHandshake(conn, clientId: "cli_once", expectConfigGet: false)
            }
            onceServerDone.fulfill()
        }
        let (onceRc, onceOut) = try Self.runSubprocess(
            executable: binURL.path,
            args: ["--headless", "--once", "--socket", onceSockPath],
            env: env
        )
        wait(for: [onceServerDone], timeout: 4.0)
        XCTAssertEqual(onceRc, 0, onceOut)
        XCTAssertTrue(onceOut.contains("\"registered\":true"), onceOut)

        // 3. Release our lock and verify a live owo-macrosd acquires it, writes its PID, and blocks duplicates.
        heldLock.release()

        let proc = Process()
        proc.executableURL = binURL
        proc.arguments = ["--headless", "--socket", sockPath]
        proc.environment = env
        proc.standardOutput = FileHandle.nullDevice
        proc.standardError = FileHandle.nullDevice
        try proc.run()
        defer {
            if proc.isRunning {
                proc.terminate()
                proc.waitUntilExit()
            }
        }

        let expectedPid = proc.processIdentifier
        let deadline = Date().addingTimeInterval(3.0)
        var pidWritten = false
        while Date() < deadline {
            if let text = try? String(contentsOf: lockURL, encoding: .utf8)
                .trimmingCharacters(in: .whitespacesAndNewlines),
                text == String(expectedPid)
            {
                pidWritten = true
                break
            }
            usleep(25_000)
        }
        XCTAssertTrue(pidWritten, "Running owo-macrosd must write its PID \(expectedPid) to \(lockURL.path)")

        XCTAssertThrowsError(try InstanceLock.acquire(at: lockURL, pid: 99999)) { err in
            guard case InstanceLockError.alreadyRunning(let holderPid, _) = err else {
                XCTFail("Expected InstanceLockError.alreadyRunning, got \(err)")
                return
            }
            XCTAssertEqual(holderPid, expectedPid)
        }

        let (dupRc, dupOut) = try Self.runSubprocess(
            executable: binURL.path,
            args: ["--headless", "--socket", sockPath],
            env: env
        )
        XCTAssertEqual(dupRc, 0, dupOut)
        XCTAssertTrue(dupOut.contains("\"code\":\"ALREADY_RUNNING\""), dupOut)
        XCTAssertTrue(dupOut.contains("\"pid\":\(expectedPid)"), dupOut)

        proc.terminate()
        proc.waitUntilExit()

        // After graceful termination, the lock must be immediately re-acquirable.
        let reacquired = try InstanceLock.acquire(at: lockURL, pid: 77777)
        reacquired.release()

        // 4. Security failure (symlink at lockfile) must fail closed with non-zero exit code 1.
        let symlinkRoot = tmpRoot.appendingPathComponent("sym-owo", isDirectory: true)
        let symParent = symlinkRoot.appendingPathComponent("products/macros", isDirectory: true)
        try FileManager.default.createDirectory(at: symParent, withIntermediateDirectories: true)
        XCTAssertEqual(Darwin.chmod(symParent.path, mode_t(0o700)), 0)
        let decoy = symParent.appendingPathComponent("decoy.lock")
        try Data().write(to: decoy)
        try FileManager.default.createSymbolicLink(
            at: symParent.appendingPathComponent("macros.lock"),
            withDestinationURL: decoy
        )
        var symEnv = env
        symEnv["OWO_HOME"] = symlinkRoot.path
        let (symRc, symOut) = try Self.runSubprocess(
            executable: binURL.path,
            args: ["--headless", "--socket", sockPath],
            env: symEnv
        )
        XCTAssertEqual(symRc, 1, "Symlink lockfile must fail closed with exit 1: \(symOut)")
        XCTAssertTrue(symOut.contains("\"event\":\"instance_lock_error\""), symOut)
    }

    func testCoordinatedShutdownWithSimultaneousSocketEOFExitsCleanlyWithoutTransportError() throws {
        let baseDir = "/tmp/owo-shut-eof-\(UUID().uuidString.prefix(8))"
        let sockPath = "\(baseDir)/owod.sock"
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        final class Control: @unchecked Sendable {
            private let lock = NSLock()
            var keepRunning = true
            var errors: [String] = []
            func stop() { lock.lock(); keepRunning = false; lock.unlock() }
            func shouldRun() -> Bool { lock.lock(); defer { lock.unlock() }; return keepRunning }
            func recordErr(_ ev: String) { lock.lock(); errors.append(ev); lock.unlock() }
            func allErrors() -> [String] { lock.lock(); defer { lock.unlock() }; return errors }
        }
        let control = Control()
        let hostAdapter = RecordingMacroSessionHostAdapter()
        let sessionBox = MacroDaemonSessionBox()
        let connectedExp = expectation(description: "connected")
        let enteredIdlePoll = expectation(description: "blocked in poll(-1)")
        enteredIdlePoll.assertForOverFulfill = false
        let releaseServer = DispatchSemaphore(value: 0)
        let serverDone = expectation(description: "server closed socket")

        hostAdapter.onConnectionChanged = { connected in
            if connected { connectedExp.fulfill() }
        }

        DispatchQueue.global(qos: .userInitiated).async {
            if let conn = try? listener.acceptVerified(timeoutMs: 3_000) {
                try? Self.performMockOwodHandshake(conn, clientId: "cli_shut", expectConfigGet: false)
                _ = releaseServer.wait(timeout: .now() + .seconds(3))
                conn.close()
            }
            serverDone.fulfill()
        }

        let runnerDone = expectation(description: "runner exited cleanly")
        DispatchQueue.global(qos: .userInitiated).async {
            let code = MacroDaemonRunner.run(
                socketPath: sockPath,
                once: false,
                hotkeySource: MutableMockHotkeySource(axTrusted: true),
                standaloneFallback: true,
                reconnectOnDisconnect: true,
                distributedNotificationCenter: NotificationCenter(),
                appNotificationCenter: NotificationCenter(),
                wakeNotificationCenter: NotificationCenter(),
                hostAdapter: hostAdapter,
                shouldContinue: { control.shouldRun() },
                onSessionReady: { sessionBox.attach($0) },
                onError: { ev, _, _ in control.recordErr(ev) },
                onPollWait: { timeoutMs in
                    if timeoutMs == -1 { enteredIdlePoll.fulfill() }
                }
            )
            XCTAssertEqual(code, 0)
            runnerDone.fulfill()
        }

        wait(for: [connectedExp, enteredIdlePoll], timeout: 4.0)
        // Trigger shutdown + wakePipe + socket EOF simultaneously.
        control.stop()
        releaseServer.signal()
        sessionBox.requestWake()

        wait(for: [serverDone, runnerDone], timeout: 3.0)
        XCTAssertFalse(
            control.allErrors().contains("transport_closed"),
            "Coordinated shutdown racing socket EOF must not log spurious transport_closed; errors=\(control.allErrors())"
        )
    }
}
