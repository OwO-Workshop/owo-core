import XCTest
@testable import OwoCtlSwift

final class ReconnectMachineTests: XCTestCase {
    func testBackoffProgressionAndCapsWithin250msTo10sJitteredBounds() {
        var machine = ReconnectMachine(config: BackoffConfig(), seed: 0xDEAD_BEEF_1234_5678)
        XCTAssertEqual(machine.state, .disconnected)
        XCTAssertEqual(machine.attempt, 0)

        // Expected nominal bases: 250, 500, 1000, 2000, 4000, 8000, 10000, 10000, ...
        let expectedBases: [UInt64] = [250, 500, 1_000, 2_000, 4_000, 8_000, 10_000, 10_000, 10_000]
        for (idx, base) in expectedBases.enumerated() {
            let delay = machine.onFailure()
            let span = (base * 25) / 100
            let minBound = max(base - span, 1)
            let maxBound = min(base + span, 10_000)

            XCTAssertGreaterThanOrEqual(delay, minBound, "attempt \(idx + 1) below min bound")
            XCTAssertLessThanOrEqual(delay, maxBound, "attempt \(idx + 1) above max bound")
            XCTAssertEqual(machine.attempt, UInt32(idx + 1))
            XCTAssertEqual(
                machine.state,
                .waitingBackoff(attempt: UInt32(idx + 1), delayMs: delay)
            )
        }

        // Successful reconnect resets attempt counter back to 0.
        machine.onConnectStart()
        XCTAssertEqual(machine.state, .connecting)
        machine.onTransportConnected()
        XCTAssertEqual(machine.state, .handshaking)
        machine.onHandshakeComplete()
        XCTAssertEqual(machine.state, .connected)
        XCTAssertEqual(machine.attempt, 0)

        // Next failure restarts at initial 250 ms +/- 25% (188..=312 ms).
        let resetDelay = machine.onFailure()
        XCTAssertGreaterThanOrEqual(resetDelay, 188)
        XCTAssertLessThanOrEqual(resetDelay, 312)
        XCTAssertEqual(machine.attempt, 1)
    }

    func testDeterministicSeededReplayAndZeroSeedHandling() {
        var m1 = ReconnectMachine(config: BackoffConfig(), seed: 0x1234_5678_9ABC_DEF0)
        var m2 = ReconnectMachine(config: BackoffConfig(), seed: 0x1234_5678_9ABC_DEF0)
        var mDifferent = ReconnectMachine(config: BackoffConfig(), seed: 0x0FED_CBA9_8765_4321)

        var seq1: [UInt64] = []
        var seq2: [UInt64] = []
        var seqDiff: [UInt64] = []
        for _ in 0..<12 {
            seq1.append(m1.onFailure())
            seq2.append(m2.onFailure())
            seqDiff.append(mDifferent.onFailure())
        }
        XCTAssertEqual(seq1, seq2, "identical seeds must produce identical backoff schedules")
        XCTAssertNotEqual(seq1, seqDiff, "distinct seeds should diverge")

        // Seed == 0 falls back cleanly to non-zero golden ratio constant (matches Rust).
        var z1 = ReconnectMachine(config: BackoffConfig(), seed: 0)
        var z2 = ReconnectMachine(config: BackoffConfig(), seed: 0x9E37_79B9_7F4A_7C15)
        for _ in 0..<8 {
            XCTAssertEqual(z1.onFailure(), z2.onFailure())
        }
    }

