import Darwin
import Foundation
@testable import OwoCtlSwift
import XCTest

// MARK: - Deterministic In-Memory Test Doubles

private final class ManualDaemonClock: OwoDaemonClock, @unchecked Sendable {
    private let lock = NSLock()
    private var currentMs: UInt64

    init(initialMs: UInt64 = 1_000) {
        self.currentMs = initialMs
    }

    func nowMs() -> UInt64 {
        lock.withLock { currentMs }
    }

    func advance(byMs delta: UInt64) {
        lock.withLock { currentMs &+= delta }
    }
}

private final class FakeDirectoryWatchHandle: OwoLifecycleWatchHandle, @unchecked Sendable {
    private let lock = NSLock()
    private let onEvent: @Sendable () -> Void
    private var _stopped = false

    init(onEvent: @escaping @Sendable () -> Void) {
        self.onEvent = onEvent
    }

    var isStopped: Bool { lock.withLock { _stopped } }

    func trigger() {
        let stopped = lock.withLock { _stopped }
        if !stopped {
            onEvent()
        }
    }

    func stop() {
        lock.withLock { _stopped = true }
    }
}

/// Thread-safe scripted in-memory `OwoWakeableTransport` that simulates full-duplex `owod` wire
/// exchanges (`u32 BE` JSON framing) without touching OS sockets.
private final class InMemoryDaemonTransport: OwoWakeableTransport, @unchecked Sendable {
    typealias OutboundResponder = @Sendable (WireEnvelope, InMemoryDaemonTransport) throws -> Void

    private let condition = NSCondition()
    private var readBuffer = Data()
    private var outboundAccumulator = Data()
    private var _sentEnvelopes: [WireEnvelope] = []
    private var _closed = false
    private var _healthy = true
    private var _nextReadError: Error?
    private var _nextWriteError: Error?
    private var _lastTimeoutMs: UInt64 = HANDSHAKE_TIMEOUT_MS
    private let onWrite: OutboundResponder?

    init(onWrite: OutboundResponder? = nil) {
        self.onWrite = onWrite
    }

    var sentEnvelopes: [WireEnvelope] {
        condition.lock()
        defer { condition.unlock() }
        return _sentEnvelopes
    }

    var isClosed: Bool {
        condition.lock()
        defer { condition.unlock() }
        return _closed
    }

    var lastTimeoutMs: UInt64 {
        condition.lock()
        defer { condition.unlock() }
        return _lastTimeoutMs
    }

    func setIdleHealthy(_ healthy: Bool) {
        condition.lock()
        _healthy = healthy
        condition.unlock()
    }

    func failNextRead(with error: Error) {
        condition.lock()
        _nextReadError = error
        condition.broadcast()
        condition.unlock()
    }

    func failNextWrite(with error: Error) {
        condition.lock()
        _nextWriteError = error
        condition.unlock()
    }

    func enqueueInbound(_ envelope: WireEnvelope) throws {
        let encoded = try WireCodec.encodeEnvelope(envelope, maxFrameBytes: MAX_FRAME_BYTES)
        condition.lock()
        readBuffer.append(encoded)
        condition.broadcast()
        condition.unlock()
    }

    func isIdleConnectionHealthy() -> Bool {
        condition.lock()
        defer { condition.unlock() }
        return !_closed && _healthy
    }

    func setTimeout(ms: UInt64) throws {
        condition.lock()
        defer { condition.unlock() }
        guard !_closed else {
            throw OwoCtlError.ioError(context: "setTimeout", code: EBADF, message: "closed")
        }
        _lastTimeoutMs = ms
    }

    func readExact(count: Int) throws -> Data {
        condition.lock()
        defer { condition.unlock() }
        if let err = _nextReadError {
            _nextReadError = nil
            throw err
        }
        if _closed && readBuffer.count < count {
            throw OwoCtlError.ioError(context: "in-memory read", code: EBADF, message: "transport closed")
        }
        guard readBuffer.count >= count else {
            throw OwoCtlError.invalidFrame("unexpected EOF while reading socket (\(readBuffer.count)/\(count) bytes)")
        }
        let chunk = Data(readBuffer.prefix(count))
        readBuffer.removeFirst(count)
        return chunk
    }

    func writeAll(_ data: Data) throws {
        var decodedFrames: [WireEnvelope] = []
        condition.lock()
        if let err = _nextWriteError {
            _nextWriteError = nil
            condition.unlock()
            throw err
        }
        guard !_closed else {
            condition.unlock()
            throw OwoCtlError.ioError(context: "in-memory write", code: EPIPE, message: "transport closed")
        }
        outboundAccumulator.append(data)
        while outboundAccumulator.count >= FRAME_HEADER_LEN {
            let hdr = Data(outboundAccumulator.prefix(FRAME_HEADER_LEN))
            let word = try WireCodec.readHeaderWord(hdr)
            let len = try WireCodec.validateJsonFrameHeader(word)
            guard outboundAccumulator.count >= FRAME_HEADER_LEN + len else { break }
            let body = Data(outboundAccumulator.dropFirst(FRAME_HEADER_LEN).prefix(len))
            outboundAccumulator.removeFirst(FRAME_HEADER_LEN + len)
            let env = try WireCodec.decodePayload(body)
            _sentEnvelopes.append(env)
            decodedFrames.append(env)
        }
        condition.unlock()

        if let onWrite {
            for env in decodedFrames {
                try onWrite(env, self)
            }
        }
    }

    func pollReadable(timeoutMs: Int32) throws -> Bool {
        condition.lock()
        defer { condition.unlock() }
        if _nextReadError != nil || !readBuffer.isEmpty || _closed {
            return true
        }
        if timeoutMs == 0 {
            return false
        }
        let deadline = Date(timeIntervalSinceNow: Double(max(timeoutMs, 1)) / 1_000.0)
        while readBuffer.isEmpty && !_closed && _nextReadError == nil {
            if !condition.wait(until: deadline) {
                break
            }
        }
        return !readBuffer.isEmpty || _closed || _nextReadError != nil
    }

    func pollReadable(timeoutMs: Int32, wakePipe: WakePipe?) throws -> WakePollOutcome {
        condition.lock()
        let hasData = !readBuffer.isEmpty || _closed || _nextReadError != nil
        condition.unlock()
        if hasData {
            if let wakePipe, (try? pollSocketOrWake(socketFD: nil, wakePipe: wakePipe, timeoutMs: 0)) == .woken {
                wakePipe.signal()
                return .socketReadableAndWoken
            }
            return .socketReadable
        }
        if let wakePipe {
            let waitOutcome = try pollSocketOrWakeInternal(
                socketFD: nil,
                wakePipe: wakePipe,
                closeFD: nil,
                timeoutMs: timeoutMs,
                drainWakePipe: false
            )
            if waitOutcome == .woken {
                return .woken
            }
        }
        return try pollReadable(timeoutMs: 0) ? .socketReadable : .timedOut
    }

    func close() {
        condition.lock()
        _closed = true
        condition.broadcast()
        condition.unlock()
    }
}

private final class LockedList<T: Sendable>: @unchecked Sendable {
    private let lock = NSLock()
    private var _items: [T] = []
    var items: [T] { lock.withLock { _items } }
    func append(_ item: T) { lock.withLock { _items.append(item) } }
}

private final class LockedCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var _value = 0
    var value: Int { lock.withLock { _value } }
    @discardableResult
    func increment() -> Int {
        lock.withLock {
            _value += 1
            return _value
        }
    }
    func set(_ newValue: Int) {
        lock.withLock { _value = newValue }
    }
}

// MARK: - In-Memory Shared Lifecycle Tests

final class OwoDaemonLifecycleTests: XCTestCase {
    private static let testPeer = VerifiedPeer(
        euid: Darwin.geteuid(),
        egid: Darwin.getegid(),
        pid: Darwin.getpid(),
        pidversion: 1,
        auditToken: .zero,
        codeSigning: nil
    )

