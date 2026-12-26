import AppKit
import Darwin
import Foundation
import XCTest
@testable import OwoCtlSwift
@testable import OwoMacros
@testable import OwoMacrosUI

private final class IdleWakeSpySink: ControlPlaneSink, @unchecked Sendable {
    let clientId: String? = "cli_idle_wake_test"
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
}

private final class FailingKeystrokeExecutor: MacroActionExecutor, @unchecked Sendable {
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
        completion(.failure(GlobalHotkeyError.accessibilityPermissionDenied))
    }

    func executeKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        completion(.failure(GlobalHotkeyError.accessibilityPermissionDenied))
    }

    func repostKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        completion(.success(()))
    }
}

private final class QoSObservingHotkeySource: GlobalHotkeySource, @unchecked Sendable {
    private let lock = NSLock()
    private var handler: (@Sendable (UnifiedInputEvent) -> Void)?
    private var capturedQoS: QualityOfService?
    private var capturedPthreadQoS: qos_class_t?
    private var capturedThreadName: String?

    func isAccessibilityTrusted() -> Bool { true }

    func start(handler: @escaping @Sendable (UnifiedInputEvent) -> Void) throws {
        lock.lock()
        self.handler = handler
        self.capturedQoS = Thread.current.qualityOfService
        self.capturedPthreadQoS = qos_class_self()
        self.capturedThreadName = Thread.current.name
        lock.unlock()
    }

    func stop() {
        lock.lock()
        handler = nil
        lock.unlock()
    }

    func emit(_ event: UnifiedInputEvent) {
        lock.lock()
        let cb = handler
        lock.unlock()
        cb?(event)
    }

    func observedThreadInfo() -> (qos: QualityOfService?, pthreadQoS: qos_class_t?, name: String?) {
        lock.lock()
        defer { lock.unlock() }
        return (capturedQoS, capturedPthreadQoS, capturedThreadName)
    }
}

final class ZeroWakeupLazyWindowQoSTests: XCTestCase {
    // MARK: - 1. MacroDispatcher.nextDeadlineMs(nowMs:) across all 4 sources