    func testSecurityErrorsEnterTerminalSecurityHaltedAndNeverEscape() {
        let securityErrors: [OwoCtlError] = [
            .insecurePermissions(
                path: "/var/run/owod.sock",
                mode: 0o644,
                uid: 501,
                expectedUid: 501,
                reason: "group/world bits set"
            ),
            .symlinkRefused("/var/run/owod.sock"),
            .peerUidMismatch(peerUid: 502, expectedUid: 501),
            .peerAuth("invalid Team-ID signature"),
            .remoteError(ErrorObject(code: .unauthorized, message: "peer denied")),
            .remoteError(ErrorObject(code: .ptyAncestryDenied, message: "pty ancestor denied")),
        ]

        for error in securityErrors {
            XCTAssertTrue(isSecurityError(error), "expected security error for \(error)")

            var machine = ReconnectMachine(config: BackoffConfig(), seed: 0x1234)
            machine.onConnectStart()
            XCTAssertNil(machine.onError(error))
            XCTAssertEqual(machine.state, .securityHalted)
            XCTAssertTrue(machine.isSecurityHalted)
            XCTAssertEqual(machine.attempt, 0)

            // Terminal invariant: no subsequent call may escape `.securityHalted` or schedule retries.
            machine.onConnectStart()
            XCTAssertEqual(machine.state, .securityHalted)
            machine.onTransportConnected()
            XCTAssertEqual(machine.state, .securityHalted)
            machine.onHandshakeComplete()
            XCTAssertEqual(machine.state, .securityHalted)
            machine.onDirEvent()
            XCTAssertEqual(machine.state, .securityHalted)
            XCTAssertEqual(machine.onFailure(), 0)
            XCTAssertEqual(machine.state, .securityHalted)
            XCTAssertEqual(machine.attempt, 0)
            XCTAssertNil(
                machine.onError(.ioError(context: "connect", code: ECONNREFUSED, message: "refused"))
            )
            XCTAssertEqual(machine.state, .securityHalted)
            XCTAssertNil(machine.nextWakeJitterMs())
        }
    }

    func testTransientErrorsScheduleBackoffAndZeroMaxMsClampsSafely() {
        let transientErrors: [OwoCtlError] = [
            .ioError(context: "connect", code: ECONNREFUSED, message: "connection refused"),
            .timeout("handshake timed out"),
            .invalidFrame("truncated"),
            .remoteError(ErrorObject(code: .unavailable, message: "hub restarting")),
        ]

        var machine = ReconnectMachine(config: BackoffConfig(), seed: 0xCAFE)
        for (idx, err) in transientErrors.enumerated() {
            XCTAssertFalse(isSecurityError(err))
            let delay = machine.onError(err)
            XCTAssertNotNil(delay, "transient error \(err) must schedule backoff")
            XCTAssertFalse(machine.isSecurityHalted)
            XCTAssertEqual(machine.attempt, UInt32(idx + 1))
            if case .waitingBackoff(let attempt, _) = machine.state {
                XCTAssertEqual(attempt, UInt32(idx + 1))
            } else {
                XCTFail("expected waitingBackoff state, got \(machine.state)")
            }
        }

        // `onDirEvent` cancels waitingBackoff -> disconnected.
        machine.onDirEvent()
        XCTAssertEqual(machine.state, .disconnected)

        // Zero `initialMs` / `maxMs` clamps cleanly to 1 ms without trapping.
        var zeroCfg = ReconnectMachine(
            config: BackoffConfig(initialMs: 0, maxMs: 0, jitterPct: 25),
            seed: 42
        )
        XCTAssertEqual(zeroCfg.onFailure(), 1)
    }

    func testWakeJitterIsDeterministicAndBounded50To300ms() {
        var m1 = ReconnectMachine(config: BackoffConfig(), seed: 0xBEEF_5030)
        var m2 = ReconnectMachine(config: BackoffConfig(), seed: 0xBEEF_5030)

        var minSeen: UInt64 = .max
        var maxSeen: UInt64 = 0
        for _ in 0..<1_000 {
            guard let d1 = m1.nextWakeJitterMs(), let d2 = m2.nextWakeJitterMs() else {
                XCTFail("expected non-nil wake jitter")
                return
            }
            XCTAssertEqual(d1, d2)
            XCTAssertGreaterThanOrEqual(d1, wakeJitterMinMs)
            XCTAssertLessThanOrEqual(d1, wakeJitterMaxMs)
            minSeen = min(minSeen, d1)
            maxSeen = max(maxSeen, d1)
        }
        XCTAssertLessThan(minSeen, 100)
        XCTAssertGreaterThan(maxSeen, 250)
    }
}