    private static func makeHelloResult(hubEpoch: UInt64 = 1, configRev: UInt64 = 1, clientId: String = "cli_prod_1") -> HelloResult {
        HelloResult(
            daemonVersion: "2.0.0",
            sessionId: "ses_0123456789abcdef",
            pingIntervalMs: 0,
            idleTimeoutMs: 45_000,
            snapshot: HelloSnapshot(themePreset: "owo_brass", configRev: configRev),
            clientId: clientId,
            hubEpoch: hubEpoch
        )
    }

    private func connectInMemoryHost(
        serviceId: String = "speak",
        hubEpoch: UInt64 = 1,
        configRev: UInt64 = 1,
        clientId: String = "cli_prod_1",
        cursor: SyncCursor = SyncCursor(),
        idempotency: IdempotencyTable = IdempotencyTable(),
        onRequest: (@Sendable (UInt64, String, [String: JSONValue], InMemoryDaemonTransport) throws -> Void)? = nil
    ) throws -> (OwoDaemonHostSession<InMemoryDaemonTransport>, InMemoryDaemonTransport) {
        let helloRes = Self.makeHelloResult(hubEpoch: hubEpoch, configRev: configRev, clientId: clientId)
        let transport = InMemoryDaemonTransport { env, tx in
            guard case .req(let id, let method, let params) = env else { return }
            if method == "hello" {
                try tx.enqueueInbound(.resOk(id: id, result: try encodeToJSONObject(helloRes)))
                return
            }
            if let onRequest {
                try onRequest(id, method, params, tx)
            } else {
                try tx.enqueueInbound(.resOk(id: id, result: ["ok": .bool(true)]))
            }
        }
        let host = try OwoDaemonHostSession.connect(
            transport: transport,
            peer: Self.testPeer,
            hello: HelloParams(
                role: .product,
                client: ClientIdentity(serviceId: serviceId, version: "2.0.0", pid: 42, instanceId: "\(serviceId)-42")
            ),
            cursor: cursor,
            idempotency: idempotency
        )
        return (host, transport)
    }

    // MARK: 1. `hub.draining` backoff vs generic disconnect counterexample

    func testInMemoryHostHubDrainingDoesNotEscalateBackoffWhileGenericDisconnectDoes() throws {
        let clock = ManualDaemonClock(initialMs: 10_000)
        let lifecycle = try OwoDaemonLifecycle<InMemoryDaemonTransport>(
            backoff: BackoffConfig(initialMs: 250, maxMs: 10_000, jitterPct: 25),
            seed: 42,
            clock: clock
        )

        let (host1, tx1) = try connectInMemoryHost(hubEpoch: 3, configRev: 5)
        lifecycle.adoptConnectedHost(host1)
        XCTAssertEqual(lifecycle.reconnectAttempt, 0)

        // Advance cursor seq via an accepted notify before hub.draining arrives.
        try tx1.enqueueInbound(.notify(
            method: "state.delta",
            seq: 17,
            tsMs: 10_001,
            params: ["hub_epoch": .uint(3), "service_id": .string("mux"), "key": .string("focus")]
        ))
        let deltaEvent = try lifecycle.waitForEvent(timeoutMs: 0)
        guard case .notify("state.delta", 17, _, _, .accepted)? = deltaEvent else {
            return XCTFail("expected accepted state.delta, got \(String(describing: deltaEvent))")
        }

        // Hub emits hub.draining with reconnect_after_ms=90.
        try tx1.enqueueInbound(.notify(
            method: "hub.draining",
            seq: nil,
            tsMs: nil,
            params: ["reconnect_after_ms": .uint(90)]
        ))
        let drainEvent = try lifecycle.waitForEvent(timeoutMs: 0)
        guard case .exit("hub.draining")? = drainEvent else {
            return XCTFail("expected hub.draining exit, got \(String(describing: drainEvent))")
        }
        XCTAssertEqual(host1.lastHubDrainingReconnectMs, 90)

        let drainDisp = lifecycle.disconnect(host: host1, exitReason: "hub.draining")
        guard case .retry(let waitMs, let isHubDraining) = drainDisp else {
            return XCTFail("expected hub.draining retry disposition, got \(drainDisp)")
        }
        XCTAssertTrue(isHubDraining)
        XCTAssertGreaterThanOrEqual(waitMs, 90 + wakeJitterMinMs)
        XCTAssertLessThanOrEqual(waitMs, 90 + wakeJitterMaxMs)
        XCTAssertEqual(lifecycle.reconnectAttempt, 0, "hub.draining must NOT escalate backoff attempt")
        XCTAssertEqual(lifecycle.cursor.hubEpoch, 3, "disconnect must preserve SyncCursor epoch")
        XCTAssertEqual(lifecycle.cursor.lastSeenSeq, 17, "disconnect must preserve SyncCursor seq")
        XCTAssertFalse(lifecycle.isReconnectDue())
        XCTAssertTrue(tx1.isClosed)

        // Advance manual clock past drain wait -> reconnect due -> reconnect succeeds.
        clock.advance(byMs: waitMs)
        XCTAssertTrue(lifecycle.isReconnectDue())
        let attemptCtx = try XCTUnwrap(lifecycle.beginConnectAttempt())
        let (host2, _) = try connectInMemoryHost(hubEpoch: 4, cursor: attemptCtx.cursor, idempotency: attemptCtx.idempotency)
        XCTAssertTrue(host2.cursor.resyncRequired, "hub_epoch rollover 3->4 must flag resyncRequired")
        lifecycle.adoptConnectedHost(host2)
        XCTAssertEqual(lifecycle.reconnectAttempt, 0)

        // Counterexample: generic non-draining disconnect DOES escalate attempt and isHubDraining == false.
        let genericDisp = lifecycle.disconnect(host: host2, exitReason: nil, error: nil)
        guard case .retry(let backoffMs, let genericDrain) = genericDisp else {
            return XCTFail("expected generic retry disposition, got \(genericDisp)")
        }
        XCTAssertFalse(genericDrain)
        XCTAssertEqual(lifecycle.reconnectAttempt, 1)
        XCTAssertGreaterThanOrEqual(backoffMs, 188)
        XCTAssertLessThanOrEqual(backoffMs, 312)

        // Sub-loop noteHubDraining() path (used by Speak's serve()) must also classify disconnect() as hub.draining,
        // and a directory-watch event during hub.draining must NOT undercut the hub's reconnect_after_ms wait.
        let (host3, _) = try connectInMemoryHost(hubEpoch: 5, configRev: 5)
        lifecycle.adoptConnectedHost(host3)
        lifecycle.noteHubDraining(reconnectAfterMs: 1_200)
        let notedDrainDisp = lifecycle.disconnect(host: host3)
        guard case .retry(let notedWaitMs, let notedIsDrain) = notedDrainDisp else {
            return XCTFail("expected hub.draining retry via noteHubDraining, got \(notedDrainDisp)")
        }
        XCTAssertTrue(notedIsDrain)
        XCTAssertGreaterThanOrEqual(notedWaitMs, 1_200 + wakeJitterMinMs)
        let deadlineBeforeDirEvent = lifecycle.nextReconnectAtMs
        lifecycle.signalWake()
        XCTAssertFalse(
            lifecycle.consumeReconnectWakeAndClampDeadline(),
            "dir/wake event outside .waitingBackoff must NOT undercut active hub.draining holdoff"
        )
        XCTAssertEqual(lifecycle.nextReconnectAtMs, deadlineBeforeDirEvent)
    }

    // MARK: 2. Sleep-wake + directory watch acceleration & terminal security halt