    func testNextDeadlineMsAcrossGestureCaptureLayerAndPermissionRetry() throws {
        let clock = ManualClock(initialMs: 1_000)
        let sink = IdleWakeSpySink()
        let layerManager = MacroLayerManager(clock: clock)
        try layerManager.registerLayer(RegisteredMacroLayer(
            spec: MacroLayerSpec(
                layerId: "timed_layer",
                whenState: MacroLayerTrigger(serviceId: "buddy", key: "buddy.mode", summaryState: .working),
                ttlMs: 5_000,
                priority: 2
            ),
            bindings: [],
            zeroDownLag: false
        ))
        try layerManager.registerLayer(RegisteredMacroLayer(
            spec: MacroLayerSpec(
                layerId: "untimed_layer",
                whenState: MacroLayerTrigger(serviceId: "buddy", key: "buddy.forever", summaryState: .working),
                ttlMs: nil,
                priority: 1
            ),
            bindings: [],
            zeroDownLag: false
        ))

        let retryBinding = MacroBinding(
            id: "retry-enter",
            key: "k9",
            gesture: .singleTap,
            action: .sendKeystroke(key: "return", modifiers: [])
        )
        let dispatcher = MacroDispatcher(
            clock: clock,
            gestureEngine: GestureEngine(config: GestureTimingConfig(
                chordWindowMs: 60,
                doubleTapWindowMs: 280,
                holdThresholdMs: 600
            )),
            layerManager: layerManager,
            baseBindings: [retryBinding],
            sink: sink,
            actionExecutor: FailingKeystrokeExecutor()
        )

        // Idle -> nil deadline.
        XCTAssertNil(dispatcher.nextDeadlineMs(nowMs: clock.nowMs()))

        // Untimed layer produces no deadline.
        try layerManager.applyStateDelta(StateDeltaParams(
            serviceId: "buddy",
            key: "buddy.forever",
            removed: false,
            summaryState: .working,
            payload: [:],
            updatedAtUnixMs: 1_000,
            hostId: "local"
        ))
        XCTAssertNil(dispatcher.nextDeadlineMs(nowMs: clock.nowMs()))

        // 1. Timed layer lease (ttl = 5_000 ms at t=1_000 -> deadline at t=6_000).
        try layerManager.applyStateDelta(StateDeltaParams(
            serviceId: "buddy",
            key: "buddy.mode",
            removed: false,
            summaryState: .working,
            payload: [:],
            updatedAtUnixMs: 1_000,
            hostId: "local"
        ))
        XCTAssertEqual(dispatcher.nextDeadlineMs(nowMs: 1_000), 5_000)
        XCTAssertEqual(dispatcher.nextDeadlineMs(nowMs: 2_500), 3_500)
        XCTAssertEqual(dispatcher.nextDeadlineMs(nowMs: 6_500), 0)

        // 2. Capture timeout (timeout = 3_000 ms at t=1_000 -> deadline at t=4_000, earlier than 6_000).
        _ = dispatcher.captureController.startCapture(nowMs: 1_000, timeoutMs: 3_000)
        XCTAssertEqual(dispatcher.nextDeadlineMs(nowMs: 1_000), 3_000)
        _ = dispatcher.captureController.stopCapture()
        XCTAssertEqual(dispatcher.nextDeadlineMs(nowMs: 1_000), 5_000)

        // 3. GestureEngine active press hold (holdThreshold = 600 ms at t=1_000 -> deadline at t=1_600).
        _ = try dispatcher.processInput(UnifiedInputEvent(
            source: .injected,
            key: "k1",
            modifiers: [],
            phase: .down,
            timestampMs: 1_000
        ))
        XCTAssertEqual(dispatcher.nextDeadlineMs(nowMs: 1_000), 600)
        XCTAssertEqual(dispatcher.nextDeadlineMs(nowMs: 1_250), 350)

        // Advance to t=1_600 -> tick fires hold; while still held, hold no longer creates a deadline!
        clock.advance(ms: 600)
        let holdOutcomes = try dispatcher.tick(atMs: 1_600)
        XCTAssertEqual(holdOutcomes.first?.gesture.kind, .hold)
        XCTAssertEqual(dispatcher.nextDeadlineMs(nowMs: 1_600), 4_400, "Only timed_layer remains at t=6_000")

        // Release k1, then tap k9 -> pending single-tap deadline at upMs + 280 + 1 = 1_620 + 281 = 1_901.
        _ = try dispatcher.processInput(UnifiedInputEvent(
            source: .injected, key: "k1", modifiers: [], phase: .up, timestampMs: 1_605
        ))
        _ = try dispatcher.processInput(UnifiedInputEvent(
            source: .injected, key: "k9", modifiers: [], phase: .down, timestampMs: 1_610
        ))
        _ = try dispatcher.processInput(UnifiedInputEvent(
            source: .injected, key: "k9", modifiers: [], phase: .up, timestampMs: 1_620
        ))
        XCTAssertEqual(dispatcher.nextDeadlineMs(nowMs: 1_620), 281)

        // At t=1_900 (280 ms elapsed), strict `>` means singleTap is NOT yet due (1 ms remaining).
        XCTAssertEqual(dispatcher.nextDeadlineMs(nowMs: 1_900), 1)

        // At t=1_901, singleTap flushes AND FailingKeystrokeExecutor enqueues a _pendingPermissionRetries entry (15_000 ms TTL).
        clock.advance(ms: 301)
        let tapOutcomes = try dispatcher.tick(atMs: 1_901)
        XCTAssertEqual(tapOutcomes.first?.gesture.kind, .singleTap)
        XCTAssertEqual(dispatcher.pendingPermissionRetryCount, 1)

        // Expire timed_layer at t=6_000 so only _pendingPermissionRetries (expires at 1_901 + 15_000 = 16_901) remains.
        clock.advance(ms: 4_099)
        _ = try dispatcher.tick(atMs: 6_000)
        XCTAssertEqual(dispatcher.nextDeadlineMs(nowMs: 6_000), 10_901)

        // Advance to retry expiry -> tick clears retry -> nextDeadlineMs returns nil (idle).
        clock.advance(ms: 10_901)
        _ = try dispatcher.tick(atMs: 16_901)
        XCTAssertEqual(dispatcher.pendingPermissionRetryCount, 0)
        XCTAssertNil(dispatcher.nextDeadlineMs(nowMs: 16_901))
    }

