import Darwin
import Foundation
import XCTest
@testable import OwoCtlSwift
@testable import OwoMacros

private final class SpyControlPlaneSink: ControlPlaneSink {
    let clientId: String?
    var emittedLogs: [LogEmitParams] = []
    var serviceCalls: [ServiceCallParams] = []

    init(clientId: String? = "cli_macros_test") {
        self.clientId = clientId
    }

    func emitObservationLog(_ params: LogEmitParams) throws {
        emittedLogs.append(params)
    }

    func invokeServiceCall(_ params: ServiceCallParams) throws -> [String: JSONValue] {
        serviceCalls.append(params)
        return ["ok": .bool(true)]
    }
}

private final class MockGlobalHotkeySource: GlobalHotkeySource, MacroAccessibilityProbe {
    var trusted: Bool
    private var handler: (@Sendable (UnifiedInputEvent) -> Void)?

    init(trusted: Bool = true) {
        self.trusted = trusted
    }

    func isAccessibilityTrusted() -> Bool { trusted }

    func start(handler: @escaping @Sendable (UnifiedInputEvent) -> Void) throws {
        guard trusted else {
            throw GlobalHotkeyError.accessibilityPermissionDenied
        }
        self.handler = handler
    }

    func stop() { handler = nil }

    func emit(_ event: UnifiedInputEvent) { handler?(event) }
}

private final class SpyProcessWatcher: ProcessExitWatcher {
    var watchedPids: [Int32] = []
    var unwatchedPids: [Int32] = []
    var shouldThrowOnWatch = false

    func watch(pid: Int32, onExit: @escaping @Sendable (Int32) -> Void) throws {
        if shouldThrowOnWatch {
            throw OwoCtlError.ioError(context: "spy watch", code: EPERM, message: "denied")
        }
        watchedPids.append(pid)
    }

    func unwatch(pid: Int32) {
        unwatchedPids.append(pid)
    }

    func stop() {}
}

/// Fast synchronous loopback transport responding to `hello` / `service.call` frames in memory
/// so the `< 150 us` p99 test benchmarks the real `OwoCtlClient` + `WireCodec` hot path.
private final class LoopbackCtlTransport: OwoCtlTransport {
    private var responseBuffer = Data()
    private(set) var callCount = 0
    private(set) var logCount = 0

    func readExact(count: Int) throws -> Data {
        guard responseBuffer.count >= count else {
            throw OwoCtlError.invalidFrame("loopback EOF")
        }
        let slice = responseBuffer.prefix(count)
        responseBuffer.removeFirst(count)
        return Data(slice)
    }

    func writeAll(_ data: Data) throws {
        let env = try WireCodec.decodeEnvelopeFrame(data)
        switch env {
        case .req(let id, "hello", _):
            let res = HelloResult(
                daemonVersion: "2.0.0",
                sessionId: "ses_0123456789abcdef",
                pingIntervalMs: 0,
                idleTimeoutMs: 45_000,
                clientId: "cli_bench_codec",
                hubEpoch: 1
            )
            responseBuffer.append(try WireCodec.encodeEnvelope(.resOk(id: id, result: try encodeToJSONObject(res))))
        case .req(let id, "service.call", _):
            callCount += 1
            responseBuffer.append(try WireCodec.encodeEnvelope(.resOk(id: id, result: ["ok": .bool(true)])))
        case .notify("log.emit", _, _, _):
            logCount += 1
        default:
            break
        }
    }

    func pollReadable(timeoutMs: Int32) throws -> Bool {
        guard timeoutMs >= 0 else {
            throw OwoCtlError.invalidParams("pollReadable timeoutMs must be >= 0")
        }
        return !responseBuffer.isEmpty
    }

    func close() {}
}

final class OwoMacrosTests: XCTestCase {
    // MARK: - Gesture Timing Exact Boundaries (`<= 60 ms` chord, `<= 280 ms` double-tap, `>= 600 ms` hold)

    func testThreeKeyChordBoundary60msHitAnd61msMiss() {
        let engineHit = GestureEngine()
        XCTAssertTrue(engineHit.process(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .down, timestampMs: 100)).isEmpty)
        XCTAssertTrue(engineHit.process(UnifiedInputEvent(source: .hardwareKey, key: "k2", phase: .down, timestampMs: 130)).isEmpty)
        let hitRes = engineHit.process(UnifiedInputEvent(source: .hardwareKey, key: "k3", phase: .down, timestampMs: 160))
        XCTAssertEqual(hitRes.count, 1)
        XCTAssertEqual(hitRes[0].kind, .chord(keys: ["k1", "k2", "k3"]))
        XCTAssertEqual(hitRes[0].latencyMs, 60)