    func testSleepWakeAndDirectoryWatchAccelerateBackoffAndNeverEscapeSecurityHalt() throws {
        let clock = ManualDaemonClock(initialMs: 5_000)
        let lifecycle = try OwoDaemonLifecycle<InMemoryDaemonTransport>(
            backoff: BackoffConfig(initialMs: 4_000, maxMs: 10_000, jitterPct: 0),
            seed: 99,
            clock: clock
        )

        // Fresh boot (nextReconnectAtMs == 0): wake event must NOT add an artificial 50..300 ms startup delay.
        XCTAssertEqual(lifecycle.nextReconnectAtMs, 0)
        lifecycle.signalWake()
        XCTAssertFalse(lifecycle.consumeReconnectWakeAndClampDeadline())
        XCTAssertEqual(lifecycle.nextReconnectAtMs, 0, "fresh boot wake must keep immediate connect due")
        XCTAssertTrue(lifecycle.isReconnectDue())

        let fakeHandles = LockedList<FakeDirectoryWatchHandle>()
        lifecycle.startDirectoryWatch(socketPath: "/tmp/test/owod.sock") { _, onEvent in
            let handle = FakeDirectoryWatchHandle(onEvent: onEvent)
            fakeHandles.append(handle)
            return handle
        }
        let watchHandle = try XCTUnwrap(fakeHandles.items.first)

        // Record failure -> 4,000 ms backoff.
        let disp = lifecycle.recordConnectFailure(
            OwoCtlError.ioError(context: "connect", code: ECONNREFUSED, message: "refused")
        )
        XCTAssertEqual(disp, .retry(delayMs: 4_000, isHubDraining: false))
        XCTAssertEqual(lifecycle.nextReconnectAtMs, 9_000)
        XCTAssertEqual(lifecycle.disconnectedPollTimeoutMs(), 4_000)

        // Counterexample: signalWork() wakes waitWhileDisconnected WITHOUT clamping backoff.
        let workDone = expectation(description: "signalWork woke poll")
        DispatchQueue.global().async {
            _ = try? lifecycle.waitWhileDisconnected()
            workDone.fulfill()
        }
        Thread.sleep(forTimeInterval: 0.02)
        lifecycle.signalWork()
        wait(for: [workDone], timeout: 1.0)
        XCTAssertFalse(lifecycle.consumeReconnectWakeAndClampDeadline())
        XCTAssertEqual(lifecycle.nextReconnectAtMs, 9_000, "signalWork must preserve backoff deadline")

        // External sleep-wake (`signalWake()`) wakes blocked `waitWhileDisconnected` immediately.
        let wokeDone = expectation(description: "sleep-wake interrupted 4s backoff")
        let outcomeBox = LockedList<WakePollOutcome>()
        let t0 = Date()
        DispatchQueue.global().async {
            if let outcome = try? lifecycle.waitWhileDisconnected() {
                outcomeBox.append(outcome)
            }
            wokeDone.fulfill()
        }
        Thread.sleep(forTimeInterval: 0.03)
        lifecycle.signalWake()
        wait(for: [wokeDone], timeout: 1.0)
        XCTAssertLessThan(Date().timeIntervalSince(t0), 0.5, "sleep-wake must interrupt 4s backoff immediately")
        XCTAssertEqual(outcomeBox.items.first, .woken)

        XCTAssertTrue(lifecycle.consumeReconnectWakeAndClampDeadline())
        XCTAssertEqual(lifecycle.reconnectState, .disconnected)
        XCTAssertGreaterThanOrEqual(lifecycle.nextReconnectAtMs, 5_000 + wakeJitterMinMs)
        XCTAssertLessThanOrEqual(lifecycle.nextReconnectAtMs, 5_000 + wakeJitterMaxMs)

        // Directory watch trigger also wakes a blocked waitWhileDisconnected AND clamps backoff.
        _ = lifecycle.recordConnectFailure(
            OwoCtlError.ioError(context: "connect", code: ENOENT, message: "missing")
        )
        XCTAssertGreaterThanOrEqual(lifecycle.nextReconnectAtMs, 5_000 + 8_000)
        let dirWoke = expectation(description: "directory watch woke 8s backoff")
        let dirOutcomes = LockedList<WakePollOutcome>()
        DispatchQueue.global().async {
            if let out = try? lifecycle.waitWhileDisconnected() {
                dirOutcomes.append(out)
            }
            dirWoke.fulfill()
        }
        Thread.sleep(forTimeInterval: 0.03)
        watchHandle.trigger()
        wait(for: [dirWoke], timeout: 1.0)
        XCTAssertEqual(dirOutcomes.items.first, .woken)
        XCTAssertTrue(lifecycle.consumeReconnectWakeAndClampDeadline())
        XCTAssertLessThanOrEqual(lifecycle.nextReconnectAtMs, 5_000 + wakeJitterMaxMs)

        // Counterexample: CONFLICT returns .conflictExit (NOT .securityHalted), and halts retries fail-closed (no 0ms spin).
        let conflictDisp = lifecycle.recordConnectFailure(
            OwoCtlError.remoteError(ErrorObject(code: .conflict, message: "duplicate service"))
        )
        XCTAssertEqual(conflictDisp, .conflictExit)
        XCTAssertFalse(lifecycle.isSecurityHalted)
        XCTAssertTrue(lifecycle.isConflictExited)
        XCTAssertFalse(lifecycle.isReconnectDue(), "conflictExit must NEVER stay reconnect-due")
        XCTAssertNil(lifecycle.beginConnectAttempt(), "conflictExit must refuse new connect attempts")
        XCTAssertEqual(lifecycle.disconnectedPollTimeoutMs(), -1, "conflictExit must not spin at 0 ms")
        lifecycle.signalWake()
        XCTAssertFalse(lifecycle.consumeReconnectWakeAndClampDeadline())

        let secDisp = lifecycle.recordConnectFailure(OwoCtlError.peerAuth("bad team id"))
        XCTAssertEqual(secDisp, .securityHalted)
        XCTAssertTrue(lifecycle.isSecurityHalted)
        XCTAssertNil(lifecycle.beginConnectAttempt())
        XCTAssertEqual(lifecycle.disconnectedPollTimeoutMs(), -1, "securityHalted parks at 0 Hz with no retry timer")

        // Neither sleep-wake nor directory watch may escape .securityHalted.
        lifecycle.signalWake()
        XCTAssertFalse(lifecycle.consumeReconnectWakeAndClampDeadline())
        watchHandle.trigger()
        XCTAssertFalse(lifecycle.consumeReconnectWakeAndClampDeadline())
        XCTAssertTrue(lifecycle.isSecurityHalted)

        lifecycle.stopDirectoryWatch()
        XCTAssertTrue(watchHandle.isStopped)
    }

    // MARK: 3. Unified `config.changed` + `events.emit` normalization, resync & `publishUnrelatedConfigRevIfClean`

