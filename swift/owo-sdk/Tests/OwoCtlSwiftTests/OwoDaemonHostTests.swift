import Darwin
import Foundation
@testable import OwoCtlSwift
import XCTest

final class OwoDaemonHostTests: XCTestCase {
    func testSyncCursorEpochRolloverRequiresResync() {
        var cursor = SyncCursor.fromHello(1)
        XCTAssertEqual(
            cursor.observeNotify(method: "state.delta", seq: 1, params: ["hub_epoch": .uint(1)]),
            .accepted
        )
        XCTAssertEqual(
            cursor.observeNotify(method: "state.delta", seq: 2, params: ["hub_epoch": .uint(2)]),
            .resyncRequired
        )
        XCTAssertTrue(cursor.resyncRequired)
    }

    func testZeroHzIdleRecordsNoTimerWakeupsAndWakesOnPipe() throws {
        var fds: [Int32] = [-1, -1]
        XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &fds), 0)
        defer {
            _ = Darwin.close(fds[0])
            _ = Darwin.close(fds[1])
        }

        let peer = VerifiedPeer(
            euid: Darwin.geteuid(),
            egid: Darwin.getegid(),
            pid: Darwin.getpid(),
            pidversion: 1,
            auditToken: .zero,
            codeSigning: nil
        )
        let stream = UnixSocketStream(fd: fds[0], peer: peer)
        let client = OwoCtlClient(transport: stream, peer: peer)
        let hello = HelloResult(daemonVersion: "2.0.0", sessionId: "ses_0123456789abcdef", hubEpoch: 1)
        let host = OwoDaemonHost(client: client, hello: hello, cursor: SyncCursor.fromHello(1))
        var wakeFDs: [Int32] = [-1, -1]
        XCTAssertEqual(Darwin.pipe(&wakeFDs), 0)
        defer {
            _ = Darwin.close(wakeFDs[0])
            _ = Darwin.close(wakeFDs[1])
        }

        let started = Date()
        let waiter = expectation(description: "idle wait woke")
        let wakeReadFD = wakeFDs[0]
        DispatchQueue.global().async {
            _ = try? host.waitForEvent(timeoutMs: -1, wakeFd: wakeReadFD)
            waiter.fulfill()
        }
        Thread.sleep(forTimeInterval: 5.0)
        XCTAssertEqual(host.wakeups, 0, "idle host must not record timer wakeups before a signal")
        var byte: UInt8 = 1
        XCTAssertEqual(Darwin.write(wakeFDs[1], &byte, 1), 1)
        wait(for: [waiter], timeout: 1.0)
        XCTAssertEqual(host.wakeups, 1)
        XCTAssertLessThan(Date().timeIntervalSince(started), 5.50)
        host.close()
    }

    func testFullDuplexCallBuffersInterleavedInboundRequest() throws {
        var fds: [Int32] = [-1, -1]
        XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &fds), 0)
        let serverFD = fds[1]
        defer { _ = Darwin.close(serverFD) }

        let peer = VerifiedPeer(
            euid: Darwin.geteuid(),
            egid: Darwin.getegid(),
            pid: Darwin.getpid(),
            pidversion: 1,
            auditToken: .zero,
            codeSigning: nil
        )
        let stream = UnixSocketStream(fd: fds[0], peer: peer)
        let client = OwoCtlClient(transport: stream, peer: peer)
        let hello = HelloResult(daemonVersion: "2.0.0", sessionId: "ses_0123456789abcdef", hubEpoch: 1)
        let host = OwoDaemonHost(client: client, hello: hello, cursor: SyncCursor.fromHello(1))

        let serverDone = expectation(description: "server interleaved request then reply")
        DispatchQueue.global().async {
            defer { serverDone.fulfill() }
            guard let req = try? Self.readFrame(fd: serverFD) else { return }
            guard case .control(.req(let id, let method, _)) = req, method == "state.get" else { return }
            let inbound = WireEnvelope.req(id: 99, method: "service.call", params: ["action": .string("status")])
            _ = try? Self.writeFrame(fd: serverFD, envelope: inbound)
            let reply = WireEnvelope.resOk(id: id, result: ["ok": .bool(true)])
            _ = try? Self.writeFrame(fd: serverFD, envelope: reply)
        }

        let result = try host.call(method: "state.get", params: [:])
        XCTAssertEqual(result["ok"]?.boolValue, true)
        let event = try host.waitForEvent(timeoutMs: 200)
        guard let event, case .request(let id, let method, _) = event else {
            return XCTFail("expected buffered inbound service.call, got \(String(describing: event))")
        }
        XCTAssertEqual(id, 99)
        XCTAssertEqual(method, "service.call")
        wait(for: [serverDone], timeout: 1.0)
        host.close()
    }

    func testGoldenConflictCleanExitDoesNotRetryOrEscalateBackoff() {
        let conflict = OwoCtlError.remoteError(
            ErrorObject(code: .conflict, message: "service_id already registered")
        )
        XCTAssertTrue(isConflictError(conflict))
        var machine = ReconnectMachine(config: BackoffConfig(), seed: 9)
        machine.onConnectStart()
        machine.onHandshakeComplete()
        XCTAssertNil(machine.onError(conflict))
        XCTAssertEqual(machine.attempt, 0)
        XCTAssertFalse(machine.isSecurityHalted)
        XCTAssertEqual(machine.state, .disconnected)
    }

    func testGoldenHubDrainingJitteredReconnectDoesNotEscalateBackoff() throws {
        var fds: [Int32] = [-1, -1]
        XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &fds), 0)
        let serverFD = fds[1]
        defer { _ = Darwin.close(serverFD) }

        let host = try Self.makeHost(clientFD: fds[0])
        let serverDone = expectation(description: "server sent hub.draining")
        DispatchQueue.global().async {
            defer { serverDone.fulfill() }
            let notify = WireEnvelope.notify(
                method: "hub.draining",
                seq: nil,
                tsMs: nil,
                params: ["reconnect_after_ms": .uint(85)]
            )
            _ = try? Self.writeFrame(fd: serverFD, envelope: notify)
        }

        let event = try host.waitForEvent(timeoutMs: 500)
        guard let event, case .exit(let reason) = event else {
            return XCTFail("expected hub.draining exit, got \(String(describing: event))")
        }
        XCTAssertEqual(reason, "hub.draining")
        XCTAssertEqual(host.lastHubDrainingReconnectMs, 85)

        var machine = ReconnectMachine(config: BackoffConfig(), seed: 11)
        machine.onConnectStart()
        machine.onHandshakeComplete()
        XCTAssertEqual(machine.attempt, 0)
        let waitMs = machine.onHubDraining(reconnectAfterMs: host.lastHubDrainingReconnectMs)
        XCTAssertGreaterThanOrEqual(waitMs, 85 + wakeJitterMinMs)
        XCTAssertLessThanOrEqual(waitMs, 85 + wakeJitterMaxMs)
        XCTAssertEqual(machine.attempt, 0)
        wait(for: [serverDone], timeout: 1.0)
        host.close()
    }

    func testGoldenScmRightsStreamOpenPreservesFramingBoundary() throws {
        var fds: [Int32] = [-1, -1]
        XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &fds), 0)
        let serverFD = fds[1]
        defer { _ = Darwin.close(serverFD) }

        let host = try Self.makeHost(clientFD: fds[0])
        let serverDone = expectation(description: "server interleaved stream.open + SCM_RIGHTS")
        DispatchQueue.global().async {
            defer { serverDone.fulfill() }
            guard let req = try? Self.readFrame(fd: serverFD) else { return }
            guard case .control(.req(let id, let method, _)) = req, method == "state.get" else { return }
            let streamID: UInt32 = 42
            let notify = WireEnvelope.notify(
                method: "stream.open",
                seq: nil,
                tsMs: nil,
                params: [
                    "stream_id": .uint(UInt64(streamID)),
                    "purpose": .string("pty.io"),
                    "transport": .string("fd"),
                    "fd_kind": .string("socket"),
                ]
            )
            _ = try? Self.writeFrame(fd: serverFD, envelope: notify)
            var pair: [Int32] = [-1, -1]
            guard Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &pair) == 0 else { return }
            defer {
                _ = Darwin.close(pair[0])
                _ = Darwin.close(pair[1])
            }
            _ = try? StreamFdHandoff.send(sockFD: serverFD, streamID: streamID, fd: pair[0])
            let reply = WireEnvelope.resOk(id: id, result: ["aligned": .bool(true)])
            _ = try? Self.writeFrame(fd: serverFD, envelope: reply)
        }

        let result = try host.call(method: "state.get", params: [:])
        XCTAssertEqual(result["aligned"]?.boolValue, true)
        wait(for: [serverDone], timeout: 1.0)
        host.close()
    }

    private static func makeHost(clientFD: Int32) throws -> OwoDaemonHost {
        let peer = VerifiedPeer(
            euid: Darwin.geteuid(),
            egid: Darwin.getegid(),
            pid: Darwin.getpid(),
            pidversion: 1,
            auditToken: .zero,
            codeSigning: nil
        )
        let stream = UnixSocketStream(fd: clientFD, peer: peer)
        let client = OwoCtlClient(transport: stream, peer: peer)
        let hello = HelloResult(daemonVersion: "2.0.0", sessionId: "ses_0123456789abcdef", hubEpoch: 1)
        return OwoDaemonHost(client: client, hello: hello, cursor: SyncCursor.fromHello(1))
    }

    private static func writeFrame(fd: Int32, envelope: WireEnvelope) throws {
        let payload = try WireCodec.encodeEnvelope(envelope, maxFrameBytes: MAX_FRAME_BYTES)
        try payload.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return }
            var written = 0
            while written < payload.count {
                let n = Darwin.write(fd, base.advanced(by: written), payload.count - written)
                if n <= 0 { throw OwoCtlError.ioError(context: "write", code: errno, message: "server write failed") }
                written += n
            }
        }
    }

    private static func readFrame(fd: Int32) throws -> WireFrame {
        var header = [UInt8](repeating: 0, count: 4)
        var filled = 0
        while filled < 4 {
            let n = header.withUnsafeMutableBytes { raw -> Int in
                guard let base = raw.baseAddress else { return -1 }
                return Darwin.read(fd, base.advanced(by: filled), 4 - filled)
            }
            if n <= 0 { throw OwoCtlError.ioError(context: "read", code: errno, message: "server read failed") }
            filled += n
        }
        let word = UInt32(header[0]) << 24 | UInt32(header[1]) << 16 | UInt32(header[2]) << 8 | UInt32(header[3])
        let len = Int(word & FRAME_LEN_MASK)
        var body = [UInt8](repeating: 0, count: len)
        filled = 0
        while filled < len {
            let n = body.withUnsafeMutableBytes { raw -> Int in
                guard let base = raw.baseAddress else { return -1 }
                return Darwin.read(fd, base.advanced(by: filled), len - filled)
            }
            if n <= 0 { throw OwoCtlError.ioError(context: "read", code: errno, message: "server read failed") }
            filled += n
        }
        return .control(try WireCodec.decodePayload(Data(body)))
    }
}
