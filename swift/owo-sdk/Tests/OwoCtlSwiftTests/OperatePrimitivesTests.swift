import Foundation
@testable import OwoCtlSwift
import XCTest

final class OperatePrimitivesTests: XCTestCase {
    func testCanonicalJsonDigestIsOrderIndependentAndMatchesSha256() throws {
        let a: [String: JSONValue] = [
            "z": .uint(2),
            "a": .object(["b": .bool(true), "a": .string("hi")]),
        ]
        let b: [String: JSONValue] = [
            "a": .object(["a": .string("hi"), "b": .bool(true)]),
            "z": .uint(2),
        ]
        let bytesA = try CanonicalJSON.encodeBytes(.object(a))
        let bytesB = try CanonicalJSON.encodeBytes(.object(b))
        XCTAssertEqual(bytesA, bytesB)
        XCTAssertEqual(String(data: bytesA, encoding: .utf8), #"{"a":{"a":"hi","b":true},"z":2}"#)
        XCTAssertEqual(try CanonicalJSON.argsDigest(a), try CanonicalJSON.argsDigest(b))
        XCTAssertEqual(try CanonicalJSON.argsDigest(a).count, 64)
    }

    func testIdempotencyKeyGenerationAndAutoAttachPreservesExplicitKey() throws {
        let key1 = OwoIdempotency.generateKey(prefix: "Swift/Test")
        let key2 = OwoIdempotency.generateKey(prefix: "Swift/Test")
        XCTAssertNotEqual(key1, key2)
        XCTAssertTrue(key1.hasPrefix("ik_swift_test_"))
        try OwoIdempotency.validateKey(key1)

        let base = ServiceCallParams(serviceId: "frame", action: "snap", arguments: ["preset": .string("left")])
        let auto = base.withAutoIdempotencyKey(prefix: "frame")
        XCTAssertNotNil(auto.idempotencyKey)

        let explicit = ServiceCallParams(
            serviceId: "frame",
            action: "snap",
            arguments: ["preset": .string("left")],
            idempotencyKey: "caller-key-1",
            approvalToken: "apr_0123456789abcdef"
        )
        XCTAssertEqual(explicit.withAutoIdempotencyKey(prefix: "frame").idempotencyKey, "caller-key-1")
        try explicit.validate()

        let framed = try WireCodec.encodeServiceCallRequest(id: 1, params: explicit)
        let decoded = try WireCodec.decodePayload(Data(framed.dropFirst(4)))
        guard case .req(_, _, let wireParams) = decoded else {
            return XCTFail("expected req")
        }
        XCTAssertEqual(wireParams["idempotency_key"]?.stringValue, "caller-key-1")
        XCTAssertEqual(wireParams["approval_token"]?.stringValue, "apr_0123456789abcdef")
    }

    func testIdempotencyTableReplaysOkRejectsConflictAbortsApprovalAndEvicts() throws {
        let table = IdempotencyTable(capacity: 2, ttlMs: 1_000)
        var effects = 0
        let call = try ForwardedServiceCall.fromParamsMap([
            "service_id": .string("frame"),
            "action": .string("snap"),
            "arguments": .object(["preset": .string("left")]),
            "idempotency_key": .string("k1"),
            "caller_pid": .int(42),
            "caller_role": .string("client"),
        ])

        let first = table.runCall(call, nowMonoMs: 100) { _ in
            effects += 1
            return .success(["snapped": .bool(true), "count": .int(Int64(effects))])
        }
        XCTAssertEqual(try first.get()["count"]?.intValue, 1)

        // Exact retry replays cached response with 0 duplicate effects.
        let retry = table.runCall(call, nowMonoMs: 200) { _ in
            effects += 1
            return .success(["snapped": .bool(true), "count": .int(Int64(effects))])
        }
        XCTAssertEqual(try retry.get()["count"]?.intValue, 1)
        XCTAssertEqual(effects, 1)

        // Conflicting arguments with same key fail closed with CONFLICT and 0 effects.
        let conflictCall = try ForwardedServiceCall.fromParamsMap([
            "service_id": .string("frame"),
            "action": .string("snap"),
            "arguments": .object(["preset": .string("right")]),
            "idempotency_key": .string("k1"),
            "caller_pid": .int(42),
            "caller_role": .string("client"),
        ])
        let conflictRes = table.runCall(conflictCall, nowMonoMs: 250) { _ in
            effects += 1
            return .success([:])
        }
        guard case .failure(let conflictErr) = conflictRes else {
            return XCTFail("expected conflict")
        }
        XCTAssertEqual(conflictErr.code, .conflict)
        XCTAssertEqual(effects, 1)

        // ApprovalRequired aborts reservation so approved retry executes cleanly.
        let gatedCall = try ForwardedServiceCall.fromParamsMap([
            "service_id": .string("frame"),
            "action": .string("quit"),
            "arguments": .object([:]),
            "idempotency_key": .string("k-gated"),
            "caller_pid": .int(42),
            "caller_role": .string("client"),
        ])
        let gated1 = table.runCall(gatedCall, nowMonoMs: 300) { _ in
            .failure(ErrorObject(code: .approvalRequired, message: "needs approval"))
        }
        guard case .failure(let gatedErr) = gated1, gatedErr.code == .approvalRequired else {
            return XCTFail("expected approvalRequired")
        }
        let gated2 = table.runCall(gatedCall, nowMonoMs: 310) { _ in
            effects += 1
            return .success(["quit": .bool(true)])
        }
        XCTAssertEqual(try gated2.get()["quit"]?.boolValue, true)
        XCTAssertEqual(effects, 2)
    }

    func testConfigApplyTrackerKeepsPreviousRevOnApplyError() throws {
        var tracker = ConfigApplyTracker()
        _ = tracker.recordApplied(rev: 7)
        XCTAssertEqual(tracker.appliedConfigRev, 7)
        XCTAssertNil(tracker.configApplyError)

        _ = tracker.recordApplyError(attemptedRev: 8, errorMessage: "invalid\nvalue")
        XCTAssertEqual(tracker.appliedConfigRev, 7)
        XCTAssertEqual(tracker.failedConfigRev, 8)
        XCTAssertEqual(tracker.configApplyError, "invalid value")

        let pub = try tracker.statePublishParams(serviceId: "frame")
        XCTAssertEqual(pub.key, "frame.applied_config")
        XCTAssertEqual(pub.payload["applied_config_rev"]?.uintValue, 7)
        XCTAssertEqual(pub.payload["failed_config_rev"]?.uintValue, 8)
        XCTAssertEqual(pub.payload["config_apply_error"]?.stringValue, "invalid value")

        _ = tracker.recordApplied(rev: 9)
        XCTAssertEqual(tracker.appliedConfigRev, 9)
        XCTAssertNil(tracker.failedConfigRev)
        XCTAssertNil(tracker.configApplyError)
    }

    func testSyncCursorLogExclusionReconnectAndSnapshotClear() {
        var cursor = SyncCursor.fromHello(3)
        XCTAssertEqual(cursor.observeNotify(method: "state.delta", seq: 10, params: ["hub_epoch": .uint(3)]), .accepted)
        XCTAssertEqual(cursor.lastSeenSeq, 10)
        // log.record rowids must never advance bus lastSeenSeq.
        XCTAssertEqual(cursor.observeNotify(method: "log.record", seq: 999, params: [:]), .accepted)
        XCTAssertEqual(cursor.lastSeenSeq, 10)
        XCTAssertEqual(cursor.sinceSeqForEpoch(3), 10)

        // Same-epoch reconnect keeps sinceSeq.
        XCTAssertEqual(cursor.onReconnect(3), .accepted)
        XCTAssertEqual(cursor.sinceSeqForEpoch(3), 10)

        // Lagged event sets resyncRequired and suppresses sinceSeq until snapshot clears it.
        XCTAssertEqual(cursor.observeNotify(method: "event.lagged", seq: nil, params: [:]), .resyncRequired)
        XCTAssertTrue(cursor.needsResync)
        XCTAssertNil(cursor.sinceSeqForEpoch(3))

        cursor.observeSnapshot(hubEpoch: 3, seq: 25)
        XCTAssertFalse(cursor.needsResync)
        XCTAssertEqual(cursor.sinceSeqForEpoch(3), 25)

        // Epoch rollover clears lastSeenSeq and requires resync.
        XCTAssertEqual(cursor.onReconnect(4), .resyncRequired)
        XCTAssertEqual(cursor.hubEpoch, 4)
        XCTAssertNil(cursor.lastSeenSeq)
        XCTAssertNil(cursor.sinceSeqForEpoch(4))
    }

    func testRatchetOperateReviewFixesTtlNonAsciiCrossPidInFlightAndApprovalStore() throws {
        // F-18: reject non-ASCII & BiDi U+202E in validateKey.
        XCTAssertThrowsError(try OwoIdempotency.validateKey("ik_bad_\u{202E}1"))
        XCTAssertThrowsError(try OwoIdempotency.validateKey("ik_café"))

        // Ponytail #11: runCall respects injected nowMonoMs on completion so TTL expires cleanly.
        let table = IdempotencyTable(capacity: 2, ttlMs: 1_000)
        var calls = 0
        let c1 = try ForwardedServiceCall.fromParamsMap([
            "service_id": .string("macros"),
            "action": .string("set_paused"),
            "arguments": .object(["paused": .bool(true)]),
            "idempotency_key": .string("ik_ttl_1"),
            "caller_pid": .int(1001),
            "caller_role": .string("client"),
        ])
        _ = table.runCall(c1, nowMonoMs: 100) { _ in
            calls += 1
            return .success(["n": .int(Int64(calls))])
        }
        XCTAssertEqual(calls, 1)

        // F-08: distinct caller_pid with same role=client deduplicates within TTL.
        let c1OtherPid = try ForwardedServiceCall.fromParamsMap([
            "service_id": .string("macros"),
            "action": .string("set_paused"),
            "arguments": .object(["paused": .bool(true)]),
            "idempotency_key": .string("ik_ttl_1"),
            "caller_pid": .int(2002),
            "caller_role": .string("client"),
        ])
        let replay = table.runCall(c1OtherPid, nowMonoMs: 200) { _ in
            calls += 1
            return .success(["n": .int(Int64(calls))])
        }
        XCTAssertEqual(try replay.get()["n"]?.intValue, 1)
        XCTAssertEqual(calls, 1)

        // Past TTL (nowMonoMs = 2_000 > 100 + 1_000) re-executes cleanly.
        let afterTtl = table.runCall(c1, nowMonoMs: 2_000) { _ in
            calls += 1
            return .success(["n": .int(Int64(calls))])
        }
        XCTAssertEqual(try afterTtl.get()["n"]?.intValue, 2)
        XCTAssertEqual(calls, 2)

        // F-13: InFlight reservations are never evicted even when capacity is full.
        let cap1 = IdempotencyTable(capacity: 1, ttlMs: 60_000)
        let r1 = cap1.begin(caller: OwoCallerIdentity(role: .client), action: "a", idempotencyKey: "k1", arguments: [:], nowMonoMs: 10)
        guard case .execute(let res1) = r1 else { return XCTFail("expected execute r1") }
        let r2 = cap1.begin(caller: OwoCallerIdentity(role: .client), action: "a", idempotencyKey: "k2", arguments: [:], nowMonoMs: 20)
        guard case .execute(let res2) = r2 else { return XCTFail("expected execute r2") }
        let dup1 = cap1.begin(caller: OwoCallerIdentity(role: .client), action: "a", idempotencyKey: "k1", arguments: [:], nowMonoMs: 30)
        guard case .inFlight = dup1 else { return XCTFail("k1 must remain inFlight, never evicted") }
        cap1.abort(res1)
        cap1.abort(res2)

        // H5 / M4: unrelated rev never clears active error, and ANSI CSI is stripped.
        var tracker = ConfigApplyTracker()
        _ = tracker.recordApplied(rev: 5)
        _ = tracker.recordApplyError(attemptedRev: 6, errorMessage: "\u{1B}[31mbad\u{1B}[0m cfg")
        XCTAssertEqual(tracker.configApplyError, "bad cfg")
        XCTAssertFalse(tracker.recordUnrelatedRevIfClean(rev: 7))
        XCTAssertEqual(tracker.appliedConfigRev, 5)
        XCTAssertEqual(tracker.configApplyError, "bad cfg")

        // BR-04: OwoApprovalStore transitions pending -> approved atomically under 0700/0600.
        let tmpDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("owo-apr-test-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let aprId = "apr_0123456789abcdef0123456789abcdef"
        let recURL = tmpDir.appendingPathComponent("\(aprId).json")
        let pendingJSON = #"{"approval_id":"apr_0123456789abcdef0123456789abcdef","status":"pending"}"#
        try Data(pendingJSON.utf8).write(to: recURL)
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: recURL.path)
        try OwoApprovalStore.approvePendingRecord(approvalsDir: tmpDir, approvalId: aprId)
        let updated = try JSONDecoder().decode([String: JSONValue].self, from: Data(contentsOf: recURL))
        XCTAssertEqual(updated["status"]?.stringValue, "approved")
    }
}