    func testNormalizedConfigChangedAcrossAllFourEnvelopesAndUnrelatedRevGating() throws {
        let publishedConfigs = LockedList<[String: JSONValue]>()
        let failNextPublishState = LockedCounter()
        let (host, tx) = try connectInMemoryHost(
            serviceId: "speak",
            hubEpoch: 1,
            configRev: 1,
            clientId: "cli_speak_1",
            onRequest: { id, method, params, transport in
                if method == "state.publish" {
                    if failNextPublishState.value > 0 {
                        failNextPublishState.set(0)
                        transport.failNextRead(with: OwoCtlError.ioError(context: "state.publish", code: EPIPE, message: "broken pipe"))
                        return
                    }
                    if params["key"]?.stringValue == "speak.applied_config",
                       let payload = params["payload"]?.objectValue
                    {
                        publishedConfigs.append(payload)
                    }
                }
                if method == "config.get" {
                    try transport.enqueueInbound(.resOk(id: id, result: [
                        "config_rev": .uint(20),
                        "config": .object(["speak.language": .string("en-US")]),
                    ]))
                    return
                }
                try transport.enqueueInbound(.resOk(id: id, result: ["ok": .bool(true)]))
            }
        )

        let isSpeakKey: (String) -> Bool = { $0.hasPrefix("speak.") || $0.hasPrefix("display.") }
        let reloadCount = LockedCounter()
        var callerAppliedRev: UInt64 = 1

        // 0. Non-config topic returns .ignored without reloading or publishing.
        let ignoredOutcome = try host.processConfigNotification(
            serviceId: "speak",
            method: "events.emit",
            params: ["topic": .string("buddy.mood"), "payload": .object(["mood": .string("calm")])],
            sync: .accepted,
            isRelevantKey: isSpeakKey,
            onReload: { _ in
                XCTFail("unrelated topic must not reload")
                return 0
            }
        )
        XCTAssertEqual(ignoredOutcome, .ignored)

        // 1. All 4 envelopes + empty changed_keys (full reload) parse cleanly via OwoConfigChangedNotification.
        let envelopeFixtures: [(method: String, params: [String: JSONValue], expectedRev: UInt64)] = [
            ("config.changed", ["config_rev": .uint(2), "changed_keys": .array([.string("speak.language")])], 2),
            ("event.emit", ["topic": .string("config.changed"), "payload": .object(["config_rev": .uint(3), "changed_keys": .array([.string("display.biome")])])], 3),
            ("events.emit", ["topic": .string("config.changed"), "payload": .object(["config_rev": .uint(4), "changed_keys": .array([.string("speak.auto_paste")])])], 4),
            ("events.event", ["topic": .string("config.changed"), "payload": .object(["config_rev": .uint(5), "changed_keys": .array([])])], 5),
        ]
        for fixture in envelopeFixtures {
            let outcome = try host.processConfigNotification(
                serviceId: "speak",
                method: fixture.method,
                params: fixture.params,
                sync: .accepted,
                isRelevantKey: isSpeakKey,
                onReload: { change in
                    reloadCount.increment()
                    let rev = change?.configRev ?? 0
                    callerAppliedRev = max(callerAppliedRev, rev)
                    return rev
                }
            )
            XCTAssertEqual(outcome, .applied(rev: fixture.expectedRev))
        }
        XCTAssertEqual(reloadCount.value, 4)
        XCTAssertEqual(host.configTracker.appliedConfigRev, 5)
        XCTAssertNil(host.configTracker.configApplyError)

        // 2. Unrelated key while clean skips reload, publishes, and passes published == true to onUnrelated.
        let unrelatedClean = try host.processConfigNotification(
            serviceId: "speak",
            method: "events.emit",
            params: [
                "topic": .string("config.changed"),
                "payload": .object([
                    "config_rev": .uint(6),
                    "changed_keys": .array([.string("buddy.mood")]),
                ]),
            ],
            sync: .accepted,
            isRelevantKey: isSpeakKey,
            onUnrelated: { rev, published in
                XCTAssertTrue(published)
                if published { callerAppliedRev = max(callerAppliedRev, rev) }
            },
            onReload: { _ in
                XCTFail("unrelated key must not trigger reload")
                return 6
            }
        )
        XCTAssertEqual(unrelatedClean, .unrelatedRev(rev: 6, published: true))
        XCTAssertEqual(host.configTracker.appliedConfigRev, 6)
        XCTAssertEqual(callerAppliedRev, 6)
        XCTAssertEqual(publishedConfigs.items.last?["applied_config_rev"]?.uintValue, 6)

        // 3. Self-echo (`origin_client_id == client.clientId`) skips reload and passes published == true while clean.
        let echoOutcome = try host.processConfigNotification(
            serviceId: "speak",
            method: "event.emit",
            params: [
                "topic": .string("config.changed"),
                "payload": .object([
                    "config_rev": .uint(7),
                    "origin_client_id": .string("cli_speak_1"),
                    "changed_keys": .array([.string("speak.language")]),
                ]),
            ],
            sync: .accepted,
            isRelevantKey: isSpeakKey,
            onSelfEcho: { rev, published in
                XCTAssertTrue(published)
                if published, let rev { callerAppliedRev = max(callerAppliedRev, rev) }
            },
            onReload: { _ in
                XCTFail("self-echo must not trigger reload")
                return 7
            }
        )
        XCTAssertEqual(echoOutcome, .selfEcho(rev: 7, published: true))
        XCTAssertEqual(host.configTracker.appliedConfigRev, 7)
        XCTAssertEqual(callerAppliedRev, 7)

        // 4. Failed relevant reload records config_apply_error + failed_config_rev on the wire WITHOUT advancing rev.
        let failedOutcome = try host.processConfigNotification(
            serviceId: "speak",
            method: "config.changed",
            params: [
                "config_rev": .uint(8),
                "changed_keys": .array([.string("speak.language")]),
            ],
            sync: .accepted,
            isRelevantKey: isSpeakKey,
            onReload: { _ in
                throw OwoCtlError.invalidParams("bad language pack")
            }
        )
        XCTAssertEqual(failedOutcome, .applyFailed(attemptedRev: 8))
        XCTAssertEqual(host.configTracker.appliedConfigRev, 7, "failed apply must NOT advance applied_config_rev")
        XCTAssertEqual(host.configTracker.failedConfigRev, 8)
        XCTAssertNotNil(host.configTracker.configApplyError)
        let errorPayload = try XCTUnwrap(publishedConfigs.items.last)
        XCTAssertEqual(errorPayload["applied_config_rev"]?.uintValue, 7)
        XCTAssertEqual(errorPayload["failed_config_rev"]?.uintValue, 8)
        XCTAssertNotNil(errorPayload["config_apply_error"]?.stringValue)

        // 5. Subsequent unrelated & self-echo bumps MUST pass published == false so caller rev stays pinned at 7!
        let countBeforeBlocked = publishedConfigs.items.count
        let unrelatedWhileDirty = try host.processConfigNotification(
            serviceId: "speak",
            method: "events.emit",
            params: [
                "topic": .string("config.changed"),
                "payload": .object([
                    "config_rev": .uint(9),
                    "changed_keys": .array([.string("macros.chord_window_ms")]),
                ]),
            ],
            sync: .accepted,
            isRelevantKey: isSpeakKey,
            onUnrelated: { rev, published in
                XCTAssertFalse(published, "dirty tracker must report published == false")
                if published { callerAppliedRev = max(callerAppliedRev, rev) }
            },
            onReload: { _ in
                XCTFail("unrelated key must not reload")
                return 9
            }
        )
        XCTAssertEqual(unrelatedWhileDirty, .unrelatedRev(rev: 9, published: false))
        XCTAssertEqual(callerAppliedRev, 7, "caller appliedConfigRev must stay pinned during drift")
        XCTAssertEqual(publishedConfigs.items.count, countBeforeBlocked, "dirty tracker must suppress unrelated rev publish")

        let echoWhileDirty = try host.processConfigNotification(
            serviceId: "speak",
            method: "event.emit",
            params: [
                "topic": .string("config.changed"),
                "payload": .object([
                    "config_rev": .uint(10),
                    "origin_client_id": .string("cli_speak_1"),
                    "changed_keys": .array([.string("speak.language")]),
                ]),
            ],
            sync: .accepted,
            isRelevantKey: isSpeakKey,
            onSelfEcho: { rev, published in
                XCTAssertFalse(published)
                if published, let rev { callerAppliedRev = max(callerAppliedRev, rev) }
            },
            onReload: { _ in
                XCTFail("self-echo must not reload")
                return 10
            }
        )
        XCTAssertEqual(echoWhileDirty, .selfEcho(rev: 10, published: false))
        XCTAssertEqual(callerAppliedRev, 7)

        // 6. `.resyncRequired` failure resolves attemptedRev via `resolveAttemptedRevOnError` (e.g. Speak pendingFetchedConfigRev = 42).
        try tx.enqueueInbound(.notify(method: "events.lagged", seq: 99, tsMs: 1_000, params: ["resync_required": .bool(true)]))
        let laggedEvent = try host.waitForEvent(timeoutMs: 0)
        guard case .notify("events.lagged", _, _, _, .resyncRequired)? = laggedEvent else {
            return XCTFail("expected events.lagged resyncRequired, got \(String(describing: laggedEvent))")
        }
        XCTAssertTrue(host.cursor.resyncRequired, "precondition: events.lagged must set cursor.resyncRequired")

        let resyncFailed = try host.processConfigNotification(
            serviceId: "speak",
            method: "events.lagged",
            params: ["resync_required": .bool(true)],
            sync: .resyncRequired,
            isRelevantKey: isSpeakKey,
            onReload: { _ in throw OwoCtlError.invalidParams("saveLKG failed after fetch") },
            resolveAttemptedRevOnError: { 42 }
        )
        XCTAssertEqual(resyncFailed, .applyFailed(attemptedRev: 42))
        XCTAssertEqual(host.configTracker.failedConfigRev, 42)
        XCTAssertTrue(host.cursor.resyncRequired, "failed resync must keep cursor.resyncRequired true")

        // 7. Successful `.resyncRequired` clears cursor.resyncRequired + apply error and advances rev to 20.
        let resyncOutcome = try host.processConfigNotification(
            serviceId: "speak",
            method: "events.lagged",
            params: ["resync_required": .bool(true)],
            sync: .resyncRequired,
            isRelevantKey: isSpeakKey,
            onReload: { _ in
                let snap = try host.resyncStateAndConfig()
                return snap.configRev ?? 0
            }
        )
        XCTAssertEqual(resyncOutcome, .applied(rev: 20))
        XCTAssertEqual(host.configTracker.appliedConfigRev, 20)
        XCTAssertNil(host.configTracker.configApplyError)
        XCTAssertFalse(host.cursor.resyncRequired, "successful resync must clear cursor.resyncRequired")

        // 8. Transport error on publishState AFTER successful onReload must propagate cleanly WITHOUT setting configApplyError!
        failNextPublishState.set(1)
        XCTAssertThrowsError(
            try host.processConfigNotification(
                serviceId: "speak",
                method: "config.changed",
                params: ["config_rev": .uint(21), "changed_keys": .array([.string("speak.language")])],
                sync: .accepted,
                isRelevantKey: isSpeakKey,
                onReload: { change in change?.configRev ?? 21 },
                onReloadError: { _, _ in XCTFail("publishState transport failure must NOT invoke onReloadError") }
            )
        ) { err in
            guard case OwoCtlError.ioError(_, let code, _) = err else {
                return XCTFail("expected EPIPE transport error, got \(err)")
            }
            XCTAssertEqual(code, EPIPE)
        }
        XCTAssertEqual(host.configTracker.appliedConfigRev, 21)
        XCTAssertNil(host.configTracker.configApplyError, "publish failure after reload must NOT poison configApplyError")
    }