    // MARK: - 3. Live MacroDaemonRunner zero-wakeup idle poll(-1) + instant wake on input, deadline, socket, shutdown

    func testDaemonRunnerBlocksInInfinitePollWhenIdleAndWakesOnInputDeadlineSocketAndShutdown() throws {
        let baseDir = "/tmp/owo-zero-wake-\(UUID().uuidString.prefix(8))"
        let sockPath = "\(baseDir)/owod.sock"
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        let hotkey = QoSObservingHotkeySource()
        let bridge = MacroDaemonRuntimeBridge()

        final class Observer: @unchecked Sendable {
            private let lock = NSLock()
            var keepRunning = true
            var pollTimeouts: [Int32] = []
            var onFirstInfinitePoll: (@Sendable () -> Void)?
            var onFiniteDeadlinePoll: (@Sendable (Int32) -> Void)?
            var onPostHoldInfinitePoll: (@Sendable () -> Void)?
            private var firedFirstIdle = false
            private var firedFinite = false
            private var holdTriggered = false
            private var firedPostHoldIdle = false

            func shouldRun() -> Bool { lock.lock(); defer { lock.unlock() }; return keepRunning }
            func stop() { lock.lock(); keepRunning = false; lock.unlock() }
            func markHoldTriggered() { lock.lock(); holdTriggered = true; lock.unlock() }

            func recordPoll(_ timeoutMs: Int32) {
                var cb1: (@Sendable () -> Void)?
                var cb2: (@Sendable (Int32) -> Void)?
                var cb3: (@Sendable () -> Void)?

                lock.lock()
                pollTimeouts.append(timeoutMs)
                if timeoutMs == -1 && !firedFirstIdle {
                    firedFirstIdle = true
                    cb1 = onFirstInfinitePoll
                } else if firedFirstIdle && timeoutMs > 0 && !firedFinite {
                    firedFinite = true
                    cb2 = onFiniteDeadlinePoll
                } else if holdTriggered && timeoutMs == -1 && !firedPostHoldIdle {
                    firedPostHoldIdle = true
                    cb3 = onPostHoldInfinitePoll
                }
                lock.unlock()

                cb1?()
                cb2?(timeoutMs)
                cb3?()
            }

            func pollCount() -> Int {
                lock.lock()
                defer { lock.unlock() }
                return pollTimeouts.count
            }

            func allTimeouts() -> [Int32] {
                lock.lock()
                defer { lock.unlock() }
                return pollTimeouts
            }
        }

        let obs = Observer()
        let enteredIdle = expectation(description: "daemon entered poll(-1) when idle")
        let enteredFiniteDeadline = expectation(description: "daemon scheduled finite deadline poll for hold")
        let holdFired = expectation(description: "hold gesture fired on exact deadline and called owod")
        let returnedToIdle = expectation(description: "daemon returned to poll(-1) after hold fired")
        let statusReplied = expectation(description: "socket frame woke poll(-1) immediately")
        let serverDone = expectation(description: "mock owod finished")
        let runnerDone = expectation(description: "daemon exited promptly on shutdown wake")

        obs.onFirstInfinitePoll = { enteredIdle.fulfill() }
        obs.onFiniteDeadlinePoll = { timeout in
            XCTAssertGreaterThan(timeout, 0)
            XCTAssertLessThanOrEqual(timeout, 200)
            enteredFiniteDeadline.fulfill()
        }
        obs.onPostHoldInfinitePoll = { returnedToIdle.fulfill() }

        final class ServerBox: @unchecked Sendable {
            private let lock = NSLock()
            var conn: UnixSocketStream?
            var err: Error?
            func setConn(_ c: UnixSocketStream?) { lock.lock(); conn = c; lock.unlock() }
            func getConn() -> UnixSocketStream? { lock.lock(); defer { lock.unlock() }; return conn }
            func setErr(_ e: Error) { lock.lock(); err = e; lock.unlock() }
            func getErr() -> Error? { lock.lock(); defer { lock.unlock() }; return err }
        }
        let serverBox = ServerBox()

        let sendStatusGate = DispatchSemaphore(value: 0)
        let closeServerGate = DispatchSemaphore(value: 0)

        DispatchQueue.global(qos: .userInitiated).async {
            do {
                let conn = try listener.acceptVerified(timeoutMs: 3_000)
                serverBox.setConn(conn)
                defer {
                    conn.close()
                    serverBox.setConn(nil)
                }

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
                    daemonVersion: "2.0.0", sessionId: "ses_0000111122223333",
                    pingIntervalMs: 0, idleTimeoutMs: 45_000, clientId: "cli_zero", hubEpoch: 1
                ))))
                guard case .req(let rId, "service.register", _) = try recv() else { throw OwoCtlError.invalidFrame("reg") }
                try send(.resOk(id: rId, result: try encodeToJSONObject(RegisterResult(registered: true, serviceId: "macros", registryRev: 1))))
                guard case .req(let p1, "state.publish", _) = try recv() else { throw OwoCtlError.invalidFrame("pub1") }
                try send(.resOk(id: p1, result: [:]))
                guard case .req(let p2, "state.publish", _) = try recv() else { throw OwoCtlError.invalidFrame("pub2") }
                try send(.resOk(id: p2, result: [:]))
                guard case .req(let sId, "events.subscribe", _) = try recv() else { throw OwoCtlError.invalidFrame("sub") }
                try send(.resOk(id: sId, result: try encodeToJSONObject(EventSubscribeResult(subscribed: ["hw.input.key", "config.changed", "owo.theme.changed"], hubEpoch: 1, seq: 1))))
                guard case .req(let wId, "state.watch", _) = try recv() else { throw OwoCtlError.invalidFrame("watch") }
                try send(.resOk(id: wId, result: try encodeToJSONObject(StateWatchResult(subscribed: true, snapshot: [], hubEpoch: 1, seq: 1))))
                guard case .req(let dId, "service.discover", _) = try recv() else { throw OwoCtlError.invalidFrame("disc") }
                try send(.resOk(id: dId, result: try encodeToJSONObject(ServiceDiscoverResult(products: []))))

                // Wait for the hold macro's service.call("buddy", "minigame_start").
                while true {
                    let env = try recv()
                    if case .req(let cId, "service.call", let params) = env {
                        let call = try decodeFromJSONObject(ServiceCallParams.self, from: params)
                        if call.serviceId == "buddy" && call.action == "minigame_start" {
                            try send(.resOk(id: cId, result: ["ok": .bool(true)]))
                            obs.markHoldTriggered()
                            holdFired.fulfill()
                            break
                        }
                    }
                }

                // Wait until test confirms post-hold idle, then push a socket request while daemon is in poll(-1).
                guard sendStatusGate.wait(timeout: .now() + .seconds(5)) == .success else {
                    throw OwoCtlError.timeout("timed out waiting for sendStatusGate")
                }
                try send(.req(id: 55, method: "service.call", params: [
                    "service_id": .string("macros"),
                    "action": .string("status"),
                    "arguments": .object([:]),
                ]))
                while true {
                    let env = try recv()
                    if case .resOk(55, _) = env {
                        statusReplied.fulfill()
                        break
                    }
                }

                // Keep socket open until test shuts down daemon via WakePipe (verifies shutdown wakes poll(-1)!).
                guard closeServerGate.wait(timeout: .now() + .seconds(5)) == .success else {
                    throw OwoCtlError.timeout("timed out waiting for closeServerGate")
                }
            } catch {
                serverBox.setErr(error)
            }
            serverDone.fulfill()
        }

        let holdBinding = MacroBinding(
            id: "hold-h1",
            key: "h1",
            gesture: .hold,
            action: .serviceCall(serviceId: "buddy", action: "minigame_start", arguments: [:])
        )

        let vaultDir = URL(fileURLWithPath: "\(baseDir)/vault", isDirectory: true)
        let vault = MacroVault(directoryURL: vaultDir)
        try vault.saveLKGConfig(MacroLKGConfig(
            chordWindowMs: 60,
            doubleTapWindowMs: 280,
            holdThresholdMs: 200,
            seizeWootingUwU: false,
            standaloneDirtyKeys: []
        ))
        try vault.saveBindings([holdBinding])

        DispatchQueue.global(qos: .userInitiated).async {
            let code = MacroDaemonRunner.run(
                socketPath: sockPath,
                once: false,
                hotkeySource: hotkey,
                vault: vault,
                distributedNotificationCenter: NotificationCenter(),
                appNotificationCenter: NotificationCenter(),
                wakeNotificationCenter: NotificationCenter(),
                runtimeBridge: bridge,
                shouldContinue: { obs.shouldRun() },
                onPollWait: { timeoutMs in obs.recordPoll(timeoutMs) }
            )
            XCTAssertEqual(code, 0)
            runnerDone.fulfill()
        }

        // 1. Daemon enters poll(-1) when idle and stays at 0 wakeups across 200 ms.
        wait(for: [enteredIdle], timeout: 3.0)
        let countAtIdleStart = obs.pollCount()
        usleep(200_000)
        XCTAssertEqual(
            obs.pollCount(),
            countAtIdleStart,
            "Idle daemon must incur 0 poll wakeups over 200 ms (no 15 ms polling), timeouts=\(obs.allTimeouts())"
        )

        // 2. Emit keyDown -> WakePipe wakes poll(-1) immediately -> finite deadline poll -> hold fires -> back to poll(-1).
        let nowMs = UptimeClock().nowMs()
        hotkey.emit(UnifiedInputEvent(source: .globalHotkey, key: "h1", modifiers: [], phase: .down, timestampMs: nowMs))
        wait(for: [enteredFiniteDeadline, holdFired, returnedToIdle], timeout: 3.0)

        // 3. Push socket RPC while blocked in poll(-1) -> wakes immediately and replies.
        sendStatusGate.signal()
        wait(for: [statusReplied], timeout: 2.0)

        // 4. Stop daemon while socket is STILL OPEN and daemon is blocked in poll(-1) -> requestWake() exits immediately!
        let stopStartNs = DispatchTime.now().uptimeNanoseconds
        obs.stop()
        bridge.requestWake()
        wait(for: [runnerDone], timeout: 1.5)
        let stopElapsedMs = (DispatchTime.now().uptimeNanoseconds - stopStartNs) / 1_000_000
        XCTAssertLessThan(stopElapsedMs, 500, "Shutdown via bridge.requestWake() must wake poll(-1) immediately")

        closeServerGate.signal()
        wait(for: [serverDone], timeout: 2.0)
        XCTAssertNil(serverBox.getErr(), "Mock owod error: \(String(describing: serverBox.getErr()))")
    }

    // MARK: - 4. Lazy MacrosStudioWindowHost instantiation

    @MainActor
    func testStudioWindowControllerIsLazilyInstantiatedOnlyOnFirstOpenOrToggle() throws {
        let clock = ManualClock(initialMs: 1_000)
        let sink = IdleWakeSpySink()
        let dispatcher = MacroDispatcher(clock: clock, baseBindings: [], sink: sink)
        let root = URL(fileURLWithPath: "/private/tmp/owo-lazy-win-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let vault = MacroVault(directoryURL: root)

        let vm = MacrosStudioViewModel(dispatcher: dispatcher, vault: vault)
        var buildCount = 0
        let host = MacrosStudioWindowHost { viewModel in
            buildCount += 1
            return MacrosStudioWindowController(
                viewModel: viewModel,
                isPanelVisible: { viewModel.isVisible },
                isAppActive: { true }
            )
        }

        // Attaching viewModel and calling closeWindow must NOT construct the window controller.
        host.attach(viewModel: vm)
        XCTAssertFalse(host.isWindowInstantiated)
        XCTAssertEqual(buildCount, 0)

        host.closeWindow()
        XCTAssertFalse(host.isWindowInstantiated)
        XCTAssertEqual(buildCount, 0)

        // First openWindow constructs the controller once and selects the requested tab.
        host.openWindow(tab: .keypad, activateApp: false)
        XCTAssertTrue(host.isWindowInstantiated)
        XCTAssertEqual(buildCount, 1)
        XCTAssertEqual(vm.selectedTab, .keypad)
        XCTAssertTrue(vm.isVisible)

        // Subsequent openWindow / toggleWindow reuse the same controller instance.
        host.openWindow(tab: .settings, activateApp: false)
        XCTAssertEqual(buildCount, 1)
        XCTAssertEqual(vm.selectedTab, .settings)

        host.toggleWindow(activateApp: false)
        XCTAssertEqual(buildCount, 1)
        XCTAssertFalse(vm.isVisible)

        host.toggleWindow(activateApp: false)
        XCTAssertEqual(buildCount, 1)
        XCTAssertTrue(vm.isVisible)

        host.closeWindow()
    }

    @MainActor
    func testStudioWindowHostFlushesPendingOpenAndToggleOnAttach() throws {
        let clock = ManualClock(initialMs: 1_000)
        let sink = IdleWakeSpySink()
        let dispatcher = MacroDispatcher(clock: clock, baseBindings: [], sink: sink)
        let root = URL(fileURLWithPath: "/private/tmp/owo-lazy-pending-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let vault = MacroVault(directoryURL: root)

        // Case A: openWindow before attach queues pending open and opens upon attach.
        let vm1 = MacrosStudioViewModel(dispatcher: dispatcher, vault: vault)
        var buildCount1 = 0
        let host1 = MacrosStudioWindowHost { viewModel in
            buildCount1 += 1
            return MacrosStudioWindowController(viewModel: viewModel)
        }
        host1.openWindow(tab: .settings, activateApp: false)
        XCTAssertFalse(host1.isWindowInstantiated)
        XCTAssertEqual(buildCount1, 0)

        host1.attach(viewModel: vm1, activatePendingOpen: false)
        XCTAssertTrue(host1.isWindowInstantiated)
        XCTAssertEqual(buildCount1, 1)
        XCTAssertEqual(vm1.selectedTab, .settings)
        XCTAssertTrue(vm1.isVisible)
        host1.closeWindow()

        // Case B: toggleWindow after attach lazily builds and opens.
        let vm2 = MacrosStudioViewModel(dispatcher: dispatcher, vault: vault)
        var buildCount2 = 0
        let host2 = MacrosStudioWindowHost { viewModel in
            buildCount2 += 1
            return MacrosStudioWindowController(viewModel: viewModel)
        }
        host2.attach(viewModel: vm2)
        XCTAssertFalse(host2.isWindowInstantiated)
        host2.toggleWindow(activateApp: false)
        XCTAssertTrue(host2.isWindowInstantiated)
        XCTAssertEqual(buildCount2, 1)
        XCTAssertTrue(vm2.isVisible)

        // Case C: toggleWindow off before attach clears stale pendingTab; re-attaching a new VM drops old controller.
        let host3 = MacrosStudioWindowHost { MacrosStudioWindowController(viewModel: $0) }
        host3.openWindow(tab: .settings, activateApp: false)
        host3.toggleWindow(activateApp: false) // cancels pendingOpen and clears pendingTab
        host3.toggleWindow(activateApp: false) // re-queues pendingOpen with nil tab
        let vm3 = MacrosStudioViewModel(dispatcher: dispatcher, vault: vault)
        host3.attach(viewModel: vm3, activatePendingOpen: false)
        XCTAssertTrue(host3.isWindowInstantiated)
        XCTAssertEqual(vm3.selectedTab, .macros, "Stale pendingTab must be cleared when pre-attach toggle cancels open")
        let vm4 = MacrosStudioViewModel(dispatcher: dispatcher, vault: vault)
        host3.attach(viewModel: vm4, activatePendingOpen: false)
        XCTAssertFalse(host3.isWindowInstantiated, "Re-attaching a different viewModel must release the old controller")
        host2.closeWindow()
        host3.closeWindow()
    }

    func testUnpausingTriggersPendingPermissionRetryImmediately() throws {
        let clock = ManualClock(initialMs: 1_000)
        let sink = IdleWakeSpySink()
        final class ToggleTrustExecutor: MacroActionExecutor, @unchecked Sendable {
            private let lock = NSLock()
            var allow = false
            var succeeded = 0
            func executeShellCommand(command: String, args: [String], cwd: String?, completion: @escaping @Sendable (Result<Int32, Error>) -> Void) { completion(.success(0)) }
            func executeClipboardText(text: String, autoPaste: Bool, completion: @escaping @Sendable (Result<Void, Error>) -> Void) { completion(.success(())) }
            func repostKeystroke(key: String, modifiers: [String], completion: @escaping @Sendable (Result<Void, Error>) -> Void) { completion(.success(())) }
            func executeKeystroke(key: String, modifiers: [String], completion: @escaping @Sendable (Result<Void, Error>) -> Void) {
                lock.lock()
                let ok = allow
                if ok { succeeded += 1 }
                lock.unlock()
                completion(ok ? .success(()) : .failure(GlobalHotkeyError.accessibilityPermissionDenied))
            }
            func setAllowed(_ value: Bool) { lock.lock(); allow = value; lock.unlock() }
            func isAllowed() -> Bool { lock.lock(); defer { lock.unlock() }; return allow }
            func successCount() -> Int { lock.lock(); defer { lock.unlock() }; return succeeded }
        }
        let executor = ToggleTrustExecutor()
        let binding = MacroBinding(
            id: "enter-key",
            key: "k1",
            gesture: .singleTap,
            action: .sendKeystroke(key: "return", modifiers: [])
        )
        let dispatcher = MacroDispatcher(clock: clock, baseBindings: [binding], sink: sink, actionExecutor: executor)
        dispatcher.trustStatusProvider = { (accessibility: executor.isAllowed(), inputMonitoring: true) }

        _ = try dispatcher.triggerBinding(id: "enter-key")
        XCTAssertEqual(dispatcher.pendingPermissionRetryCount, 1)

        // Pause, grant Accessibility while paused, then unpause -> must replay immediately.
        dispatcher.setPaused(true)
        executor.setAllowed(true)
        dispatcher.retryPendingPermissionActionsIfTrusted()
        XCTAssertEqual(dispatcher.pendingPermissionRetryCount, 1, "Must not replay while paused")

        dispatcher.setPaused(false)
        XCTAssertEqual(dispatcher.pendingPermissionRetryCount, 0)
        XCTAssertEqual(executor.successCount(), 1)
    }

    // MARK: - 5. DaemonInputLoop USER_INTERACTIVE QoS

    func testDaemonInputLoopRunsWorkerAtUserInteractiveQoS() {
        let hotkey = QoSObservingHotkeySource()
        let loop = DaemonInputLoop(
            hotkeySource: hotkey,
            hidSource: nil,
            distributedNotificationCenter: NotificationCenter(),
            appNotificationCenter: NotificationCenter(),
            onEvent: { _ in },
            onDevicesChanged: { _ in },
            onError: { _, _, _ in }
        )
        loop.start()
        defer { loop.stop() }

        let info = hotkey.observedThreadInfo()
        XCTAssertEqual(info.name, "owo-macros.input-runloop")
        XCTAssertEqual(info.qos, .userInteractive)
        XCTAssertEqual(info.pthreadQoS, QOS_CLASS_USER_INTERACTIVE)
    }
}
