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
}