    // MARK: 4. Deferred quit ordering, negative matchers & lost-reply idempotent quit replay

    func testDeferredQuitRepliesOkBeforeSideEffectAndIdempotencyReplaysOnce() throws {
        // Negative matchers for isQuitRequest: non-quitting payload or omitted "quitting" must NEVER kill daemon.
        XCTAssertFalse(OwoDaemonLifecycle<InMemoryDaemonTransport>.isQuitRequest(
            method: "minigame.quit",
            params: [:],
            result: ["ended": .bool(true)]
        ))
        XCTAssertFalse(OwoDaemonLifecycle<InMemoryDaemonTransport>.isQuitRequest(
            method: "service.call",
            params: ["action": .string("quit")],
            result: ["quitting": .bool(false)]
        ))
        XCTAssertTrue(OwoDaemonLifecycle<InMemoryDaemonTransport>.isQuitRequest(
            method: "service.call",
            params: ["action": .string("quit")],
            result: ["quitting": .bool(true)]
        ))

        let trace = LockedList<String>()
        let lifecycle = try OwoDaemonLifecycle<InMemoryDaemonTransport>(seed: 7)
        let (host, tx) = try connectInMemoryHost(
            serviceId: "frame",
            idempotency: lifecycle.idempotency,
            onRequest: { id, _, _, transport in
                try transport.enqueueInbound(.resOk(id: id, result: ["ok": .bool(true)]))
            }
        )
        lifecycle.adoptConnectedHost(host)

        // 1. Non-quit idempotent service.call replays cached result without re-executing handler, and mismatched args return CONFLICT.
        let execCount = LockedCounter()
        let callParams: [String: JSONValue] = [
            "service_id": .string("frame"),
            "action": .string("snap"),
            "arguments": .object(["zone": .string("left")]),
            "idempotency_key": .string("ik_snap_1"),
            "caller_role": .string("client"),
        ]
        for reqId: UInt64 in [10, 12] {
            let didQuit = try lifecycle.replyWithDeferredQuit(
                host: host,
                id: reqId,
                method: "service.call",
                params: callParams,
                dispatch: { _, params in
                    var ran = false
                    let res = host.dispatchServiceCall(params: params) { _ in
                        ran = true
                        execCount.increment()
                        return .success(["snapped": .bool(true)])
                    }
                    return (res, ran)
                },
                onQuit: { XCTFail("snap must not quit") }
            )
            XCTAssertFalse(didQuit)
        }
        XCTAssertEqual(execCount.value, 1, "idempotency replay must execute handler strictly once")

        var mismatchedArgs = callParams
        mismatchedArgs["arguments"] = .object(["zone": .string("right")])
        let conflictQuit = try lifecycle.replyWithDeferredQuit(
            host: host,
            id: 14,
            method: "service.call",
            params: mismatchedArgs,
            dispatch: { _, params in
                var ran = false
                let res = host.dispatchServiceCall(params: params) { _ in
                    ran = true
                    return .success(["snapped": .bool(true)])
                }
                return (res, ran)
            },
            onQuit: { XCTFail("mismatched replay must not quit") }
        )
        XCTAssertFalse(conflictQuit)
        let sawConflictErr = tx.sentEnvelopes.contains { env in
            if case .resErr(14, let errObj) = env { return errObj.code == .conflict }
            return false
        }
        XCTAssertTrue(sawConflictErr, "mismatched args on reused idempotency_key must replyErr(CONFLICT)")

        // 2. Rejected quit (.failure) replies resErr, does NOT call onQuit, leaves lifecycle running.
        let rejectedQuit = try lifecycle.replyWithDeferredQuit(
            host: host,
            id: 16,
            method: "service.call",
            params: ["service_id": .string("frame"), "action": .string("quit"), "arguments": .object([:])],
            dispatch: { _, _ in
                (.failure(ErrorObject(code: .forbidden, message: "denied")), true)
            },
            onQuit: { XCTFail("rejected quit must NOT call onQuit") }
        )
        XCTAssertFalse(rejectedQuit)
        XCTAssertFalse(lifecycle.isStopRequested)

        // 3. Lost-reply idempotent quit: first replyOk fails on wire (onQuit NOT called), reconnects with same
        //    IdempotencyTable, retries same idempotency_key (executed == false) -> replies resOk AND fires onQuit!
        let quitParams: [String: JSONValue] = [
            "service_id": .string("frame"),
            "action": .string("quit"),
            "arguments": .object([:]),
            "idempotency_key": .string("ik_quit_lost_reply"),
            "caller_role": .string("client"),
        ]
        tx.failNextWrite(with: OwoCtlError.ioError(context: "replyOk", code: EPIPE, message: "dropped reply"))
        XCTAssertThrowsError(
            try lifecycle.replyWithDeferredQuit(
                host: host,
                id: 18,
                method: "service.call",
                params: quitParams,
                dispatch: { _, params in
                    var ran = false
                    let res = host.dispatchServiceCall(params: params) { _ in
                        ran = true
                        trace.append("handler")
                        return .success(["quitting": .bool(true)])
                    }
                    return (res, ran)
                },
                onQuit: { XCTFail("onQuit must NOT fire when replyOk fails") }
            )
        )
        XCTAssertFalse(lifecycle.isStopRequested, "failed replyOk must leave lifecycle alive for retry")

        // Reconnect preserving lifecycle.idempotency and replay the same idempotency_key:
        let (host2, tx2) = try connectInMemoryHost(serviceId: "frame", idempotency: lifecycle.idempotency)
        lifecycle.adoptConnectedHost(host2)
        let didQuitOnReplay = try lifecycle.replyWithDeferredQuit(
            host: host2,
            id: 20,
            method: "service.call",
            params: quitParams,
            dispatch: { _, params in
                var ran = false
                let res = host2.dispatchServiceCall(params: params) { _ in
                    ran = true
                    trace.append("handler_should_not_rerun")
                    return .success(["quitting": .bool(true)])
                }
                return (res, ran)
            },
            beforeReply: { isSuccess, executed in
                XCTAssertTrue(isSuccess)
                XCTAssertFalse(executed, "idempotent retry must report executed == false to beforeReply")
                trace.append("beforeReplyReplay")
            },
            onQuit: {
                let replyAlreadySent = tx2.sentEnvelopes.contains { env in
                    if case .resOk(20, let res) = env {
                        return res["quitting"] == .bool(true)
                    }
                    return false
                }
                XCTAssertTrue(replyAlreadySent, "resOk(quitting: true) MUST flush before onQuit fires")
                trace.append("onQuit")
            }
        )
        XCTAssertTrue(didQuitOnReplay)
        XCTAssertTrue(lifecycle.isStopRequested)
        XCTAssertEqual(trace.items, ["handler", "beforeReplyReplay", "onQuit"])
    }