        XCTAssertTrue(engineHit.process(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .up, timestampMs: 170)).isEmpty)
        XCTAssertTrue(engineHit.process(UnifiedInputEvent(source: .hardwareKey, key: "k2", phase: .up, timestampMs: 175)).isEmpty)
        XCTAssertTrue(engineHit.process(UnifiedInputEvent(source: .hardwareKey, key: "k3", phase: .up, timestampMs: 180)).isEmpty)
        XCTAssertTrue(engineHit.tick(nowMs: 600).isEmpty)

        let engineMiss = GestureEngine()
        XCTAssertTrue(engineMiss.process(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .down, timestampMs: 100)).isEmpty)
        XCTAssertTrue(engineMiss.process(UnifiedInputEvent(source: .hardwareKey, key: "k2", phase: .down, timestampMs: 130)).isEmpty)
        XCTAssertTrue(engineMiss.process(UnifiedInputEvent(source: .hardwareKey, key: "k3", phase: .down, timestampMs: 161)).isEmpty)
    }

    func testDoubleTapBoundary280msHit281msMissAndModifierMismatch() {
        let engineHit = GestureEngine()
        XCTAssertTrue(engineHit.process(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .down, timestampMs: 0)).isEmpty)
        XCTAssertTrue(engineHit.process(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .up, timestampMs: 10)).isEmpty)
        let hitRes = engineHit.process(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .down, timestampMs: 290))
        XCTAssertEqual(hitRes.count, 1)
        XCTAssertEqual(hitRes[0].kind, .doubleTap)
        XCTAssertTrue(engineHit.process(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .up, timestampMs: 300)).isEmpty)
        XCTAssertTrue(engineHit.tick(nowMs: 1_000).isEmpty)

        let engineMiss = GestureEngine()
        XCTAssertTrue(engineMiss.process(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .down, timestampMs: 0)).isEmpty)
        XCTAssertTrue(engineMiss.process(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .up, timestampMs: 10)).isEmpty)
        XCTAssertTrue(engineMiss.tick(nowMs: 290).isEmpty)
        let flushed = engineMiss.tick(nowMs: 291)
        XCTAssertEqual(flushed.count, 1)
        XCTAssertEqual(flushed[0].kind, .singleTap)

        // Modifier mismatch (`cmd+k` followed by plain `k` within 280 ms) MUST NOT emit .doubleTap.
        let engineMods = GestureEngine()
        XCTAssertTrue(engineMods.process(UnifiedInputEvent(source: .globalHotkey, key: "k", modifiers: ["cmd"], phase: .down, timestampMs: 0)).isEmpty)
        XCTAssertTrue(engineMods.process(UnifiedInputEvent(source: .globalHotkey, key: "k", modifiers: ["cmd"], phase: .up, timestampMs: 10)).isEmpty)
        let modMismatch = engineMods.process(UnifiedInputEvent(source: .globalHotkey, key: "k", modifiers: [], phase: .down, timestampMs: 50))
        XCTAssertEqual(modMismatch.count, 1)
        XCTAssertEqual(modMismatch[0].kind, .singleTap)
        XCTAssertEqual(modMismatch[0].modifiers, ["cmd"])

        // Non-monotonic timestamps must never crash with integer underflow.
        let engineNonMono = GestureEngine()
        _ = engineNonMono.process(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .down, timestampMs: 1_000))
        _ = engineNonMono.process(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .up, timestampMs: 500))
        let nonMonoRes = engineNonMono.process(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .down, timestampMs: 600))
        XCTAssertEqual(nonMonoRes.count, 1)
        XCTAssertEqual(nonMonoRes[0].kind, .doubleTap)
        XCTAssertEqual(nonMonoRes[0].latencyMs, 0)

        // ManualClock near UInt64.max saturates cleanly.
        let maxClock = ManualClock(initialMs: UInt64.max)
        XCTAssertEqual(maxClock.nowNs(), UInt64.max)
    }

    func testHoldBoundary599msNotYetAnd600msFires() {
        let engine = GestureEngine()
        XCTAssertTrue(engine.process(UnifiedInputEvent(source: .hardwareKey, key: "k2", phase: .down, timestampMs: 1_000)).isEmpty)
        XCTAssertTrue(engine.tick(nowMs: 1_599).isEmpty)
        let held = engine.tick(nowMs: 1_600)
        XCTAssertEqual(held.count, 1)
        XCTAssertEqual(held[0].kind, .hold)
        XCTAssertEqual(held[0].latencyMs, 600)

        XCTAssertTrue(engine.process(UnifiedInputEvent(source: .hardwareKey, key: "k2", phase: .up, timestampMs: 1_700)).isEmpty)
        XCTAssertTrue(engine.tick(nowMs: 2_500).isEmpty)
    }

    // MARK: - Per-Key Capability Mask Filtering

    func testPerKeyCapabilityMaskFiltering() {
        let engine = GestureEngine(
            defaultCapabilityMask: .allGestures,
            keyCapabilities: [
                "disabled_key": .none,
                "tap_only": [.singleTap],
                "hold_only": [.hold],
                "no_chord": [.singleTap, .doubleTap, .hold],
            ]
        )

        XCTAssertTrue(engine.process(UnifiedInputEvent(source: .hardwareKey, key: "disabled_key", phase: .down, timestampMs: 0)).isEmpty)
        XCTAssertTrue(engine.process(UnifiedInputEvent(source: .hardwareKey, key: "disabled_key", phase: .up, timestampMs: 10)).isEmpty)
        XCTAssertTrue(engine.tick(nowMs: 1_000).isEmpty)

        XCTAssertTrue(engine.process(UnifiedInputEvent(source: .hardwareKey, key: "tap_only", phase: .down, timestampMs: 1_000)).isEmpty)
        XCTAssertTrue(engine.tick(nowMs: 1_700).isEmpty)
        let tapImmediate = engine.process(UnifiedInputEvent(source: .hardwareKey, key: "tap_only", phase: .up, timestampMs: 1_710))
        XCTAssertEqual(tapImmediate.count, 1)
        XCTAssertEqual(tapImmediate[0].kind, .singleTap)

        XCTAssertTrue(engine.process(UnifiedInputEvent(source: .hardwareKey, key: "hold_only", phase: .down, timestampMs: 2_000)).isEmpty)
        XCTAssertTrue(engine.process(UnifiedInputEvent(source: .hardwareKey, key: "hold_only", phase: .up, timestampMs: 2_100)).isEmpty)
        XCTAssertTrue(engine.tick(nowMs: 2_500).isEmpty)

        XCTAssertTrue(engine.process(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .down, timestampMs: 3_000)).isEmpty)
        XCTAssertTrue(engine.process(UnifiedInputEvent(source: .hardwareKey, key: "k2", phase: .down, timestampMs: 3_010)).isEmpty)
        XCTAssertTrue(engine.process(UnifiedInputEvent(source: .hardwareKey, key: "no_chord", phase: .down, timestampMs: 3_020)).isEmpty)
    }

    // MARK: - Unified Convergence (`hw.input.key`, `CGEventTap`, `macros.inject`)

    func testUnifiedInputConvergenceAndFailClosedCGEventTap() throws {
        let untrustedTap = CGEventTapHotkeySource(trustChecker: { false })
        XCTAssertThrowsError(try untrustedTap.start { _ in }) { err in
            XCTAssertEqual(err as? GlobalHotkeyError, .accessibilityPermissionDenied)
        }

        let clock = ManualClock(initialMs: 100)
        let sink = SpyControlPlaneSink(clientId: "cli_unified")
        let engine = GestureEngine(keyCapabilities: [
            "k1": [.singleTap],
            "hk_m": [.singleTap],
            "k2": [.singleTap],
        ])
        let dispatcher = MacroDispatcher(
            clock: clock,
            gestureEngine: engine,
            baseBindings: [
                MacroBinding(id: "b-hw", key: "k1", gesture: .singleTap, action: .observeOnly(label: "hw")),
                MacroBinding(id: "b-hk", key: "hk_m", modifiers: ["cmd"], gesture: .singleTap, action: .observeOnly(label: "hk")),
                MacroBinding(id: "b-inj", key: "k2", gesture: .singleTap, action: .serviceCall(serviceId: "buddy", action: "animate", arguments: ["animation": .string("wave")])),
            ],
            sink: sink
        )

        _ = try dispatcher.handleHwInputKeyEvent(EventEmitParams(
            topic: "hw.input.key",
            sourceService: "hw",
            payload: ["key_id": .string("k1"), "pressed": .bool(true)]
        ))
        clock.advance(ms: 15)
        let hwOut = try dispatcher.handleHwInputKeyEvent(EventEmitParams(
            topic: "hw.input.key",
            sourceService: "hw",
            payload: ["key_id": .string("k1"), "pressed": .bool(false)]
        ))
        XCTAssertEqual(hwOut.count, 1)
        XCTAssertEqual(hwOut[0].gesture.source, .hardwareKey)
        XCTAssertEqual(hwOut[0].bindingId, "b-hw")

        // Thread-safe MacroDispatcher invoked directly from @Sendable hotkey callback.
        let mockTap = MockGlobalHotkeySource(trusted: true)
        final class OutcomesBox: @unchecked Sendable {
            private let lock = NSLock()
            var items: [DispatchOutcome] = []
            func append(_ list: [DispatchOutcome]) { lock.lock(); items.append(contentsOf: list); lock.unlock() }
        }
        let box = OutcomesBox()
        try mockTap.start { ev in
            if let res = try? dispatcher.handleGlobalHotkey(ev) {
                box.append(res)
            }
        }
        mockTap.emit(UnifiedInputEvent(source: .globalHotkey, key: "hk_m", modifiers: ["cmd"], phase: .down, timestampMs: clock.nowMs()))
        clock.advance(ms: 10)
        mockTap.emit(UnifiedInputEvent(source: .globalHotkey, key: "hk_m", modifiers: ["cmd"], phase: .up, timestampMs: clock.nowMs()))
        mockTap.stop()
        XCTAssertEqual(box.items.count, 1)
        XCTAssertEqual(box.items[0].gesture.source, .globalHotkey)
        XCTAssertEqual(box.items[0].bindingId, "b-hk")

        let injOut = try dispatcher.handleInjectBatch(InjectBatchParams(events: [
            .hardwareKey(keyId: "k2", pressed: true),
            .advanceMs(ms: 10),
            .hardwareKey(keyId: "k2", pressed: false),
        ]))
        XCTAssertEqual(injOut.count, 1)
        XCTAssertEqual(injOut[0].gesture.source, .injected)
        XCTAssertEqual(injOut[0].bindingId, "b-inj")
        XCTAssertTrue(injOut[0].controlCallDispatched)
        XCTAssertTrue(injOut[0].observationEmitted)

        XCTAssertEqual(sink.serviceCalls.count, 1)
        XCTAssertEqual(sink.emittedLogs.count, 3)
        XCTAssertTrue(sink.emittedLogs.allSatisfy { $0.message == "macro.fired" })
        // Verify log.emit ts_ms is Unix epoch ms (> 1_700_000_000_000), not monotonic uptime ms.
        XCTAssertGreaterThan(sink.emittedLogs[0].tsMs ?? 0, 1_700_000_000_000)
    }

    // MARK: - StateTable macro_layers[] (0 ms Down Lag, TTL, PID Rotation, Rollback & Real kqueue EVFILT_PROC)

    func testStateTableMacroLayerZeroDownLagMixedBindingsAndExternalTimestampSafety() throws {
        let clock = UptimeClock()
        let sink = SpyControlPlaneSink()
        let layers = MacroLayerManager(clock: clock)
        let dispatcher = MacroDispatcher(clock: clock, layerManager: layers, sink: sink)

        let layerSpec = MacroLayerSpec(
            layerId: "buddy.minigame",
            whenState: MacroLayerTrigger(serviceId: "buddy", key: "minigame", summaryState: .working),
            ttlMs: 5_000,
            priority: 10
        )
        // Layer with BOTH a 0 ms .keyDown binding (k1) AND a .hold binding (k2).
        try layers.registerLayer(RegisteredMacroLayer(
            spec: layerSpec,
            bindings: [
                MacroBinding(id: "mg-k1", key: "k1", gesture: .keyDown, action: .serviceCall(serviceId: "buddy", action: "minigame_input", arguments: ["key": .string("k1")])),
                MacroBinding(id: "mg-k2-hold", key: "k2", gesture: .hold, action: .serviceCall(serviceId: "buddy", action: "minigame_quit", arguments: [:])),
            ],
            zeroDownLag: true
        ))

        try layers.applyStateDelta(StateDeltaParams(
            serviceId: "buddy",
            key: "minigame",
            removed: false,
            summaryState: .working,
            payload: ["game": .string("flappy")],
            updatedAtUnixMs: 1_700_000_000_000
        ))
        XCTAssertEqual(layers.topActiveLayer()?.layerId, "buddy.minigame")

        // External Unix-epoch `ts_ms` on hw.input.key MUST NOT expire the UptimeClock TTL layer!
        let outcomes = try dispatcher.handleHwInputKeyEvent(EventEmitParams(
            topic: "hw.input.key",
            sourceService: "hw",
            payload: ["key_id": .string("k1"), "pressed": .bool(true), "ts_ms": .int(1_700_000_000_000)]
        ))
        XCTAssertEqual(outcomes.count, 1)
        XCTAssertEqual(outcomes[0].layerId, "buddy.minigame")
        XCTAssertEqual(outcomes[0].gesture.kind, .keyDown)
        XCTAssertEqual(outcomes[0].gesture.latencyMs, 0)
        XCTAssertEqual(layers.topActiveLayer()?.layerId, "buddy.minigame")

        // `.keyHold` via macros.inject works even on production UptimeClock AND isn't hijacked by zeroDownLag!
        let holdOutcomes = try dispatcher.handleInjectBatch(InjectBatchParams(events: [
            .keyHold(key: "k2", modifiers: [], durationMs: 600)
        ]))
        XCTAssertEqual(holdOutcomes.count, 1)
        XCTAssertEqual(holdOutcomes[0].bindingId, "mg-k2-hold")
        XCTAssertEqual(holdOutcomes[0].gesture.kind, .hold)
    }

    func testLayerPidRotationUnwatchRollbackAndInvalidPayloadPid() throws {
        let clock = ManualClock(initialMs: 1_000)
        let spyWatcher = SpyProcessWatcher()
        let layers = MacroLayerManager(clock: clock, processWatcher: spyWatcher)

        let spec = MacroLayerSpec(
            layerId: "app.layer",
            whenState: MacroLayerTrigger(serviceId: "app", key: "active", summaryState: .working),
            ttlMs: 5_000,
            priority: 3
        )
        try layers.registerLayer(RegisteredMacroLayer(spec: spec, ownerPid: 1001, zeroDownLag: true))

        // Payload owner_pid <= 0 must not shadow def.ownerPid (1001).
        try layers.applyStateDelta(StateDeltaParams(
            serviceId: "app", key: "active", removed: false, summaryState: .working,
            payload: ["owner_pid": .int(0)], updatedAtUnixMs: 1_000
        ))
        XCTAssertEqual(spyWatcher.watchedPids, [1001])

        // Renewing with a rotated owner_pid (2002) watches 2002 and unwatches 1001.
        try layers.applyStateDelta(StateDeltaParams(
            serviceId: "app", key: "active", removed: false, summaryState: .working,
            payload: ["owner_pid": .int(2002)], updatedAtUnixMs: 1_100
        ))
        XCTAssertEqual(spyWatcher.watchedPids, [1001, 2002])
        XCTAssertEqual(spyWatcher.unwatchedPids, [1001])

        // TTL expiry pops layer and unwatches 2002.
        clock.advance(ms: 5_000)
        XCTAssertNil(layers.topActiveLayer())
        XCTAssertEqual(spyWatcher.unwatchedPids, [1001, 2002])

        // If watch() throws, layer activation rolls back cleanly so no unguarded layer stays active.
        spyWatcher.shouldThrowOnWatch = true
        XCTAssertThrowsError(try layers.applyStateDelta(StateDeltaParams(
            serviceId: "app", key: "active", removed: false, summaryState: .working,
            payload: ["owner_pid": .int(3003)], updatedAtUnixMs: 6_200
        )))
        XCTAssertNil(layers.topActiveLayer())
    }

    func testRealKqueueEvfiltProcAutoPopsMacroLayerAndDeallocatesCleanly() throws {
        // 1. Verify rapid create/drop of KqueueProcessWatcher never triggers SIGPIPE or leaks (no retain cycle).
        for _ in 0..<20 {
            weak var weakWatcher: KqueueProcessWatcher?
            do {
                let tempWatcher = try KqueueProcessWatcher()
                weakWatcher = tempWatcher
                XCTAssertNotNil(weakWatcher)
            }
            XCTAssertNil(weakWatcher, "KqueueProcessWatcher must deallocate cleanly without manual stop()")
        }

        // 2. Real EVFILT_PROC NOTE_EXIT auto-pop on subprocess termination (with defer cleanup).
        let watcher = try KqueueProcessWatcher()
        defer { watcher.stop() }

        let clock = ManualClock(initialMs: 100)
        let layers = MacroLayerManager(clock: clock, processWatcher: watcher)

        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/sleep")
        proc.arguments = ["10"]
        try proc.run()
        defer {
            if proc.isRunning {
                proc.terminate()
                proc.waitUntilExit()
            }
        }
        let childPid = proc.processIdentifier
        XCTAssertGreaterThan(childPid, 0)

        let spec = MacroLayerSpec(
            layerId: "synth.perform",
            whenState: MacroLayerTrigger(serviceId: "synth", key: "mode", summaryState: .working),
            ttlMs: 60_000,
            priority: 5
        )
        try layers.registerLayer(RegisteredMacroLayer(spec: spec, ownerPid: childPid, zeroDownLag: true))
        try layers.applyStateDelta(StateDeltaParams(
            serviceId: "synth",
            key: "mode",
            removed: false,
            summaryState: .working,
            payload: ["owner_pid": .int(Int64(childPid))],
            updatedAtUnixMs: 100
        ))
        XCTAssertEqual(layers.topActiveLayer()?.layerId, "synth.perform")

        proc.terminate()
        proc.waitUntilExit()

        let deadline = Date().addingTimeInterval(2.0)
        while layers.topActiveLayer() != nil && Date() < deadline {
            Thread.sleep(forTimeInterval: 0.01)
        }
        XCTAssertNil(layers.topActiveLayer(), "EVFILT_PROC must auto-pop macro layer when owner PID exits")

        // 3. Re-entrant stop() from inside ESRCH callback must not deadlock.
        let esrchWatcher = try KqueueProcessWatcher()
        let esrchFired = expectation(description: "ESRCH callback invoked for already-exited pid")
        try esrchWatcher.watch(pid: childPid) { _ in
            esrchWatcher.stop()
            esrchFired.fulfill()
        }
        wait(for: [esrchFired], timeout: 2.0)
    }

    // MARK: - Loop Guardrails, Forwarded Call Stack & AbilityManifest Schema Validity

    func testSelfLogSuppressionRecursionGuardrailsAndForwardedCallStack() throws {
        let clock = ManualClock(initialMs: 500)
        let sink = SpyControlPlaneSink(clientId: "cli_macros_42")
        let engine = GestureEngine(keyCapabilities: ["k1": [.singleTap]])
        let dispatcher = MacroDispatcher(
            clock: clock,
            gestureEngine: engine,
            baseBindings: [
                MacroBinding(
                    id: "call-buddy",
                    key: "k1",
                    gesture: .singleTap,
                    action: .serviceCall(serviceId: "buddy", action: "animate", arguments: [:])
                )
            ],
            sink: sink
        )

        // Guardrail #2: Self-log suppression.
        let ownServiceLog = LogRecord(
            seq: 1, tsMs: 500, tsMonoNs: 1, level: .info, service: "macros",
            kind: .event, message: "macro.fired", payload: .object([:])
        )
        XCTAssertFalse(dispatcher.observeLogRecord(ownServiceLog))

        let ownOriginLog = LogRecord(
            seq: 2, tsMs: 501, tsMonoNs: 2, level: .info, service: "other",
            kind: .event, message: "macro.fired", payload: .object(["origin_client_id": .string("cli_macros_42")])
        )
        XCTAssertFalse(dispatcher.observeLogRecord(ownOriginLog))

        let externalLog = LogRecord(
            seq: 3, tsMs: 502, tsMonoNs: 3, level: .info, service: "buddy",
            kind: .event, message: "buddy.cheered", payload: .object(["origin_client_id": .string("cli_buddy")])
        )
        XCTAssertTrue(dispatcher.observeLogRecord(externalLog))
        XCTAssertEqual(dispatcher.suppressedSelfLogCount, 2)
        XCTAssertEqual(dispatcher.observedExternalLogCount, 1)
        XCTAssertTrue(sink.serviceCalls.isEmpty)

        // Guardrail #3: Unbound key wildcard returns nil.
        _ = try dispatcher.processInput(UnifiedInputEvent(source: .hardwareKey, key: "k9", phase: .down, timestampMs: 600))
        let unboundOut = try dispatcher.processInput(UnifiedInputEvent(source: .hardwareKey, key: "k9", phase: .up, timestampMs: 610))
        XCTAssertTrue(unboundOut.allSatisfy { !$0.controlCallDispatched && !$0.observationEmitted })

        // Guardrail #4a: reaction_depth > 0 fails closed.
        XCTAssertThrowsError(try dispatcher.processInput(
            UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .down, timestampMs: 700),
            reactionDepth: 1
        )) { err in
            guard case OwoCtlError.cycleDetected = err else { return XCTFail("Expected cycleDetected, got \(err)") }
        }

        // Guardrail #4b: owod-forwarded callStack ending in "macros" (`["mux", "macros"]`) calling "buddy" MUST succeed!
        let forwardedOut = try dispatcher.handleInjectBatch(
            InjectBatchParams(events: [.hardwareKey(keyId: "k1", pressed: true), .hardwareKey(keyId: "k1", pressed: false)]),
            callStack: ["mux", "macros"]
        )
        XCTAssertEqual(forwardedOut.count, 1)
        XCTAssertTrue(forwardedOut[0].controlCallDispatched)
        XCTAssertEqual(sink.serviceCalls.last?.callStack, ["mux", "macros"])

        // Guardrail #4c: cycle (`["buddy", "macros"]` calling `"buddy"`) MUST fail closed with cycleDetected!
        _ = try dispatcher.processInput(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .down, timestampMs: 900))
        XCTAssertThrowsError(try dispatcher.processInput(
            UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .up, timestampMs: 910),
            callStack: ["buddy", "macros"]
        )) { err in
            guard case OwoCtlError.cycleDetected = err else { return XCTFail("Expected cycleDetected, got \(err)") }
        }

        // Verify defaultAbilityManifest() schemas have explicit `properties` matching every `required` key.
        let manifest = MacroDispatcher.defaultAbilityManifest()
        try manifest.validate()
        for cmd in manifest.commands {
            let inProps = cmd.inputSchema["properties"]?.objectValue
            XCTAssertNotNil(inProps, "\(cmd.name) input_schema must define properties")
            if let reqs = cmd.inputSchema["required"]?.arrayValue {
                for req in reqs {
                    XCTAssertNotNil(inProps?[req.stringValue ?? ""], "\(cmd.name) input_schema missing required property")
                }
            }
            let outProps = cmd.outputSchema["properties"]?.objectValue
            XCTAssertNotNil(outProps, "\(cmd.name) output_schema must define properties")
            if let reqs = cmd.outputSchema["required"]?.arrayValue {
                for req in reqs {
                    XCTAssertNotNil(outProps?[req.stringValue ?? ""], "\(cmd.name) output_schema missing required property")
                }
            }
        }
    }

    // MARK: - `< 150 us` p99 Control Dispatch Benchmark (Through Real OwoCtlClient + WireCodec)

    func testControlDispatchLatencyUnder150MicrosecondsP99ThroughWireCodec() throws {
        let loopback = LoopbackCtlTransport()
        let peerToken = try AuditToken(words: [0, 501, 20, 501, 20, 4242, 0, 1])
        let peer = VerifiedPeer(euid: 501, egid: 20, pid: 4242, pidversion: 1, auditToken: peerToken)
        let client = OwoCtlClient(transport: loopback, peer: peer)
        _ = try client.handshake(HelloParams(
            role: .product,
            client: ClientIdentity(serviceId: "macros", version: "2.0.0", pid: 4242, instanceId: "bench"),
            features: []
        ))

        let clock = UptimeClock()
        let sink = OwoCtlControlPlaneSink(client: client)
        let layers = MacroLayerManager(clock: clock)
        let dispatcher = MacroDispatcher(clock: clock, layerManager: layers, sink: sink)

        try layers.registerLayer(RegisteredMacroLayer(
            spec: MacroLayerSpec(
                layerId: "buddy.minigame",
                whenState: MacroLayerTrigger(serviceId: "buddy", key: "minigame", summaryState: .working),
                ttlMs: 60_000,
                priority: 10
            ),
            bindings: [
                MacroBinding(
                    id: "fast-k1",
                    key: "k1",
                    gesture: .keyDown,
                    action: .serviceCall(serviceId: "buddy", action: "minigame_input", arguments: ["key": .string("k1")])
                )
            ],
            zeroDownLag: true
        ))
        try layers.applyStateDelta(StateDeltaParams(
            serviceId: "buddy",
            key: "minigame",
            removed: false,
            summaryState: .working,
            payload: [:],
            updatedAtUnixMs: clock.nowMs()
        ))

        // Warm up JSON encoder/decoder paths.
        for _ in 0..<50 {
            let now = clock.nowMs()
            _ = try dispatcher.processInput(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .down, timestampMs: now))
            _ = try dispatcher.processInput(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .up, timestampMs: now))
        }

        var samplesNs: [UInt64] = []
        samplesNs.reserveCapacity(500)
        for _ in 0..<500 {
            let now = clock.nowMs()
            let outcomes = try dispatcher.processInput(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .down, timestampMs: now))
            _ = try dispatcher.processInput(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .up, timestampMs: now))
            XCTAssertEqual(outcomes.count, 1)
            XCTAssertTrue(outcomes[0].controlCallDispatched)
            samplesNs.append(outcomes[0].dispatchLatencyNs)
        }

        samplesNs.sort()
        let p99Index = Int(Double(samplesNs.count - 1) * 0.99)
        let p99Ns = samplesNs[p99Index]
        XCTAssertEqual(loopback.callCount, 550)
        XCTAssertEqual(loopback.logCount, 550)
        #if DEBUG
        // Unoptimized debug builds on shared CI VMs incur -Onone ARC overhead; strict < 150 us p99 is enforced in release builds.
        XCTAssertLessThan(p99Ns, 5_000_000, "Debug control dispatch p99 through WireCodec (\(p99Ns) ns) exceeded 5 ms sanity bound")
        #else
        XCTAssertLessThan(p99Ns, 150_000, "Release control dispatch p99 through WireCodec (\(p99Ns) ns) exceeded 150 us budget")
        #endif
    }

    func testMacrosInjectKeyTapAndLayerPriority() throws {
        let clock = ManualClock(initialMs: 100)
        let sink = SpyControlPlaneSink(clientId: "cli_inject_full")
        let layers = MacroLayerManager(clock: clock)
        let dispatcher = MacroDispatcher(
            clock: clock,
            layerManager: layers,
            baseBindings: [
                MacroBinding(id: "dt-k", key: "k", modifiers: ["cmd"], gesture: .doubleTap, action: .observeOnly(label: "dt")),
                MacroBinding(id: "hold-esc", key: "esc", gesture: .hold, action: .serviceCall(serviceId: "mux", action: "close", arguments: [:])),
            ],
            sink: sink
        )

        let out = try dispatcher.handleInjectBatch(InjectBatchParams(events: [
            .keyTap(key: "k", modifiers: ["cmd"], count: 2),
            .keyHold(key: "esc", modifiers: [], durationMs: 600),
        ]))
        XCTAssertEqual(out.map(\.bindingId), ["dt-k", "hold-esc"])
        XCTAssertEqual(out[0].gesture.kind, .doubleTap)
        XCTAssertEqual(out[1].gesture.kind, .hold)

        try layers.registerLayer(RegisteredMacroLayer(
            spec: MacroLayerSpec(
                layerId: "low.layer",
                whenState: MacroLayerTrigger(serviceId: "app", key: "mode", equals: .object(["active": .bool(true)])),
                ttlMs: 10_000,
                priority: 1
            ),
            zeroDownLag: true
        ))
        try layers.registerLayer(RegisteredMacroLayer(
            spec: MacroLayerSpec(
                layerId: "high.layer",
                whenState: MacroLayerTrigger(serviceId: "app", key: "mode", equals: .object(["active": .bool(true)])),
                ttlMs: 10_000,
                priority: 9
            ),
            zeroDownLag: true
        ))
        try layers.applyStateDelta(StateDeltaParams(
            serviceId: "app", key: "mode", removed: false,
            payload: ["active": .bool(true)], updatedAtUnixMs: clock.nowMs()
        ))
        XCTAssertEqual(layers.topActiveLayer()?.layerId, "high.layer")

        try layers.applyStateDelta(StateDeltaParams(
            serviceId: "app", key: "mode", removed: true,
            payload: nil, updatedAtUnixMs: clock.nowMs()
        ))
        XCTAssertTrue(layers.activeLayers().isEmpty)
    }

    func testMacrosInjectMixedBatchWithUnsupportedEventFailsClosedWithZeroMutations() throws {
        let clock = ManualClock(initialMs: 100)
        let sink = SpyControlPlaneSink(clientId: "cli_inject_atomic")
        let layers = MacroLayerManager(clock: clock)
        let dispatcher = MacroDispatcher(
            clock: clock,
            layerManager: layers,
            baseBindings: [
                MacroBinding(id: "tap-k", key: "k", modifiers: ["cmd"], gesture: .singleTap, action: .serviceCall(serviceId: "mux", action: "close", arguments: [:])),
            ],
            sink: sink
        )

        // Mixed batch ending in a non-Macros InjectEvent must fail BEFORE executing event 0.
        XCTAssertThrowsError(try dispatcher.handleInjectBatch(InjectBatchParams(
            surface: "macros",
            events: [
                .keyTap(key: "k", modifiers: ["cmd"], count: 1),
                .advanceMs(ms: 400),
                .pointerClick(x: 10, y: 20, button: "left", count: 1, targetId: nil),
            ]
        ))) { err in
            guard case OwoCtlError.invalidParams = err else {
                return XCTFail("Expected invalidParams, got \(err)")
            }
        }
        XCTAssertEqual(clock.nowMs(), 100, "rejected mixed batch must not advance clock")
        XCTAssertTrue(sink.serviceCalls.isEmpty, "rejected mixed batch must fire zero service calls")

        // Foreign surface must also fail atomically with zero mutations.
        XCTAssertThrowsError(try dispatcher.handleInjectBatch(InjectBatchParams(
            surface: "speak",
            events: [.keyTap(key: "k", modifiers: ["cmd"], count: 1)]
        ))) { err in
            guard case OwoCtlError.invalidParams = err else {
                return XCTFail("Expected invalidParams on foreign surface, got \(err)")
            }
        }
        XCTAssertEqual(clock.nowMs(), 100)
        XCTAssertTrue(sink.serviceCalls.isEmpty)
    }

    func testEndToEndMacroDispatcherOverRealUnixSocket() throws {
        let baseDir = "/tmp/owo-e2e-macros-\(UUID().uuidString.prefix(8))"
        let sockPath = "\(baseDir)/owod.sock"
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        final class CaptureBox: @unchecked Sendable {
            private let lock = NSLock()
            var callAction: String?
            var logMsg: String?
            var err: Error?
            func set(call: String?, log: String?, err: Error?) {
                lock.lock()
                if let call { callAction = call }
                if let log { logMsg = log }
                if let err { self.err = err }
                lock.unlock()
            }
            func get() -> (String?, String?, Error?) {
                lock.lock()
                defer { lock.unlock() }
                return (callAction, logMsg, err)
            }
        }

        let box = CaptureBox()
        let done = expectation(description: "e2e mock owod finished")

        DispatchQueue.global(qos: .userInitiated).async {
            do {
                let conn = try listener.acceptVerified(timeoutMs: 3_000)
                defer { conn.close() }
                func recv() throws -> WireEnvelope {
                    let hdr = try conn.readExact(count: FRAME_HEADER_LEN)
                    let len = try WireCodec.validateJsonFrameHeader(WireCodec.readHeaderWord(hdr))
                    return try WireCodec.decodePayload(try conn.readExact(count: len))
                }
                guard case .req(let hId, "hello", _) = try recv() else {
                    throw OwoCtlError.invalidFrame("missing hello")
                }
                let hRes = HelloResult(
                    daemonVersion: "2.0.0", sessionId: "ses_1111222233334444",
                    pingIntervalMs: 0, idleTimeoutMs: 45_000,
                    clientId: "cli_e2e_macros", hubEpoch: 1
                )
                try conn.writeAll(try WireCodec.encodeEnvelope(.resOk(id: hId, result: try encodeToJSONObject(hRes))))

                guard case .req(let cId, "service.call", let cParams) = try recv() else {
                    throw OwoCtlError.invalidFrame("missing service.call")
                }
                box.set(call: cParams["action"]?.stringValue, log: nil, err: nil)
                try conn.writeAll(try WireCodec.encodeEnvelope(.resOk(id: cId, result: ["ok": .bool(true)])))

                guard case .notify("log.emit", _, _, let lParams) = try recv() else {
                    throw OwoCtlError.invalidFrame("missing log.emit")
                }
                box.set(call: nil, log: lParams["message"]?.stringValue, err: nil)
            } catch {
                box.set(call: nil, log: nil, err: error)
            }
            done.fulfill()
        }

        let client = try OwoCtlClient.connect(path: sockPath, timeoutMs: 3_000)
        defer { client.close() }
        _ = try client.handshake(HelloParams(
            role: .product,
            client: ClientIdentity(serviceId: "macros", version: "2.0.0", pid: UInt32(Darwin.getpid()), instanceId: "e2e"),
            features: []
        ))

        let clock = ManualClock(initialMs: 10)
        let sink = OwoCtlControlPlaneSink(client: client)
        let dispatcher = MacroDispatcher(
            clock: clock,
            gestureEngine: GestureEngine(keyCapabilities: ["k1": [.singleTap]]),
            baseBindings: [
                MacroBinding(
                    id: "e2e-k1",
                    key: "k1",
                    gesture: .singleTap,
                    action: .serviceCall(serviceId: "buddy", action: "minigame_start", arguments: [:])
                )
            ],
            sink: sink
        )

        _ = try dispatcher.handleHwInputKeyEvent(EventEmitParams(
            topic: "hw.input.key", sourceService: "hw",
            payload: ["key_id": .string("k1"), "pressed": .bool(true)]
        ))
        clock.advance(ms: 15)
        let outcomes = try dispatcher.handleHwInputKeyEvent(EventEmitParams(
            topic: "hw.input.key", sourceService: "hw",
            payload: ["key_id": .string("k1"), "pressed": .bool(false)]
        ))
        XCTAssertEqual(outcomes.count, 1)
        XCTAssertTrue(outcomes[0].controlCallDispatched)
        XCTAssertTrue(outcomes[0].observationEmitted)

        wait(for: [done], timeout: 5.0)
        let (action, logMsg, err) = box.get()
        XCTAssertNil(err)
        XCTAssertEqual(action, "minigame_start")
        XCTAssertEqual(logMsg, "macro.fired")
    }

    func testOwoMacrosdCliBootsWithComponentSocketArgs() throws {
        let baseDir = "/tmp/owo-cli-boot-\(UUID().uuidString.prefix(8))"
        let sockPath = "\(baseDir)/owod.sock"
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        let done = expectation(description: "mock owod handled owo-macrosd boot handshake")
        final class ErrBox: @unchecked Sendable {
            private let lock = NSLock()
            var err: Error?
            func set(_ e: Error) { lock.lock(); err = e; lock.unlock() }
            func get() -> Error? { lock.lock(); defer { lock.unlock() }; return err }
        }
        let errBox = ErrBox()

        DispatchQueue.global(qos: .userInitiated).async {
            do {
                let conn = try listener.acceptVerified(timeoutMs: 3_000)
                defer { conn.close() }
                func recv() throws -> WireEnvelope {
                    let hdr = try conn.readExact(count: FRAME_HEADER_LEN)
                    let len = try WireCodec.validateJsonFrameHeader(WireCodec.readHeaderWord(hdr))
                    return try WireCodec.decodePayload(try conn.readExact(count: len))
                }
                guard case .req(let hId, "hello", _) = try recv() else {
                    throw OwoCtlError.invalidFrame("expected hello")
                }
                let hRes = HelloResult(
                    daemonVersion: "2.0.0", sessionId: "ses_aaaa1111bbbb2222",
                    pingIntervalMs: 0, idleTimeoutMs: 45_000, clientId: "cli_boot", hubEpoch: 1
                )
                try conn.writeAll(try WireCodec.encodeEnvelope(.resOk(id: hId, result: try encodeToJSONObject(hRes))))

                guard case .req(let rId, "service.register", _) = try recv() else {
                    throw OwoCtlError.invalidFrame("expected service.register")
                }
                let rRes = RegisterResult(registered: true, serviceId: "macros", registryRev: 1)
                try conn.writeAll(try WireCodec.encodeEnvelope(.resOk(id: rId, result: try encodeToJSONObject(rRes))))

                guard case .req(let publishId, "state.publish", let stateParams) = try recv(),
                      stateParams["key"] == .string("macros.paused"),
                      stateParams["payload"]?.objectValue?["paused"] == .bool(false) else {
                    throw OwoCtlError.invalidFrame("expected initial pause state")
                }
                try conn.writeAll(try WireCodec.encodeEnvelope(.resOk(id: publishId, result: [:])))
                guard case .req(let permPubId, "state.publish", let permParams) = try recv(),
                      permParams["key"] == .string("permissions"),
                      permParams["payload"]?.objectValue?["schema_version"] == .int(1) else {
                    throw OwoCtlError.invalidFrame("expected initial permissions state")
                }
                try conn.writeAll(try WireCodec.encodeEnvelope(.resOk(id: permPubId, result: [:])))
                guard case .req(let sId, "events.subscribe", _) = try recv() else {
                    throw OwoCtlError.invalidFrame("expected events.subscribe")
                }
                let sRes = EventSubscribeResult(subscribed: ["hw.input.key", "config.changed"], hubEpoch: 1, seq: 1)
                try conn.writeAll(try WireCodec.encodeEnvelope(.resOk(id: sId, result: try encodeToJSONObject(sRes))))

                guard case .req(let wId, "state.watch", _) = try recv() else {
                    throw OwoCtlError.invalidFrame("expected state.watch")
                }
                let wRes = StateWatchResult(subscribed: true, snapshot: [], hubEpoch: 1, seq: 1)
                try conn.writeAll(try WireCodec.encodeEnvelope(.resOk(id: wId, result: try encodeToJSONObject(wRes))))

                guard case .req(let dId, "service.discover", _) = try recv() else {
                    throw OwoCtlError.invalidFrame("expected service.discover")
                }
                let dRes = ServiceDiscoverResult(products: [])
                try conn.writeAll(try WireCodec.encodeEnvelope(.resOk(id: dId, result: try encodeToJSONObject(dRes))))
            } catch {
                errBox.set(error)
            }
            done.fulfill()
        }

        let packageRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let bundleDirBin = Bundle(for: type(of: self)).bundleURL
            .deletingLastPathComponent()
            .appendingPathComponent("owo-macrosd")
        let debugBin = packageRoot.appendingPathComponent(".build/debug/owo-macrosd")
        let binURL = FileManager.default.isExecutableFile(atPath: bundleDirBin.path) ? bundleDirBin : debugBin
        guard FileManager.default.isExecutableFile(atPath: binURL.path) else {
            return XCTFail("Expected compiled owo-macrosd binary at \(binURL.path)")
        }

        let proc = Process()
        proc.executableURL = binURL
        proc.arguments = ["--socket", sockPath, "--once"]
        var env = ProcessInfo.processInfo.environment
        env["OWO_HOME"] = baseDir
        proc.environment = env
        let outPipe = Pipe()
        proc.standardOutput = outPipe
        try proc.run()
        proc.waitUntilExit()

        wait(for: [done], timeout: 5.0)
        XCTAssertNil(errBox.get())
        XCTAssertEqual(proc.terminationStatus, 0)
        let stdout = String(decoding: outPipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
        XCTAssertTrue(stdout.contains("\"registered\":true"), "Expected registered JSON, got: \(stdout)")
    }

    // MARK: - Default Hardware K1/K2/K3 Bindings, 0 ms Minigame Layer & Error Isolation

    func testDefaultHardwareBindingsAndMinigameZeroDownLagLayer() throws {
        let clock = ManualClock(initialMs: 1_000)
        let sink = SpyControlPlaneSink(clientId: "cli_default_hw")
        let layers = MacroLayerManager(clock: clock)
        for layer in MacroDispatcher.defaultRegisteredLayers() {
            try layers.registerLayer(layer)
        }
        let dispatcher = MacroDispatcher(
            clock: clock,
            layerManager: layers,
            baseBindings: MacroDispatcher.defaultBaseBindings(),
            sink: sink
        )

        func hwPress(_ key: String, pressed: Bool) throws -> [DispatchOutcome] {
            try dispatcher.handleHwInputKeyEvent(EventEmitParams(
                topic: HwInputKeyParser.topicName,
                sourceService: "hw",
                payload: ["key_id": .string(key), "pressed": .bool(pressed)]
            ))
        }

        // K1 single-tap -> speak.dictation_toggle
        _ = try hwPress("k1", pressed: true)
        clock.advance(ms: 15)
        _ = try hwPress("k1", pressed: false)
        clock.advance(ms: 281)
        let k1Tap = try dispatcher.tick()
        XCTAssertEqual(k1Tap.count, 1)
        XCTAssertEqual(sink.serviceCalls.last?.serviceId, "speak")
        XCTAssertEqual(sink.serviceCalls.last?.action, "dictation_toggle")
        XCTAssertEqual(sink.serviceCalls.last?.arguments, [:])

        // K1 double-tap -> speak.dictation_cancel
        clock.advance(ms: 100)
        _ = try hwPress("k1", pressed: true)
        clock.advance(ms: 10)
        _ = try hwPress("k1", pressed: false)
        clock.advance(ms: 80)
        let k1Dbl = try hwPress("k1", pressed: true)
        _ = try hwPress("k1", pressed: false)
        XCTAssertEqual(k1Dbl.count, 1)
        XCTAssertEqual(sink.serviceCalls.last?.serviceId, "speak")
        XCTAssertEqual(sink.serviceCalls.last?.action, "dictation_cancel")

        // K2 single-tap -> mux.inject Cmd+ArrowDown session hop
        clock.advance(ms: 100)
        _ = try hwPress("k2", pressed: true)
        clock.advance(ms: 10)
        _ = try hwPress("k2", pressed: false)
        clock.advance(ms: 281)
        let k2Tap = try dispatcher.tick()
        XCTAssertEqual(k2Tap.count, 1)
        XCTAssertEqual(sink.serviceCalls.last?.serviceId, "mux")
        XCTAssertEqual(sink.serviceCalls.last?.action, "inject")
        XCTAssertEqual(sink.serviceCalls.last?.arguments, [
            "surface": .string("mux"),
            "events": .array([
                .object([
                    "kind": .string("key_tap"),
                    "key": .string("ArrowDown"),
                    "modifiers": .array([.string("cmd")]),
                    "count": .int(1),
                ])
            ]),
        ])

        // K2 double-tap -> buddy.minigame_start(crabby-jump)
        clock.advance(ms: 100)
        _ = try hwPress("k2", pressed: true)
        clock.advance(ms: 10)
        _ = try hwPress("k2", pressed: false)
        clock.advance(ms: 80)
        let k2Dbl = try hwPress("k2", pressed: true)
        _ = try hwPress("k2", pressed: false)
        XCTAssertEqual(k2Dbl.count, 1)
        XCTAssertEqual(sink.serviceCalls.last?.serviceId, "buddy")
        XCTAssertEqual(sink.serviceCalls.last?.action, "minigame_start")
        XCTAssertEqual(sink.serviceCalls.last?.arguments, ["game_id": .string("crabby-jump")])

        // K2 hold (600 ms) -> buddy.minigame_start(crabby-jump)
        clock.advance(ms: 100)
        _ = try hwPress("k2", pressed: true)
        clock.advance(ms: 600)
        let k2Hold = try dispatcher.tick()
        _ = try hwPress("k2", pressed: false)
        XCTAssertEqual(k2Hold.count, 1)
        XCTAssertEqual(k2Hold[0].gesture.kind, .hold)
        XCTAssertEqual(sink.serviceCalls.last?.serviceId, "buddy")
        XCTAssertEqual(sink.serviceCalls.last?.action, "minigame_start")
        XCTAssertEqual(sink.serviceCalls.last?.arguments, ["game_id": .string("crabby-jump")])

        // K3 single-tap -> buddy.care(pet)
        clock.advance(ms: 100)
        _ = try hwPress("k3", pressed: true)
        clock.advance(ms: 10)
        _ = try hwPress("k3", pressed: false)
        clock.advance(ms: 281)
        let k3Tap = try dispatcher.tick()
        XCTAssertEqual(k3Tap.count, 1)
        XCTAssertEqual(sink.serviceCalls.last?.serviceId, "buddy")
        XCTAssertEqual(sink.serviceCalls.last?.action, "care")
        XCTAssertEqual(sink.serviceCalls.last?.arguments, ["action": .string("pet")])

        // K3 double-tap -> buddy.care(feed)
        clock.advance(ms: 100)
        _ = try hwPress("k3", pressed: true)
        clock.advance(ms: 10)
        _ = try hwPress("k3", pressed: false)
        clock.advance(ms: 80)
        let k3Dbl = try hwPress("k3", pressed: true)
        _ = try hwPress("k3", pressed: false)
        XCTAssertEqual(k3Dbl.count, 1)
        XCTAssertEqual(sink.serviceCalls.last?.serviceId, "buddy")
        XCTAssertEqual(sink.serviceCalls.last?.action, "care")
        XCTAssertEqual(sink.serviceCalls.last?.arguments, ["action": .string("feed")])

        // K1+K2+K3 chord (<= 60 ms) -> buddy.minigame_start(crabby-jump)
        clock.advance(ms: 100)
        _ = try hwPress("k1", pressed: true)
        clock.advance(ms: 20)
        _ = try hwPress("k2", pressed: true)
        clock.advance(ms: 20)
        let chordOut = try hwPress("k3", pressed: true)
        _ = try hwPress("k1", pressed: false)
        _ = try hwPress("k2", pressed: false)
        _ = try hwPress("k3", pressed: false)
        XCTAssertEqual(chordOut.count, 1)
        XCTAssertEqual(chordOut[0].gesture.kind, .chord(keys: ["k1", "k2", "k3"]))
        XCTAssertEqual(sink.serviceCalls.last?.serviceId, "buddy")
        XCTAssertEqual(sink.serviceCalls.last?.action, "minigame_start")
        XCTAssertEqual(sink.serviceCalls.last?.arguments, ["game_id": .string("crabby-jump")])

        // Activate "minigame" layer via StateEntry snapshot (buddy.minigame == working)
        clock.advance(ms: 100)
        try layers.applyStateEntry(StateEntry(
            serviceId: "buddy",
            key: "buddy.minigame",
            summaryState: .working,
            payload: ["game_id": .string("crabby-jump")],
            updatedAtUnixMs: 1_700_000_000_000
        ))
        XCTAssertEqual(layers.topActiveLayer()?.layerId, "minigame")
        XCTAssertEqual(layers.topActiveLayer()?.priority, 2)
        XCTAssertTrue(layers.topActiveLayer()?.zeroDownLag == true)

        // K1 keyDown -> 0 ms jump
        let mgJump = try hwPress("k1", pressed: true)
        XCTAssertEqual(mgJump.count, 1)
        XCTAssertEqual(mgJump[0].layerId, "minigame")
        XCTAssertEqual(mgJump[0].gesture.kind, .keyDown)
        XCTAssertEqual(mgJump[0].gesture.latencyMs, 0)
        XCTAssertEqual(sink.serviceCalls.last?.serviceId, "buddy")
        XCTAssertEqual(sink.serviceCalls.last?.action, "minigame_input")
        XCTAssertEqual(sink.serviceCalls.last?.arguments, ["input": .string("jump")])
        XCTAssertTrue(try hwPress("k1", pressed: false).isEmpty)

        // K2 keyDown -> 0 ms action
        let mgAction = try hwPress("k2", pressed: true)
        XCTAssertEqual(mgAction.count, 1)
        XCTAssertEqual(mgAction[0].gesture.kind, .keyDown)
        XCTAssertEqual(mgAction[0].gesture.latencyMs, 0)
        XCTAssertEqual(sink.serviceCalls.last?.serviceId, "buddy")
        XCTAssertEqual(sink.serviceCalls.last?.action, "minigame_input")
        XCTAssertEqual(sink.serviceCalls.last?.arguments, ["input": .string("action")])
        XCTAssertTrue(try hwPress("k2", pressed: false).isEmpty)

        // K3 keyDown -> 0 ms minigame_stop
        let mgStop = try hwPress("k3", pressed: true)
        XCTAssertEqual(mgStop.count, 1)
        XCTAssertEqual(mgStop[0].gesture.kind, .keyDown)
        XCTAssertEqual(mgStop[0].gesture.latencyMs, 0)
        XCTAssertEqual(sink.serviceCalls.last?.serviceId, "buddy")
        XCTAssertEqual(sink.serviceCalls.last?.action, "minigame_stop")
        XCTAssertEqual(sink.serviceCalls.last?.arguments, [:])
        XCTAssertTrue(try hwPress("k3", pressed: false).isEmpty)

        // Deactivating buddy.minigame pops layer and restores base bindings
        try layers.applyStateDelta(StateDeltaParams(
            serviceId: "buddy",
            key: "buddy.minigame",
            removed: false,
            summaryState: .idle,
            payload: [:],
            updatedAtUnixMs: 1_700_000_001_000
        ))
        XCTAssertTrue(layers.activeLayers().isEmpty)

        clock.advance(ms: 50)
        _ = try hwPress("k3", pressed: true)
        clock.advance(ms: 10)
        _ = try hwPress("k3", pressed: false)
        clock.advance(ms: 281)
        let restored = try dispatcher.tick()
        XCTAssertEqual(restored.count, 1)
        XCTAssertNil(restored[0].layerId)
        XCTAssertEqual(sink.serviceCalls.last?.action, "care")
        XCTAssertEqual(sink.serviceCalls.last?.arguments, ["action": .string("pet")])
    }

    func testPerGestureErrorIsolationContinuesWhenOptionalServiceOffline() throws {
        final class SelectiveFailingSink: ControlPlaneSink {
            let clientId: String? = "cli_isolated"
            var succeededCalls: [ServiceCallParams] = []
            var logs: [LogEmitParams] = []

            func emitObservationLog(_ params: LogEmitParams) throws {
                logs.append(params)
            }

            func invokeServiceCall(_ params: ServiceCallParams) throws -> [String: JSONValue] {
                if params.serviceId == "speak" {
                    throw OwoCtlError.remoteError(ErrorObject(code: .unavailable, message: "speak service offline"))
                }
                succeededCalls.append(params)
                return ["ok": .bool(true)]
            }
        }

        final class ErrorCollector: @unchecked Sendable {
            private let lock = NSLock()
            var recorded: [(String, String)] = []
            func append(bindingId: String, message: String) {
                lock.lock()
                recorded.append((bindingId, message))
                lock.unlock()
            }
            func snapshot() -> [(String, String)] {
                lock.lock()
                defer { lock.unlock() }
                return recorded
            }
        }

        let clock = ManualClock(initialMs: 100)
        let sink = SelectiveFailingSink()
        let errors = ErrorCollector()
        let dispatcher = MacroDispatcher(
            clock: clock,
            baseBindings: MacroDispatcher.defaultBaseBindings(),
            sink: sink,
            onDispatchError: { binding, err in
                errors.append(bindingId: binding.id, message: "\(err)")
            }
        )

        // Tap K1 (offline speak) and K3 (online buddy) back-to-back so both flush in one tick().
        _ = try dispatcher.handleHwInputKeyEvent(EventEmitParams(
            topic: HwInputKeyParser.topicName, sourceService: "hw",
            payload: ["key_id": .string("k1"), "pressed": .bool(true)]
        ))
        clock.advance(ms: 10)
        _ = try dispatcher.handleHwInputKeyEvent(EventEmitParams(
            topic: HwInputKeyParser.topicName, sourceService: "hw",
            payload: ["key_id": .string("k1"), "pressed": .bool(false)]
        ))
        clock.advance(ms: 5)
        _ = try dispatcher.handleHwInputKeyEvent(EventEmitParams(
            topic: HwInputKeyParser.topicName, sourceService: "hw",
            payload: ["key_id": .string("k3"), "pressed": .bool(true)]
        ))
        clock.advance(ms: 10)
        _ = try dispatcher.handleHwInputKeyEvent(EventEmitParams(
            topic: HwInputKeyParser.topicName, sourceService: "hw",
            payload: ["key_id": .string("k3"), "pressed": .bool(false)]
        ))

        clock.advance(ms: 300)
        let outcomes = try dispatcher.tick()
        XCTAssertEqual(outcomes.count, 2)
        XCTAssertEqual(outcomes[0].gesture.key, "k1")
        XCTAssertFalse(outcomes[0].controlCallDispatched)
        XCTAssertFalse(outcomes[0].observationEmitted)

        XCTAssertEqual(outcomes[1].gesture.key, "k3")
        XCTAssertTrue(outcomes[1].controlCallDispatched)
        XCTAssertTrue(outcomes[1].observationEmitted)

        XCTAssertEqual(sink.succeededCalls.count, 1)
        XCTAssertEqual(sink.succeededCalls[0].serviceId, "buddy")
        XCTAssertEqual(sink.succeededCalls[0].action, "care")
        XCTAssertEqual(sink.succeededCalls[0].arguments, ["action": .string("pet")])

        let recordedErrors = errors.snapshot()
        XCTAssertEqual(recordedErrors.count, 1)
        XCTAssertTrue(recordedErrors[0].1.contains("speak service offline"))
    }

    func testOwoMacrosdLiveLoop15msPollTickAndMinigameLayerOverUnixSocket() throws {
        let baseDir = "/tmp/owo-cli-live-\(UUID().uuidString.prefix(8))"
        let sockPath = "\(baseDir)/owod.sock"
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        final class LiveResults: @unchecked Sendable {
            private let lock = NSLock()
            var calls: [(String, String, [String: JSONValue])] = []
            var k1LatencyMs: Double = 0
            var minigameLatencyMs: Double = 0
            var err: Error?

            func recordCall(_ svc: String, _ act: String, _ args: [String: JSONValue]) {
                lock.lock(); calls.append((svc, act, args)); lock.unlock()
            }
            func setLatencies(k1: Double, mg: Double) {
                lock.lock(); k1LatencyMs = k1; minigameLatencyMs = mg; lock.unlock()
            }
            func setErr(_ e: Error) { lock.lock(); err = e; lock.unlock() }
            func snapshot() -> ([(String, String, [String: JSONValue])], Double, Double, Error?) {
                lock.lock(); defer { lock.unlock() }
                return (calls, k1LatencyMs, minigameLatencyMs, err)
            }
        }

        let results = LiveResults()
        let done = expectation(description: "live owo-macrosd handled K1 offline, K3 pet, and 0ms minigame jump")

        DispatchQueue.global(qos: .userInitiated).async {
            do {
                let conn = try listener.acceptVerified(timeoutMs: 3_000)
                defer { conn.close() }

                func recv() throws -> WireEnvelope {
                    let hdr = try conn.readExact(count: FRAME_HEADER_LEN)
                    let len = try WireCodec.validateJsonFrameHeader(WireCodec.readHeaderWord(hdr))
                    return try WireCodec.decodePayload(try conn.readExact(count: len))
                }
                func send(_ env: WireEnvelope) throws {
                    try conn.writeAll(try WireCodec.encodeEnvelope(env))
                }
                func recvNextServiceCall() throws -> (UInt64, String, String, [String: JSONValue]) {
                    while true {
                        switch try recv() {
                        case .req(let id, "service.call", let params):
                            let call = try decodeFromJSONObject(ServiceCallParams.self, from: params)
                            return (id, call.serviceId, call.action, call.arguments)
                        case .notify("log.emit", _, _, _), .pong:
                            continue
                        default:
                            continue
                        }
                    }
                }

                guard case .req(let hId, "hello", _) = try recv() else { throw OwoCtlError.invalidFrame("hello") }
                try send(.resOk(id: hId, result: try encodeToJSONObject(HelloResult(
                    daemonVersion: "2.0.0", sessionId: "ses_1111222233334444",
                    pingIntervalMs: 0, idleTimeoutMs: 45_000, clientId: "cli_live", hubEpoch: 1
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
                guard case .req(let cfgPubId, "state.publish", let cfgPubParams) = try recv(),
                      cfgPubParams["key"] == .string("macros.applied_config") else {
                    throw OwoCtlError.invalidFrame("expected initial macros.applied_config")
                }
                try send(.resOk(id: cfgPubId, result: [:]))

                func emitHwKey(_ key: String, pressed: Bool, seq: UInt64) throws {
                    try send(.notify(method: "event.emit", seq: seq, tsMs: 1_700_000_000_000, params: [
                        "topic": .string("hw.input.key"),
                        "source_service": .string("hw"),
                        "payload": .object(["key_id": .string(key), "pressed": .bool(pressed)]),
                    ]))
                }

                // 1. Tap K1: must fire speak.dictation_toggle via 15 ms tick loop well under 1,000 ms (not 2,000 ms SO_RCVTIMEO).
                let k1Start = Date()
                try emitHwKey("k1", pressed: true, seq: 2)
                try emitHwKey("k1", pressed: false, seq: 3)
                let (c1Id, c1Svc, c1Act, c1Args) = try recvNextServiceCall()
                let k1ElapsedMs = Date().timeIntervalSince(k1Start) * 1_000
                results.recordCall(c1Svc, c1Act, c1Args)
                // Simulate offline speak service to prove error isolation + stderr logging.
                try send(.resErr(id: c1Id, error: ErrorObject(code: .unavailable, message: "speak offline")))

                // 2. Tap K3 immediately after: must still fire buddy.care(pet).
                try emitHwKey("k3", pressed: true, seq: 4)
                try emitHwKey("k3", pressed: false, seq: 5)
                let (c2Id, c2Svc, c2Act, c2Args) = try recvNextServiceCall()
                results.recordCall(c2Svc, c2Act, c2Args)
                try send(.resOk(id: c2Id, result: ["ok": .bool(true)]))

                // 3. Push buddy.minigame == working state.delta, then K1 down -> 0 ms jump!
                try send(.notify(method: "state.delta", seq: 6, tsMs: 1_700_000_000_500, params: [
                    "service_id": .string("buddy"),
                    "key": .string("buddy.minigame"),
                    "removed": .bool(false),
                    "summary_state": .string("working"),
                    "payload": .object(["game_id": .string("crabby-jump")]),
                    "updated_at_unix_ms": .int(1_700_000_000_500),
                ]))
                let mgStart = Date()
                try emitHwKey("k1", pressed: true, seq: 7)
                let (c3Id, c3Svc, c3Act, c3Args) = try recvNextServiceCall()
                let mgElapsedMs = Date().timeIntervalSince(mgStart) * 1_000
                results.recordCall(c3Svc, c3Act, c3Args)
                try send(.resOk(id: c3Id, result: ["ok": .bool(true)]))

                results.setLatencies(k1: k1ElapsedMs, mg: mgElapsedMs)
            } catch {
                results.setErr(error)
            }
            done.fulfill()
        }

        let packageRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let bundleDirBin = Bundle(for: type(of: self)).bundleURL
            .deletingLastPathComponent()
            .appendingPathComponent("owo-macrosd")
        let debugBin = packageRoot.appendingPathComponent(".build/debug/owo-macrosd")
        let binURL = FileManager.default.isExecutableFile(atPath: bundleDirBin.path) ? bundleDirBin : debugBin
        guard FileManager.default.isExecutableFile(atPath: binURL.path) else {
            return XCTFail("Expected compiled owo-macrosd binary at \(binURL.path)")
        }

        let proc = Process()
        proc.executableURL = binURL
        proc.arguments = ["--socket", sockPath]
        var env = ProcessInfo.processInfo.environment
        env["OWO_HOME"] = baseDir
        proc.environment = env
        let errPipe = Pipe()
        proc.standardError = errPipe
        try proc.run()
        defer {
            if proc.isRunning {
                proc.terminate()
                proc.waitUntilExit()
            }
        }

        wait(for: [done], timeout: 5.0)
        proc.waitUntilExit()

        let (calls, k1Ms, mgMs, err) = results.snapshot()
        let stderr = String(decoding: errPipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
        XCTAssertNil(err, "Mock owod error: \(String(describing: err)); daemon stderr: \(stderr)")
        guard calls.count == 3 else {
            return XCTFail("Expected 3 service.call RPCs, got \(calls.count); stderr: \(stderr)")
        }
        XCTAssertEqual(calls[0].0, "speak")
        XCTAssertEqual(calls[0].1, "dictation_toggle")
        XCTAssertEqual(calls[1].0, "buddy")
        XCTAssertEqual(calls[1].1, "care")
        XCTAssertEqual(calls[1].2, ["action": .string("pet")])
        XCTAssertEqual(calls[2].0, "buddy")
        XCTAssertEqual(calls[2].1, "minigame_input")
        XCTAssertEqual(calls[2].2, ["input": .string("jump")])
        XCTAssertLessThan(k1Ms, 1_000, "K1 single-tap took \(k1Ms) ms (expected ~295 ms, not 2,000 ms SO_RCVTIMEO)")
        XCTAssertLessThan(mgMs, 250, "Minigame K1 keyDown jump took \(mgMs) ms (expected 0 ms down-lag)")

        XCTAssertTrue(stderr.contains("dispatch_error"), "Expected offline speak RPC error logged to stderr, got: \(stderr)")
        XCTAssertTrue(stderr.contains("speak offline"), "Expected speak error message in stderr, got: \(stderr)")
    }

    // MARK: - Live Daemon Runner: Dynamic service.discover, config.changed & CGEventTap CFRunLoop

    func testDaemonRunnerDiscoversDynamicMacroLayersAndRefreshesOnConfigChanged() throws {
        final class NoOpHotkeySource: GlobalHotkeySource, MacroAccessibilityProbe, @unchecked Sendable {
            func isAccessibilityTrusted() -> Bool { true }
            func start(handler: @escaping @Sendable (UnifiedInputEvent) -> Void) throws {}
            func stop() {}
        }

        final class ServerState: @unchecked Sendable {
            private let lock = NSLock()
            var subscribedTopics: [String] = []
            var discoverCount: Int = 0
            var initialLayers: [String] = []
            var refreshedLayers: [String] = []
            var baseKeyCall: (String, String)?
            var err: Error?

            func setTopics(_ topics: [String]) { lock.lock(); subscribedTopics = topics; lock.unlock() }
            func incDiscover() -> Int { lock.lock(); defer { lock.unlock() }; discoverCount += 1; return discoverCount }
            func setInitialLayers(_ layers: [String]) { lock.lock(); initialLayers = layers; lock.unlock() }
            func setRefreshedLayers(_ layers: [String]) { lock.lock(); refreshedLayers = layers; lock.unlock() }
            func setBaseKeyCall(_ svc: String, _ act: String) { lock.lock(); baseKeyCall = (svc, act); lock.unlock() }
            func setErr(_ e: Error) { lock.lock(); err = e; lock.unlock() }
            func snapshot() -> ([String], Int, [String], [String], (String, String)?, Error?) {
                lock.lock(); defer { lock.unlock() }
                return (subscribedTopics, discoverCount, initialLayers, refreshedLayers, baseKeyCall, err)
            }
        }

        final class ErrorCollector: @unchecked Sendable {
            private let lock = NSLock()
            var events: [String] = []
            func append(_ ev: String) { lock.lock(); events.append(ev); lock.unlock() }
            func snapshot() -> [String] { lock.lock(); defer { lock.unlock() }; return events }
        }

        let baseDir = "/tmp/owo-dyn-layers-\(UUID().uuidString.prefix(8))"
        let sockPath = "\(baseDir)/owod.sock"
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        let state = ServerState()
        let errorEvents = ErrorCollector()
        let serverDone = expectation(description: "mock owod verified service.discover + config.changed refresh")
        let myPid = UInt32(Darwin.getpid())

        DispatchQueue.global(qos: .userInitiated).async {
            do {
                let conn = try listener.acceptVerified(timeoutMs: 3_000)
                defer { conn.close() }

                func recv() throws -> WireEnvelope {
                    let hdr = try conn.readExact(count: FRAME_HEADER_LEN)
                    let len = try WireCodec.validateJsonFrameHeader(WireCodec.readHeaderWord(hdr))
                    return try WireCodec.decodePayload(try conn.readExact(count: len))
                }
                func send(_ env: WireEnvelope) throws {
                    try conn.writeAll(try WireCodec.encodeEnvelope(env))
                }
                func listLayers(reqId: UInt64) throws -> [String] {
                    try send(.req(id: reqId, method: "service.call", params: [
                        "service_id": .string("macros"),
                        "action": .string("list_layers"),
                        "arguments": .object([:]),
                    ]))
                    while true {
                        switch try recv() {
                        case .resOk(let id, let result) where id == reqId:
                            return result["layers"]?.arrayValue?.compactMap { $0.stringValue } ?? []
                        case .notify("log.emit", _, _, _), .pong:
                            continue
                        case .req(let dId, "service.discover", _):
                            _ = state.incDiscover()
                            try send(.resOk(id: dId, result: try encodeToJSONObject(ServiceDiscoverResult(products: []))))
                        case .req(let sPubId, "state.publish", let sPubParams)
                            where sPubParams["key"] == .string("macros.applied_config"):
                            try send(.resOk(id: sPubId, result: [:]))
                        case let other:
                            throw OwoCtlError.invalidFrame("unexpected frame while awaiting list_layers: \(other)")
                        }
                    }
                }

                guard case .req(let hId, "hello", _) = try recv() else { throw OwoCtlError.invalidFrame("hello") }
                try send(.resOk(id: hId, result: try encodeToJSONObject(HelloResult(
                    daemonVersion: "2.0.0", sessionId: "ses_aaaa000011112222",
                    pingIntervalMs: 0, idleTimeoutMs: 45_000, clientId: "cli_dyn", hubEpoch: 1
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
                guard case .req(let sId, "events.subscribe", let subParams) = try recv() else { throw OwoCtlError.invalidFrame("events.subscribe") }
                let topics = subParams["topics"]?.arrayValue?.compactMap { $0.stringValue } ?? []
                state.setTopics(topics)
                try send(.resOk(id: sId, result: try encodeToJSONObject(EventSubscribeResult(subscribed: topics, hubEpoch: 1, seq: 1))))

                guard case .req(let wId, "state.watch", _) = try recv() else { throw OwoCtlError.invalidFrame("watch") }
                try send(.resOk(id: wId, result: try encodeToJSONObject(StateWatchResult(subscribed: true, snapshot: [], hubEpoch: 1, seq: 1))))

                guard case .req(let d1Id, "service.discover", _) = try recv() else { throw OwoCtlError.invalidFrame("discover 1") }
                _ = state.incDiscover()
                let djSpec = MacroLayerSpec(
                    layerId: "dj_deck",
                    whenState: MacroLayerTrigger(serviceId: "dj", key: "dj.deck", summaryState: .working),
                    ttlMs: 60_000,
                    priority: 5
                )
                let offlineSpec = MacroLayerSpec(
                    layerId: "offline_layer",
                    whenState: MacroLayerTrigger(serviceId: "offline-svc", key: "offline.mode", summaryState: .working),
                    ttlMs: 60_000,
                    priority: 9
                )
                try send(.resOk(id: d1Id, result: try encodeToJSONObject(ServiceDiscoverResult(products: [
                    ProductAbilitiesRecord(
                        serviceId: "dj",
                        version: "1.0.0",
                        online: true,
                        pid: myPid,
                        capabilities: ["state"],
                        abilities: AbilityManifest(macroLayers: [djSpec])
                    ),
                    ProductAbilitiesRecord(
                        serviceId: "offline-svc",
                        version: "1.0.0",
                        online: false,
                        pid: nil,
                        capabilities: ["state"],
                        abilities: AbilityManifest(macroLayers: [offlineSpec])
                    ),
                ]))))

                // Activate third-party discovered layer via state.delta (and confirm offline product stays ignored).
                try send(.notify(method: "state.delta", seq: 2, tsMs: 1_700_000_001_000, params: [
                    "service_id": .string("dj"),
                    "key": .string("dj.deck"),
                    "removed": .bool(false),
                    "summary_state": .string("working"),
                    "payload": .object([:]),
                    "updated_at_unix_ms": .int(1_700_000_001_000),
                ]))
                try send(.notify(method: "state.delta", seq: 3, tsMs: 1_700_000_001_010, params: [
                    "service_id": .string("offline-svc"),
                    "key": .string("offline.mode"),
                    "removed": .bool(false),
                    "summary_state": .string("working"),
                    "payload": .object([:]),
                    "updated_at_unix_ms": .int(1_700_000_001_010),
                ]))
                state.setInitialLayers(try listLayers(reqId: 2))

                // Active bindingless third-party layer MUST NOT break base K3 tap gesture (zeroDownLag == false).
                try send(.notify(method: "event.emit", seq: 4, tsMs: 1_700_000_001_020, params: [
                    "topic": .string("hw.input.key"),
                    "source_service": .string("hw"),
                    "payload": .object(["key_id": .string("k3"), "pressed": .bool(true)]),
                ]))
                try send(.notify(method: "event.emit", seq: 5, tsMs: 1_700_000_001_040, params: [
                    "topic": .string("hw.input.key"),
                    "source_service": .string("hw"),
                    "payload": .object(["key_id": .string("k3"), "pressed": .bool(false)]),
                ]))
                while true {
                    if case .req(let cId, "service.call", let params) = try recv() {
                        let call = try decodeFromJSONObject(ServiceCallParams.self, from: params)
                        state.setBaseKeyCall(call.serviceId, call.action)
                        try send(.resOk(id: cId, result: ["ok": .bool(true)]))
                        break
                    }
                }

                // Self-originated config.changed echo MUST be suppressed (no service.discover sent).
                try send(.notify(method: "event.emit", seq: 6, tsMs: 1_700_000_001_100, params: [
                    "topic": .string("config.changed"),
                    "source_service": .string("owod"),
                    "payload": .object([
                        "config_rev": .int(2),
                        "changed_keys": .array([.string("macros.layers")]),
                        "origin_client_id": .string("cli_dyn"),
                    ]),
                ]))
                _ = try listLayers(reqId: 4)

                // Pre-populate synth.pad state BEFORE config.changed so cachedState replay activates it on discovery.
                try send(.notify(method: "state.delta", seq: 7, tsMs: 1_700_000_001_150, params: [
                    "service_id": .string("synth"),
                    "key": .string("synth.pad"),
                    "removed": .bool(false),
                    "summary_state": .string("working"),
                    "payload": .object([:]),
                    "updated_at_unix_ms": .int(1_700_000_001_150),
                ]))

                // External config.changed MUST trigger re-discovery without dropping default layers.
                try send(.notify(method: "event.emit", seq: 8, tsMs: 1_700_000_001_200, params: [
                    "topic": .string("config.changed"),
                    "source_service": .string("owod"),
                    "payload": .object([
                        "config_rev": .int(3),
                        "changed_keys": .array([.string("plugins.enabled")]),
                        "origin_client_id": .string("cli_other"),
                    ]),
                ]))
                while true {
                    switch try recv() {
                    case .req(let d2Id, "service.discover", _):
                        _ = state.incDiscover()
                        let synthSpec = MacroLayerSpec(
                            layerId: "synth_pad",
                            whenState: MacroLayerTrigger(serviceId: "synth", key: "synth.pad", summaryState: .working),
                            ttlMs: 60_000,
                            priority: 6
                        )
                        try send(.resOk(id: d2Id, result: try encodeToJSONObject(ServiceDiscoverResult(products: [
                            ProductAbilitiesRecord(
                                serviceId: "synth",
                                version: "1.0.0",
                                online: true,
                                pid: myPid,
                                capabilities: ["state"],
                                abilities: AbilityManifest(macroLayers: [synthSpec])
                            )
                        ]))))
                    case .notify("log.emit", _, _, _), .pong:
                        continue
                    case .req(let sPubId, "state.publish", let sPubParams)
                        where sPubParams["key"] == .string("macros.applied_config"):
                        try send(.resOk(id: sPubId, result: [:]))
                        continue
                    case let other:
                        throw OwoCtlError.invalidFrame("expected discover 2, got \(other)")
                    }
                    break
                }

                // Trigger another config.changed where service.discover returns METHOD_NOT_FOUND -> must fail soft.
                try send(.notify(method: "event.emit", seq: 9, tsMs: 1_700_000_001_300, params: [
                    "topic": .string("config.changed"),
                    "source_service": .string("owod"),
                    "payload": .object([
                        "config_rev": .int(4),
                        "changed_keys": .array([.string("theme")]),
                    ]),
                ]))
                while true {
                    switch try recv() {
                    case .req(let d3Id, "service.discover", _):
                        _ = state.incDiscover()
                        try send(.resErr(id: d3Id, error: ErrorObject(code: .methodNotFound, message: "service.discover unsupported")))
                    case .req(let sPubId, "state.publish", let sPubParams)
                        where sPubParams["key"] == .string("macros.applied_config"):
                        try send(.resOk(id: sPubId, result: [:]))
                        continue
                    case .notify("log.emit", _, _, _), .pong:
                        continue
                    case let other:
                        throw OwoCtlError.invalidFrame("discover 3: got \(other)")
                    }
                    break
                }

                try send(.notify(method: "state.delta", seq: 10, tsMs: 1_700_000_001_400, params: [
                    "service_id": .string("buddy"),
                    "key": .string("buddy.minigame"),
                    "removed": .bool(false),
                    "summary_state": .string("working"),
                    "payload": .object([:]),
                    "updated_at_unix_ms": .int(1_700_000_001_400),
                ]))
                state.setRefreshedLayers(try listLayers(reqId: 6))
            } catch {
                state.setErr(error)
            }
            serverDone.fulfill()
        }

        let exitCode = MacroDaemonRunner.run(
            socketPath: sockPath,
            once: false,
            hotkeySource: NoOpHotkeySource(),
            onError: { ev, _, _ in errorEvents.append(ev) }
        )
        wait(for: [serverDone], timeout: 5.0)

        let (topics, discoverCount, initialLayers, refreshedLayers, baseKeyCall, err) = state.snapshot()
        XCTAssertNil(err, "Mock owod error: \(String(describing: err))")
        XCTAssertEqual(exitCode, 0)
        XCTAssertTrue(topics.contains("hw.input.key"))
        XCTAssertTrue(topics.contains("config.changed"))
        XCTAssertEqual(discoverCount, 3, "Expected boot discover + 2 external config.changed discovers (self-echo suppressed)")
        XCTAssertEqual(initialLayers, ["dj_deck"])
        XCTAssertEqual(baseKeyCall?.0, "buddy")
        XCTAssertEqual(baseKeyCall?.1, "care")
        XCTAssertEqual(refreshedLayers, ["synth_pad", "minigame"])
        XCTAssertTrue(errorEvents.snapshot().contains("config_changed_discover_error"))
    }

    func testDaemonRunnerDispatchesGlobalHotkeysFromCFRunLoopAndFailsClosedOnTCCDenied() throws {
        final class FakeCFRunLoopHotkeySource: GlobalHotkeySource, MacroAccessibilityProbe, @unchecked Sendable {
            private let lock = NSLock()
            private var handler: (@Sendable (UnifiedInputEvent) -> Void)?
            private var runLoop: CFRunLoop?
            private(set) var startedThread: Thread?
            private(set) var stopped = false
            let startedSem = DispatchSemaphore(value: 0)

            func isAccessibilityTrusted() -> Bool { true }

            func start(handler: @escaping @Sendable (UnifiedInputEvent) -> Void) throws {
                lock.lock()
                self.handler = handler
                self.runLoop = CFRunLoopGetCurrent()
                self.startedThread = Thread.current
                lock.unlock()
                startedSem.signal()
            }

            func emitOnRunLoop(_ event: UnifiedInputEvent) {
                lock.lock()
                let rl = runLoop
                let cb = handler
                lock.unlock()
                guard let rl, let cb else { return }
                CFRunLoopPerformBlock(rl, CFRunLoopMode.commonModes.rawValue) {
                    cb(event)
                }
                CFRunLoopWakeUp(rl)
            }

            func stop() {
                lock.lock()
                stopped = true
                handler = nil
                runLoop = nil
                lock.unlock()
            }

            func wasStopped() -> Bool {
                lock.lock(); defer { lock.unlock() }; return stopped
            }

            func didStartOnBackgroundThread(mainThread: Thread) -> Bool {
                lock.lock(); defer { lock.unlock() }
                guard let t = startedThread else { return false }
                return t !== mainThread
            }
        }

        final class DeniedHotkeySource: GlobalHotkeySource, MacroAccessibilityProbe, @unchecked Sendable {
            func isAccessibilityTrusted() -> Bool { false }
            func start(handler: @escaping @Sendable (UnifiedInputEvent) -> Void) throws {
                throw GlobalHotkeyError.accessibilityPermissionDenied
            }
            func stop() {}
        }

        final class LogCollector: @unchecked Sendable {
            private let lock = NSLock()
            var events: [String] = []
            func append(_ ev: String) { lock.lock(); events.append(ev); lock.unlock() }
            func snapshot() -> [String] { lock.lock(); defer { lock.unlock() }; return events }
        }

        final class CallBox: @unchecked Sendable {
            private let lock = NSLock()
            var calls: [(String, String)] = []
            var logSources: [String] = []
            var err: Error?
            func recordCall(_ svc: String, _ act: String) { lock.lock(); calls.append((svc, act)); lock.unlock() }
            func recordLogSource(_ src: String) { lock.lock(); logSources.append(src); lock.unlock() }
            func setErr(_ e: Error) { lock.lock(); err = e; lock.unlock() }
            func snapshot() -> ([(String, String)], [String], Error?) {
                lock.lock(); defer { lock.unlock() }
                return (calls, logSources, err)
            }
        }

        // Part A: Background CFRunLoop hotkey delivery dispatches expected service.call.
        do {
            let baseDir = "/tmp/owo-hk-live-\(UUID().uuidString.prefix(8))"
            let sockPath = "\(baseDir)/owod.sock"
            defer { try? FileManager.default.removeItem(atPath: baseDir) }

            let listener = try UnixSocketListener.bind(path: sockPath)
            defer { listener.close() }

            let fakeHotkey = FakeCFRunLoopHotkeySource()
            let callBox = CallBox()
            let done = expectation(description: "global hotkey dispatched over owod")
            let clock = UptimeClock()

            DispatchQueue.global(qos: .userInitiated).async {
                do {
                    let conn = try listener.acceptVerified(timeoutMs: 3_000)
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
                        daemonVersion: "2.0.0", sessionId: "ses_bbbb000011112222",
                        pingIntervalMs: 0, idleTimeoutMs: 45_000, clientId: "cli_hk", hubEpoch: 1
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
                    guard case .req(let cfgPubId, "state.publish", let cfgPubParams) = try recv(),
                          cfgPubParams["key"] == .string("macros.applied_config") else {
                        throw OwoCtlError.invalidFrame("expected initial macros.applied_config")
                    }
                    try send(.resOk(id: cfgPubId, result: [:]))

                    guard fakeHotkey.startedSem.wait(timeout: .now() + .seconds(3)) == .success else {
                        throw OwoCtlError.invalidFrame("hotkey source did not start")
                    }
                    let t0 = clock.nowMs()
                    fakeHotkey.emitOnRunLoop(UnifiedInputEvent(
                        source: .globalHotkey,
                        key: "vk_49",
                        modifiers: ["cmd", "shift"],
                        phase: .down,
                        timestampMs: t0
                    ))
                    fakeHotkey.emitOnRunLoop(UnifiedInputEvent(
                        source: .globalHotkey,
                        key: "vk_49",
                        modifiers: ["cmd", "shift"],
                        phase: .up,
                        timestampMs: t0 + 20
                    ))

                    var gotCall = false
                    var gotLog = false
                    while !(gotCall && gotLog) {
                        switch try recv() {
                        case .req(let cId, "service.call", let params):
                            let call = try decodeFromJSONObject(ServiceCallParams.self, from: params)
                            callBox.recordCall(call.serviceId, call.action)
                            try send(.resOk(id: cId, result: ["ok": .bool(true)]))
                            gotCall = true
                        case .notify("log.emit", _, _, let params):
                            if let src = params["payload"]?.objectValue?["source"]?.stringValue {
                                callBox.recordLogSource(src)
                                gotLog = true
                            }
                        default:
                            continue
                        }
                    }
                } catch {
                    callBox.setErr(error)
                }
                done.fulfill()
            }

            let hotkeyBinding = MacroBinding(
                id: "hk-space-dictate",
                key: "vk_49",
                modifiers: ["cmd", "shift"],
                gesture: .singleTap,
                action: .serviceCall(serviceId: "speak", action: "dictation_toggle", arguments: [:])
            )
            let runnerThread = Thread.current
            let exitCode = MacroDaemonRunner.run(
                socketPath: sockPath,
                once: false,
                hotkeySource: fakeHotkey,
                baseBindings: [hotkeyBinding]
            )
            wait(for: [done], timeout: 5.0)

            let (calls, logSources, err) = callBox.snapshot()
            XCTAssertNil(err, "Mock owod error: \(String(describing: err))")
            XCTAssertEqual(exitCode, 0)
            XCTAssertTrue(fakeHotkey.didStartOnBackgroundThread(mainThread: runnerThread))
            XCTAssertTrue(fakeHotkey.wasStopped())
            guard calls.count == 1 else {
                return XCTFail("Expected 1 service.call, got \(calls.count)")
            }
            XCTAssertEqual(calls[0].0, "speak")
            XCTAssertEqual(calls[0].1, "dictation_toggle")
            XCTAssertEqual(logSources, [InputSource.globalHotkey.rawValue])
        }

        // Part B: Accessibility permission denied fails closed while hw.input.key + macros.inject still work.
        do {
            let baseDir = "/tmp/owo-hk-denied-\(UUID().uuidString.prefix(8))"
            let sockPath = "\(baseDir)/owod.sock"
            defer { try? FileManager.default.removeItem(atPath: baseDir) }

            let listener = try UnixSocketListener.bind(path: sockPath)
            defer { listener.close() }

            let logs = LogCollector()
            let callBox = CallBox()
            let done = expectation(description: "TCC denied degraded mode kept hw.input.key and macros.inject functional")

            DispatchQueue.global(qos: .userInitiated).async {
                do {
                    let conn = try listener.acceptVerified(timeoutMs: 3_000)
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
                        daemonVersion: "2.0.0", sessionId: "ses_cccc000011112222",
                        pingIntervalMs: 0, idleTimeoutMs: 45_000, clientId: "cli_den", hubEpoch: 1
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
                    guard case .req(let cfgPubId, "state.publish", let cfgPubParams) = try recv(),
                          cfgPubParams["key"] == .string("macros.applied_config") else {
                        throw OwoCtlError.invalidFrame("expected initial macros.applied_config")
                    }
                    try send(.resOk(id: cfgPubId, result: [:]))

                    // 1. hw.input.key K3 single tap -> buddy.care(pet)
                    try send(.notify(method: "event.emit", seq: 2, tsMs: 1_700_000_002_000, params: [
                        "topic": .string("hw.input.key"),
                        "source_service": .string("hw"),
                        "payload": .object(["key_id": .string("k3"), "pressed": .bool(true)]),
                    ]))
                    try send(.notify(method: "event.emit", seq: 3, tsMs: 1_700_000_002_020, params: [
                        "topic": .string("hw.input.key"),
                        "source_service": .string("hw"),
                        "payload": .object(["key_id": .string("k3"), "pressed": .bool(false)]),
                    ]))

                    while true {
                        if case .req(let cId, "service.call", let params) = try recv() {
                            let call = try decodeFromJSONObject(ServiceCallParams.self, from: params)
                            callBox.recordCall(call.serviceId, call.action)
                            try send(.resOk(id: cId, result: ["ok": .bool(true)]))
                            break
                        }
                    }

                    // 2. macros.inject K1+K2+K3 chord -> buddy.minigame_start
                    let injectBatch = InjectBatchParams(events: [
                        .hardwareKey(keyId: "k1", pressed: true),
                        .advanceMs(ms: 20),
                        .hardwareKey(keyId: "k2", pressed: true),
                        .advanceMs(ms: 20),
                        .hardwareKey(keyId: "k3", pressed: true),
                    ])
                    try send(.req(id: 2, method: "service.call", params: [
                        "service_id": .string("macros"),
                        "action": .string("inject"),
                        "arguments": .object(try encodeToJSONObject(injectBatch)),
                    ]))

                    var gotChordCall = false
                    var gotInjectRes = false
                    while !(gotChordCall && gotInjectRes) {
                        switch try recv() {
                        case .req(let cId, "service.call", let params):
                            let call = try decodeFromJSONObject(ServiceCallParams.self, from: params)
                            callBox.recordCall(call.serviceId, call.action)
                            try send(.resOk(id: cId, result: ["ok": .bool(true)]))
                            gotChordCall = true
                        case .resOk(2, let res):
                            if res["dispatched"]?.intValue == 1 {
                                gotInjectRes = true
                            }
                        default:
                            continue
                        }
                    }
                } catch {
                    callBox.setErr(error)
                }
                done.fulfill()
            }

            let exitCode = MacroDaemonRunner.run(
                socketPath: sockPath,
                once: false,
                hotkeySource: DeniedHotkeySource(),
                onError: { event, _, _ in logs.append(event) }
            )
            wait(for: [done], timeout: 5.0)

            let (calls, _, err) = callBox.snapshot()
            XCTAssertNil(err, "Mock owod error: \(String(describing: err))")
            XCTAssertEqual(exitCode, 0)
            XCTAssertTrue(logs.snapshot().contains("accessibility_denied"))
            guard calls.count == 2 else {
                return XCTFail("Expected 2 service.call RPCs, got \(calls.count)")
            }
            XCTAssertEqual(calls[0].0, "buddy")
            XCTAssertEqual(calls[0].1, "care")
            XCTAssertEqual(calls[1].0, "buddy")
            XCTAssertEqual(calls[1].1, "minigame_start")
        }
    }
}