    // MARK: 5. Pooled `role=client` reuse, parallel slot isolation, failure invalidation, LRU eviction & symlink refusal

    func testControlClientPoolReusesSlotsIsolatesParallelSlotsAndInvalidatesOnFailure() throws {
        let connectCount = LockedCounter()
        let transportsBySlot = LockedList<(String, InMemoryDaemonTransport)>()
        let uiInFlight = DispatchSemaphore(value: 0)
        let releaseUI = DispatchSemaphore(value: 0)
        let rejectNextPolicy = LockedCounter()

        let pool = OwoControlClientPool<InMemoryDaemonTransport>(defaultTimeoutMs: 1_500) { slot, _ in
            let connNum = connectCount.increment()
            let hello = Self.makeHelloResult(clientId: "cli_\(slot)_\(connNum)")
            let tx = InMemoryDaemonTransport { env, transport in
                guard case .req(let id, let method, let params) = env else { return }
                if method == "hello" {
                    try transport.enqueueInbound(.resOk(id: id, result: try encodeToJSONObject(hello)))
                    return
                }
                if method == "service.call", params["action"]?.stringValue == "slow_ui" {
                    uiInFlight.signal()
                    _ = releaseUI.wait(timeout: .now() + 2.0)
                    try transport.enqueueInbound(.resOk(id: id, result: ["slot": .string(slot)]))
                    return
                }
                if rejectNextPolicy.value > 0 {
                    try transport.enqueueInbound(.resErr(
                        id: id,
                        error: ErrorObject(code: .policyDenied, message: "denied")
                    ))
                    return
                }
                try transport.enqueueInbound(.resOk(id: id, result: [
                    "slot": .string(slot),
                    "conn": .int(Int64(connNum)),
                ]))
            }
            transportsBySlot.append((slot, tx))
            let client = OwoCtlClient(transport: tx, peer: Self.testPeer)
            _ = try client.handshake(HelloParams(
                role: .client,
                client: ClientIdentity(serviceId: nil, version: "2.0.0", pid: 42, instanceId: "pool-\(slot)")
            ))
            return client
        }

        // 1. Multiple calls on "ui" slot reuse the same single connection and propagate setTimeout(ms:).
        let r1 = try pool.callService(slot: "ui", ServiceCallParams(serviceId: "frame", action: "status"), idempotencyPrefix: "frame", timeoutMs: 777)
        let r2 = try pool.callService(slot: "ui", ServiceCallParams(serviceId: "frame", action: "status"), idempotencyPrefix: "frame", timeoutMs: 888)
        XCTAssertEqual(r1["conn"], .int(1))
        XCTAssertEqual(r2["conn"], .int(1))
        XCTAssertEqual(connectCount.value, 1)
        let uiTx1 = try XCTUnwrap(transportsBySlot.items.first { $0.0 == "ui" }?.1)
        XCTAssertEqual(uiTx1.lastTimeoutMs, 888)

        // Zero timeoutMs fails closed BEFORE dialing or mutating socket options.
        XCTAssertThrowsError(
            try pool.callService(slot: "ui", ServiceCallParams(serviceId: "frame", action: "status"), timeoutMs: 0)
        ) { err in
            guard case OwoCtlError.invalidParams = err else {
                return XCTFail("expected invalidParams for timeoutMs == 0, got \(err)")
            }
        }

        // 2. Parallel "config" slot completes while "ui" slot is blocked in-flight (zero cross-slot deadlock).
        let uiDone = expectation(description: "slow_ui finished")
        DispatchQueue.global().async {
            _ = try? pool.callService(slot: "ui", ServiceCallParams(serviceId: "speak", action: "slow_ui"))
            uiDone.fulfill()
        }
        XCTAssertEqual(uiInFlight.wait(timeout: .now() + 2.0), .success)

        let cfgReply = try pool.setConfig(
            slot: "config",
            entries: [ConfigSetEntry(key: "display.biome", value: .string("minimal"))],
            expectedRev: 3
        )
        XCTAssertEqual(cfgReply["slot"], .string("config"))
        XCTAssertEqual(connectCount.value, 2)
        releaseUI.signal()
        wait(for: [uiDone], timeout: 2.0)

        // 3. Remote error (.policyDenied) keeps the pooled connection warm AND a follow-up call still reuses conn #1!
        rejectNextPolicy.set(1)
        XCTAssertThrowsError(
            try pool.callService(slot: "ui", ServiceCallParams(serviceId: "frame", action: "quit"))
        ) { err in
            guard case OwoCtlError.remoteError(let obj) = err else {
                return XCTFail("expected remoteError, got \(err)")
            }
            XCTAssertEqual(obj.code, .policyDenied)
        }
        XCTAssertFalse(uiTx1.isClosed)
        rejectNextPolicy.set(0)
        let r3 = try pool.callService(slot: "ui", ServiceCallParams(serviceId: "frame", action: "status"))
        XCTAssertEqual(r3["conn"], .int(1), "follow-up call after remoteError MUST reuse conn #1")
        XCTAssertEqual(connectCount.value, 2)

        // 3b. Unhealthy idle socket (`isIdleConnectionHealthy() == false`) is closed and reconnected cleanly.
        uiTx1.setIdleHealthy(false)
        let r4 = try pool.callService(slot: "ui", ServiceCallParams(serviceId: "frame", action: "status"))
        XCTAssertTrue(uiTx1.isClosed, "unhealthy idle transport must be closed")
        XCTAssertEqual(r4["conn"], .int(3))
        let uiTx3 = try XCTUnwrap(transportsBySlot.items.last { $0.0 == "ui" }?.1)

        // 4. Timeout invalidates and closes conn #4 with ZERO silent auto-retry; next call dials fresh conn #5.
        let timedOutTransports = LockedList<InMemoryDaemonTransport>()
        let freshPool = OwoControlClientPool<InMemoryDaemonTransport> { slot, _ in
            let num = connectCount.increment()
            let hello = Self.makeHelloResult(clientId: "cli_t_\(num)")
            let tx = InMemoryDaemonTransport { env, transport in
                guard case .req(let id, let method, _) = env else { return }
                if method == "hello" {
                    try transport.enqueueInbound(.resOk(id: id, result: try encodeToJSONObject(hello)))
                    return
                }
                if num == 4 {
                    transport.failNextRead(with: OwoCtlError.timeout("simulated drop"))
                    return
                }
                try transport.enqueueInbound(.resOk(id: id, result: ["conn": .int(Int64(num))]))
            }
            timedOutTransports.append(tx)
            let client = OwoCtlClient(transport: tx, peer: Self.testPeer)
            _ = try client.handshake(HelloParams(
                role: .client,
                client: ClientIdentity(serviceId: nil, version: "2.0.0", pid: 42, instanceId: "t-\(slot)")
            ))
            return client
        }
        XCTAssertThrowsError(
            try freshPool.callService(slot: "ui", ServiceCallParams(serviceId: "frame", action: "quit"))
        ) { err in
            guard case OwoCtlError.timeout = err else {
                return XCTFail("expected timeout surfaced with 0 auto-retry, got \(err)")
            }
        }
        XCTAssertEqual(connectCount.value, 4, "timeout must NOT silently retry")
        XCTAssertTrue(try XCTUnwrap(timedOutTransports.items.first).isClosed, "timed-out transport must be closed")
        let recovered = try freshPool.callService(slot: "ui", ServiceCallParams(serviceId: "frame", action: "quit"))
        XCTAssertEqual(recovered["conn"], .int(5), "subsequent call after timeout must reconnect cleanly")

        // 4b. Mid-connect invalidation closes fresh transport and throws ECANCELED without executing body.
        final class PoolRef: @unchecked Sendable {
            let lock = NSLock()
            var pool: OwoControlClientPool<InMemoryDaemonTransport>?
        }
        let midRef = PoolRef()
        let midTxList = LockedList<InMemoryDaemonTransport>()
        let midConnectPool = OwoControlClientPool<InMemoryDaemonTransport> { _, _ in
            let hello = Self.makeHelloResult(clientId: "cli_mid")
            let tx = InMemoryDaemonTransport { env, transport in
                if case .req(let id, "hello", _) = env {
                    try transport.enqueueInbound(.resOk(id: id, result: try encodeToJSONObject(hello)))
                }
            }
            midTxList.append(tx)
            let client = OwoCtlClient(transport: tx, peer: Self.testPeer)
            _ = try client.handshake(HelloParams(
                role: .client,
                client: ClientIdentity(serviceId: nil, version: "2.0.0", pid: 42, instanceId: "mid")
            ))
            midRef.lock.withLock { midRef.pool }?.invalidate(slot: "ui")
            return client
        }
        midRef.lock.withLock { midRef.pool = midConnectPool }
        XCTAssertThrowsError(
            try midConnectPool.withClient(slot: "ui") { _ in
                XCTFail("body must NOT run after mid-connect invalidation")
            }
        ) { err in
            guard case OwoCtlError.ioError(_, let code, _) = err else {
                return XCTFail("expected ECANCELED, got \(err)")
            }
            XCTAssertEqual(code, ECANCELED)
        }
        XCTAssertTrue(try XCTUnwrap(midTxList.items.first).isClosed)

        // 5. invalidateAll(preservingSlots: ["ui"]) closes "config" while keeping "ui" warm;
        //    non-aborting invalidateAll(shutdownInFlight: false) lets an in-flight RPC finish cleanly and closes on return!
        let cfgTx = try XCTUnwrap(transportsBySlot.items.first { $0.0 == "config" }?.1)
        pool.invalidateAll(preservingSlots: ["ui"])
        XCTAssertTrue(cfgTx.isClosed)
        XCTAssertFalse(uiTx3.isClosed)

        let inFlightResult = LockedList<String>()
        let inFlightDone = expectation(description: "in-flight call finishes despite invalidateAll(shutdownInFlight: false)")
        DispatchQueue.global().async {
            if let res = try? pool.callService(slot: "ui", ServiceCallParams(serviceId: "frame", action: "slow_ui")) {
                inFlightResult.append(res["slot"]?.stringValue ?? "")
            }
            inFlightDone.fulfill()
        }
        XCTAssertEqual(uiInFlight.wait(timeout: .now() + 2.0), .success)
        pool.invalidateAll(shutdownInFlight: false)
        XCTAssertFalse(uiTx3.isClosed, "non-aborting invalidation must NOT close in-flight RPC prematurely")
        releaseUI.signal()
        wait(for: [inFlightDone], timeout: 2.0)
        XCTAssertEqual(inFlightResult.items, ["ui"], "in-flight RPC must complete cleanly after non-aborting invalidate")
        XCTAssertTrue(uiTx3.isClosed, "stale in-flight transport must close immediately upon return")

        // 6. Ancestor symlink refusal rejects symlinked socket parents AND `/tmp/.` / `/var/.` / `/tmp/./.` dot segments!
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-pool-sym-\(UUID().uuidString.prefix(8))", isDirectory: true)
        let realDir = tmpDir.appendingPathComponent("real", isDirectory: true)
        let linkDir = tmpDir.appendingPathComponent("link", isDirectory: true)
        try FileManager.default.createDirectory(at: realDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createSymbolicLink(at: linkDir, withDestinationURL: realDir)

        let symlinkedSock = linkDir.appendingPathComponent("owod.sock").path
        let unixPool = OwoRoleClientPool.unixSocket(
            socketPath: symlinkedSock,
            version: "2.0.0",
            instancePrefix: "test"
        )
        XCTAssertThrowsError(
            try unixPool.callService(ServiceCallParams(serviceId: "frame", action: "status"))
        ) { err in
            guard case OwoCtlError.symlinkRefused = err else {
                return XCTFail("expected symlinkRefused before connect, got \(err)")
            }
        }

        for dotBypass in ["/tmp/.", "/var/.", "/tmp/./.", "/tmp//./"] {
            XCTAssertThrowsError(
                try refuseSymlinksOnAncestors(dotBypass, allowRootAliasesOnTerminal: false),
                "\(dotBypass) must be rejected when allowRootAliasesOnTerminal == false"
            ) { err in
                guard case OwoCtlError.symlinkRefused = err else {
                    return XCTFail("expected symlinkRefused for \(dotBypass), got \(err)")
                }
            }
        }
        XCTAssertThrowsError(try validateSafePath("ssh://host/owod.sock")) { err in
            guard case OwoCtlError.invalidPath = err else {
                return XCTFail("expected invalidPath for URL scheme, got \(err)")
            }
        }

        // 7. OwoSharedRoleClientPoolCache(maxEntries: 1) LRU eviction must NOT abort an active in-flight RPC
        //    and must close the evicted transport immediately on return (verified via AF_UNIX socketpair).
        var sp: [Int32] = [-1, -1]
        XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &sp), 0)
        let cliFD = sp[0]
        let srvFD = sp[1]
        final class StreamRef: @unchecked Sendable {
            let lock = NSLock()
            var stream: UnixSocketStream?
        }
        let cliStreamRef = StreamRef()
        let srvReceived = DispatchSemaphore(value: 0)
        let releaseSrvReply = DispatchSemaphore(value: 0)
        let srvDone = expectation(description: "socketpair responder finished")
        DispatchQueue.global().async {
            let srvStream = UnixSocketStream(fd: srvFD, peer: Self.testPeer)
            defer {
                srvStream.close()
                srvDone.fulfill()
            }
            for _ in 0..<2 {
                guard let hdr = try? srvStream.readExact(count: FRAME_HEADER_LEN),
                      let word = try? WireCodec.readHeaderWord(hdr),
                      let len = try? WireCodec.validateJsonFrameHeader(word),
                      let body = try? srvStream.readExact(count: len),
                      let env = try? WireCodec.decodePayload(body),
                      case .req(let reqId, let method, _) = env
                else {
                    break
                }
                if method == "hello" {
                    if let helloObj = try? encodeToJSONObject(Self.makeHelloResult(clientId: "cli_cache_a")),
                       let reply = try? WireCodec.encodeEnvelope(.resOk(id: reqId, result: helloObj))
                    {
                        try? srvStream.writeAll(reply)
                    }
                    continue
                }
                srvReceived.signal()
                _ = releaseSrvReply.wait(timeout: .now() + 2.0)
                if let reply = try? WireCodec.encodeEnvelope(.resOk(id: reqId, result: ["evicted_ok": .bool(true)])) {
                    try? srvStream.writeAll(reply)
                }
                break
            }
        }

        let cache = OwoSharedRoleClientPoolCache(maxEntries: 1) { path in
            OwoRoleClientPool { _, _ in
                if path == "/tmp/cache-a.sock" {
                    let s = UnixSocketStream(fd: cliFD, peer: Self.testPeer)
                    cliStreamRef.lock.withLock { cliStreamRef.stream = s }
                    let client = OwoCtlClient(transport: s, peer: Self.testPeer)
                    _ = try client.handshake(HelloParams(
                        role: .client,
                        client: ClientIdentity(serviceId: nil, version: "2.0.0", pid: 42, instanceId: "cache-a")
                    ))
                    return client
                }
                var dummy: [Int32] = [-1, -1]
                _ = Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &dummy)
                _ = Darwin.close(dummy[1])
                return OwoCtlClient(transport: UnixSocketStream(fd: dummy[0], peer: Self.testPeer), peer: Self.testPeer)
            }
        }
        let poolA = try cache.pool(for: "/tmp/cache-a.sock")
        let rpcResult = LockedList<Bool>()
        let rpcDone = expectation(description: "in-flight poolA RPC completed despite LRU eviction")
        DispatchQueue.global().async {
            if let res = try? poolA.callService(slot: "ui", ServiceCallParams(serviceId: "frame", action: "quit")) {
                rpcResult.append(res["evicted_ok"] == .bool(true))
            }
            rpcDone.fulfill()
        }
        XCTAssertEqual(srvReceived.wait(timeout: .now() + 2.0), .success)
        // Evict poolA by requesting a second distinct socket path with maxEntries == 1.
        _ = try cache.pool(for: "/tmp/cache-b.sock")
        releaseSrvReply.signal()
        wait(for: [rpcDone, srvDone], timeout: 2.0)
        XCTAssertEqual(rpcResult.items, [true], "LRU eviction must NOT send SHUT_RDWR to an active in-flight RPC")
        XCTAssertEqual(cliStreamRef.lock.withLock { cliStreamRef.stream?.fd }, -1, "evicted in-flight transport must close immediately upon return")
        cache.invalidateAll()
    }

    // MARK: 6. WakePipe FD-pinning, raw wakeFd POLLHUP, hasBufferedEvents & socketpair setTimeout(0)

    func testWaitForEventUsesWakePipePinningPreservesSimultaneousWakeAndWakesOnConcurrentClose() throws {
        var pair: [Int32] = [-1, -1]
        XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &pair), 0)
        let serverFD = pair[1]
        defer { _ = Darwin.close(serverFD) }

        let stream = UnixSocketStream(fd: pair[0], peer: Self.testPeer)
        XCTAssertThrowsError(try stream.setTimeout(ms: 0)) { err in
            guard case OwoCtlError.invalidParams = err else {
                return XCTFail("expected invalidParams for setTimeout(ms: 0), got \(err)")
            }
        }
        let client = OwoCtlClient(transport: stream, peer: Self.testPeer)
        let host = OwoDaemonHost(client: client, hello: Self.makeHelloResult(), cursor: SyncCursor.fromHello(1))
        defer { host.close() }

        let wakePipe = try WakePipe()
        defer { wakePipe.close() }

        // 1. Simultaneous socket frame + wakePipe.signal() returns the frame AND preserves the wake byte.
        let reqBytes = try WireCodec.encodeEnvelope(.req(id: 77, method: "service.call", params: ["action": .string("status")]))
        reqBytes.withUnsafeBytes { raw in
            _ = Darwin.write(serverFD, raw.baseAddress, raw.count)
        }
        wakePipe.signal()

        let first = try host.waitForEvent(timeoutMs: 200, wakePipe: wakePipe)
        guard case .request(77, "service.call", _)? = first else {
            return XCTFail("expected request 77, got \(String(describing: first))")
        }
        // Preserved wake byte wakes the very next 0 ms wait immediately (not timedOut).
        let wakeupsBefore = host.wakeups
        let second = try host.waitForEvent(timeoutMs: 0, wakePipe: wakePipe)
        XCTAssertNil(second)
        XCTAssertEqual(host.wakeups, wakeupsBefore + 1, "preserved wake byte must deliver on next waitForEvent")
        // Third 0 ms wait confirms the wake byte was drained (no busy spin).
        let third = try host.waitForEvent(timeoutMs: 0, wakePipe: wakePipe)
        XCTAssertNil(third)
        XCTAssertEqual(host.wakeups, wakeupsBefore + 1, "drained wake byte must NOT re-trigger")

        // 2. Concurrent WakePipe.close() wakes blocked 0 Hz waitForEvent cleanly with EBADF (FD-pinned).
        let closingPipe = try WakePipe()
        let started = DispatchSemaphore(value: 0)
        let errBox = LockedList<String>()
        let done = expectation(description: "waitForEvent exited on WakePipe.close()")
        DispatchQueue.global().async {
            started.signal()
            do {
                _ = try host.waitForEvent(timeoutMs: -1, wakePipe: closingPipe)
            } catch OwoCtlError.ioError(_, let code, _) where code == EBADF {
                errBox.append("EBADF")
            } catch {
                errBox.append("\(error)")
            }
            done.fulfill()
        }
        XCTAssertEqual(started.wait(timeout: .now() + 1.0), .success)
        Thread.sleep(forTimeInterval: 0.04)
        closingPipe.close()
        wait(for: [done], timeout: 1.0)
        XCTAssertEqual(errBox.items, ["EBADF"])

        // 3. Raw wakeFd write-end closed -> EBADF (zero POLLHUP busy spin).
        var rawPipe: [Int32] = [-1, -1]
        XCTAssertEqual(Darwin.pipe(&rawPipe), 0)
        defer { _ = Darwin.close(rawPipe[0]) }
        _ = Darwin.close(rawPipe[1])
        XCTAssertThrowsError(try host.waitForEvent(timeoutMs: -1, wakeFd: rawPipe[0])) { err in
            guard case OwoCtlError.ioError(_, let code, _) = err else {
                return XCTFail("expected EBADF on closed raw wakeFd write-end, got \(err)")
            }
            XCTAssertEqual(code, EBADF)
        }

        // 4. Buffered host.pending event prevents false onPollWait in OwoDaemonLifecycle.waitForEvent.
        let (memHost, _) = try connectInMemoryHost(onRequest: { id, _, _, transport in
            try transport.enqueueInbound(.notify(method: "state.delta", seq: 2, tsMs: 100, params: ["hub_epoch": .uint(1)]))
            try transport.enqueueInbound(.resOk(id: id, result: ["ok": .bool(true)]))
        })
        let memLifecycle = try OwoDaemonLifecycle<InMemoryDaemonTransport>(seed: 3)
        memLifecycle.adoptConnectedHost(memHost)
        _ = try memHost.call(method: "service.discover", params: [:])
        XCTAssertTrue(memHost.hasBufferedEvents, "interleaved notify drained during host.call must be buffered")
        let pollWaits = LockedCounter()
        let buffered = try memLifecycle.waitForEvent(timeoutMs: -1, onPollWait: { _ in pollWaits.increment() })
        guard case .notify("state.delta", 2, _, _, .accepted)? = buffered else {
            return XCTFail("expected buffered state.delta, got \(String(describing: buffered))")
        }
        XCTAssertEqual(pollWaits.value, 0, "onPollWait must NOT fire when host.pending already holds an event")
    }

    // MARK: 7. Zero-AppKit / Zero-Network Architecture Guard on `OwoCtlSwift` & `SafePathPolicy`

    func testOwoCtlSwiftRemainsStrictlyZeroAppKitAndZeroNetwork() throws {
        let sdkRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let dir = sdkRoot.appendingPathComponent("Sources/OwoCtlSwift", isDirectory: true)
        let files = try FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil)
            .filter { $0.pathExtension == "swift" }
        XCTAssertFalse(files.isEmpty)

        let forbidden = [
            "import AppKit",
            "import Cocoa",
            "import SwiftUI",
            "NSApplication",
            "NSWorkspace",
            "URLSession",
            "NWConnection",
            "import Network",
            "CFNetwork",
            "CFSocket",
            "CFStreamCreatePairWithSocketToHost",
        ]
        for file in files {
            let source = try String(contentsOf: file, encoding: .utf8)
            for token in forbidden {
                XCTAssertFalse(
                    source.contains(token),
                    "OwoCtlSwift/\(file.lastPathComponent) must not contain '\(token)'"
                )
            }
        }

        let safePathSource = try String(
            contentsOf: sdkRoot.appendingPathComponent("Sources/OwoKit/SafePathPolicy.swift"),
            encoding: .utf8
        )
        XCTAssertFalse(
            safePathSource.contains("Darwin.lstat"),
            "OwoKit/SafePathPolicy.swift must delegate POSIX symlink enforcement to OwoCtlSwift"
        )
    }
}
