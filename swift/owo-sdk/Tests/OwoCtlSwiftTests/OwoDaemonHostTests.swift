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

    func testStreamFdHandoffEnforcesFstatKindAndClosesLeakedFDsOnDropAndError() throws {
        var pair: [Int32] = [-1, -1]
        XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &pair), 0)
        defer {
            _ = Darwin.close(pair[0])
            _ = Darwin.close(pair[1])
        }

        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-fd-kind-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        func makeUnlinked0600File(mode: mode_t = 0o600, unlinkFile: Bool = true) throws -> OwnedFileDescriptor {
            let path = tmpDir.appendingPathComponent("f-\(UUID().uuidString.prefix(8)).tmp").path
            let raw = Darwin.open(path, O_RDWR | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
            XCTAssertGreaterThanOrEqual(raw, 0)
            let owned = OwnedFileDescriptor(fd: raw)
            XCTAssertEqual(Darwin.fchmod(owned.fd, mode), 0)
            XCTAssertEqual(Darwin.ftruncate(owned.fd, 4_096), 0)
            if unlinkFile {
                XCTAssertEqual(Darwin.unlink(path), 0)
            }
            return owned
        }

        // 1. Valid .socket handoff: sets FD_CLOEXEC + SO_NOSIGPIPE and closes deterministically on drop.
        var sockPayload: [Int32] = [-1, -1]
        XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &sockPayload), 0)
        defer {
            _ = Darwin.close(sockPayload[0])
            _ = Darwin.close(sockPayload[1])
        }
        var capturedRawSock: Int32 = -1
        do {
            try StreamFdHandoff.send(sockFD: pair[0], streamID: 11, fd: sockPayload[0])
            let (sid, ownedSock) = try StreamFdHandoff.recv(sockFD: pair[1], expectedKind: .socket)
            XCTAssertEqual(sid, 11)
            capturedRawSock = ownedSock.fd
            XCTAssertGreaterThanOrEqual(capturedRawSock, 0)
            XCTAssertNotEqual(Darwin.fcntl(capturedRawSock, F_GETFD) & FD_CLOEXEC, 0)
            var noSigPipe: Int32 = 0
            var optLen = socklen_t(MemoryLayout<Int32>.size)
            XCTAssertEqual(Darwin.getsockopt(capturedRawSock, SOL_SOCKET, SO_NOSIGPIPE, &noSigPipe, &optLen), 0)
            XCTAssertEqual(noSigPipe, 1)
        }
        XCTAssertEqual(Darwin.fcntl(capturedRawSock, F_GETFD), -1)
        XCTAssertEqual(errno, EBADF, "OwnedFileDescriptor deinit must close received socket FD")

        // 2. Valid .shm handoff (unlinked 0600 regular file) closes cleanly on drop.
        let validShm = try makeUnlinked0600File()
        var capturedRawShm: Int32 = -1
        do {
            try StreamFdHandoff.send(sockFD: pair[0], streamID: 22, fd: validShm.fd)
            let (sid, ownedShm) = try StreamFdHandoff.recv(sockFD: pair[1], expectedKind: .shm)
            XCTAssertEqual(sid, 22)
            capturedRawShm = ownedShm.fd
            XCTAssertNoThrow(try StreamFdHandoff.verifyFDKind(ownedShm.fd, expected: .shm))
        }
        XCTAssertEqual(Darwin.fcntl(capturedRawShm, F_GETFD), -1)
        XCTAssertEqual(errno, EBADF, "OwnedFileDescriptor deinit must close received shm FD")

        // 3. Valid .blob handoff (O_RDONLY regular file) succeeds; O_RDWR fails closed without leaking FD.
        let blobPath = tmpDir.appendingPathComponent("blob.bin").path
        FileManager.default.createFile(atPath: blobPath, contents: Data("hello".utf8))
        let roBlob = OwnedFileDescriptor(fd: Darwin.open(blobPath, O_RDONLY | O_NOFOLLOW | O_CLOEXEC))
        let rwBlob = OwnedFileDescriptor(fd: Darwin.open(blobPath, O_RDWR | O_NOFOLLOW | O_CLOEXEC))
        XCTAssertGreaterThanOrEqual(roBlob.fd, 0)
        XCTAssertGreaterThanOrEqual(rwBlob.fd, 0)
        try StreamFdHandoff.send(sockFD: pair[0], streamID: 33, fd: roBlob.fd)
        let (blobSid, ownedBlob) = try StreamFdHandoff.recv(sockFD: pair[1], expectedKind: .blob)
        XCTAssertEqual(blobSid, 33)
        ownedBlob.close()

        let baselineOpenFDs = Self.countOpenFDs()

        // 4. Wrong-kind rejections: socket->shm, linked->shm, 0644->shm, O_RDWR->blob, file->socket.
        try StreamFdHandoff.send(sockFD: pair[0], streamID: 40, fd: sockPayload[0])
        XCTAssertThrowsError(try StreamFdHandoff.recv(sockFD: pair[1], expectedKind: .shm)) { err in
            guard case OwoCtlError.invalidFrame = err else {
                return XCTFail("expected invalidFrame rejecting socket as shm, got \(err)")
            }
        }

        let linkedShm = try makeUnlinked0600File(mode: 0o600, unlinkFile: false)
        try StreamFdHandoff.send(sockFD: pair[0], streamID: 41, fd: linkedShm.fd)
        XCTAssertThrowsError(try StreamFdHandoff.recv(sockFD: pair[1], expectedKind: .shm)) { err in
            guard case OwoCtlError.invalidFrame = err else {
                return XCTFail("expected invalidFrame rejecting linked shm, got \(err)")
            }
        }
        linkedShm.close()

        let worldReadableShm = try makeUnlinked0600File(mode: 0o644, unlinkFile: true)
        try StreamFdHandoff.send(sockFD: pair[0], streamID: 42, fd: worldReadableShm.fd)
        XCTAssertThrowsError(try StreamFdHandoff.recv(sockFD: pair[1], expectedKind: .shm)) { err in
            guard case OwoCtlError.invalidFrame = err else {
                return XCTFail("expected invalidFrame rejecting 0644 shm, got \(err)")
            }
        }
        worldReadableShm.close()

        try StreamFdHandoff.send(sockFD: pair[0], streamID: 43, fd: rwBlob.fd)
        XCTAssertThrowsError(try StreamFdHandoff.recv(sockFD: pair[1], expectedKind: .blob)) { err in
            guard case OwoCtlError.invalidFrame = err else {
                return XCTFail("expected invalidFrame rejecting O_RDWR blob, got \(err)")
            }
        }

        try StreamFdHandoff.send(sockFD: pair[0], streamID: 44, fd: roBlob.fd)
        XCTAssertThrowsError(try StreamFdHandoff.recv(sockFD: pair[1], expectedKind: .socket)) { err in
            guard case OwoCtlError.invalidFrame = err else {
                return XCTFail("expected invalidFrame rejecting regular file as socket, got \(err)")
            }
        }

        // 5. Multi-FD (> 1) burst in one SCM_RIGHTS message fails closed AND closes every received FD.
        try Self.sendFDs(sockFD: pair[0], streamID: 45, fds: [validShm.fd, roBlob.fd])
        XCTAssertThrowsError(try StreamFdHandoff.recv(sockFD: pair[1], expectedKind: .shm)) { err in
            guard case OwoCtlError.invalidFrame = err else {
                return XCTFail("expected invalidFrame rejecting 2 FDs, got \(err)")
            }
        }
        XCTAssertEqual(Self.countOpenFDs(), baselineOpenFDs, "after subtest 5 (2 FDs)")

        // 5b. Large multi-FD burst (10 FDs) fails closed AND closes every received FD without XNU truncation leak.
        try Self.sendFDs(sockFD: pair[0], streamID: 47, fds: Array(repeating: roBlob.fd, count: 10))
        XCTAssertThrowsError(try StreamFdHandoff.recv(sockFD: pair[1], expectedKind: .blob)) { err in
            guard case OwoCtlError.invalidFrame(let msg) = err else {
                return XCTFail("expected invalidFrame on 10-FD burst, got \(err)")
            }
            XCTAssertTrue(msg.contains("received 10"))
        }
        XCTAssertEqual(Self.countOpenFDs(), baselineOpenFDs, "after subtest 5b (10-FD burst)")

        // 5c. Short tag (2 bytes with 1 FD) fails closed AND closes the received FD.
        try Self.sendFDs(sockFD: pair[0], streamID: 48, fds: [roBlob.fd], tagByteCount: 2)
        XCTAssertThrowsError(try StreamFdHandoff.recv(sockFD: pair[1], expectedKind: .blob)) { err in
            guard case OwoCtlError.invalidFrame(let msg) = err else {
                return XCTFail("expected invalidFrame on short tag, got \(err)")
            }
            XCTAssertTrue(msg.contains("2 B"))
        }
        XCTAssertEqual(Self.countOpenFDs(), baselineOpenFDs, "after subtest 5c (short tag)")

        // 6. Zero-FD plain 4-byte write fails closed cleanly.
        var bareTag = UInt32(46).bigEndian
        let wroteBare = withUnsafeBytes(of: &bareTag) { Darwin.write(pair[0], $0.baseAddress, 4) }
        XCTAssertEqual(wroteBare, 4)
        XCTAssertThrowsError(try StreamFdHandoff.recv(sockFD: pair[1], expectedKind: .shm)) { err in
            guard case OwoCtlError.invalidFrame = err else {
                return XCTFail("expected invalidFrame rejecting 0 FDs, got \(err)")
            }
        }

        // 7. OwnedFileDescriptor.withFD and take() semantics.
        let dupFD = Darwin.dup(roBlob.fd)
        XCTAssertGreaterThanOrEqual(dupFD, 0)
        let borrowed = OwnedFileDescriptor(fd: dupFD)
        XCTAssertEqual(try borrowed.withFD { $0 }, dupFD)
        let taken = borrowed.take()
        XCTAssertEqual(taken, dupFD)
        XCTAssertEqual(borrowed.fd, -1)
        XCTAssertThrowsError(try borrowed.withFD { $0 })
        XCTAssertEqual(Darwin.close(taken), 0)

        XCTAssertEqual(Self.countOpenFDs(), baselineOpenFDs, "rejected SCM_RIGHTS handoffs must leak zero kernel FDs")
    }

    func testStreamOpenInterleavedDuringOutboundRPCAndFailClosedValidationZeroFDLeak() throws {
        let tmp = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-ctl-stream-open-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: tmp, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        defer { try? FileManager.default.removeItem(at: tmp) }

        let shmPath = tmp.appendingPathComponent("interleaved.shm").path
        let rawShm = Darwin.open(shmPath, O_CREAT | O_EXCL | O_RDWR, 0o600)
        XCTAssertGreaterThanOrEqual(rawShm, 0)
        let validShm = OwnedFileDescriptor(fd: rawShm)
        defer { validShm.close() }
        XCTAssertEqual(Darwin.unlink(shmPath), 0)
        XCTAssertEqual(Darwin.fchmod(validShm.fd, 0o600), 0)
        XCTAssertEqual(Darwin.ftruncate(validShm.fd, 4096), 0)

        let baselineFDs = Self.countOpenFDs()

        // 1. Interleaved notify("stream.open") + SCM_RIGHTS shm + inband notify during an outbound RPC
        //    must deliver via onStreamOpenFD, close FD via defer, and preserve RPC framing.
        do {
            var fds: [Int32] = [-1, -1]
            XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &fds), 0)
            let serverFD = fds[1]
            defer { _ = Darwin.close(serverFD) }
            let host = try Self.makeHost(clientFD: fds[0])
            defer { host.close() }

            var receivedStreamIDs: [UInt32] = []
            var seenFDWasOpen = false
            host.setStreamOpenFDHandler { _, streamID, kind, ownedFD in
                XCTAssertEqual(kind, .shm)
                seenFDWasOpen = (try ownedFD.withFD { Darwin.fcntl($0, F_GETFD) >= 0 })
                receivedStreamIDs.append(streamID)
            }

            let serverDone = expectation(description: "server sent interleaved stream.open + inband + reply")
            let serverErr = LockedString()
            DispatchQueue.global().async {
                defer { serverDone.fulfill() }
                do {
                    guard case .control(.req(let hid, "hello", _)) = try Self.readFrame(fd: serverFD) else {
                        serverErr.set("expected hello"); return
                    }
                    try Self.writeFrame(fd: serverFD, envelope: .resOk(id: hid, result: try encodeToJSONObject(host.hello)))

                    guard case .control(.req(let cid, "config.get", _)) = try Self.readFrame(fd: serverFD) else {
                        serverErr.set("expected config.get"); return
                    }
                    // Interleave valid shm stream.open BEFORE replying to config.get.
                    try Self.writeFrame(fd: serverFD, envelope: .notify(
                        method: "stream.open",
                        seq: 1,
                        tsMs: 100,
                        params: ["stream_id": .uint(77), "transport": .string("shm"), "fd_kind": .string("shm")]
                    ))
                    try StreamFdHandoff.send(sockFD: serverFD, streamID: 77, fd: validShm.fd)
                    // Also interleave valid inband stream.open (no SCM_RIGHTS FD).
                    try Self.writeFrame(fd: serverFD, envelope: .notify(
                        method: "stream.open",
                        seq: 2,
                        tsMs: 101,
                        params: ["stream_id": .uint(78), "transport": .string("inband")]
                    ))
                    try Self.writeFrame(fd: serverFD, envelope: .resOk(id: cid, result: ["ok": .bool(true)]))

                    // Also exercise atomic replyOkWithStreamFD from host -> server.
                    try Self.writeFrame(fd: serverFD, envelope: .req(id: 500, method: "stream.open", params: [:]))
                    guard case .control(.resOk(let rid, _)) = try Self.readFrame(fd: serverFD), rid == 500 else {
                        serverErr.set("expected resOk 500"); return
                    }
                    let (gotTag, gotFD) = try StreamFdHandoff.recv(sockFD: serverFD, expectedKind: .shm)
                    gotFD.close()
                    if gotTag != 88 {
                        serverErr.set("expected tag 88, got \(gotTag)")
                    }
                } catch {
                    serverErr.set("\(error)")
                }
            }

            _ = try host.client.handshake(HelloParams(
                role: .product,
                client: ClientIdentity(serviceId: "speak", version: "2.0.0", pid: UInt32(Darwin.getpid()), instanceId: "interleave-test")
            ))
            let cfg = try host.call(method: "config.get", params: [:])
            XCTAssertEqual(cfg["ok"]?.boolValue, true)
            XCTAssertEqual(receivedStreamIDs, [77])
            XCTAssertTrue(seenFDWasOpen)

            // Drain buffered notifies and handle server's stream.open req using replyOkWithStreamFD.
            var sawReq = false
            for _ in 0..<4 {
                if case .request(let id, "stream.open", _) = try host.waitForEvent(timeoutMs: 1_000) {
                    try host.replyOkWithStreamFD(id: id, result: ["stream_id": .uint(88)], streamID: 88, fd: validShm.fd)
                    sawReq = true
                    break
                }
            }
            XCTAssertTrue(sawReq)
            wait(for: [serverDone], timeout: 2.0)
            XCTAssertNil(serverErr.get(), serverErr.get() ?? "")
        }

        // 2. Invalid stream.open notify metadata + tag mismatch all fail closed and poison the client.
        let badParamsList: [[String: JSONValue]] = [
            ["transport": .string("shm")], // missing stream_id
            ["stream_id": .uint(0), "transport": .string("shm")], // stream_id == 0
            ["stream_id": .uint(1)], // missing transport & fd_kind
            ["stream_id": .uint(1), "transport": .string("inband"), "fd_kind": .string("shm")], // inband + fd_kind
            ["stream_id": .uint(1), "transport": .string("shm"), "fd_kind": .string("socket")], // shm + socket
            ["stream_id": .uint(1), "transport": .string("shm"), "fd_kind": .int(1)], // non-string fd_kind
            ["stream_id": .uint(1), "transport": .string("shm"), "fd_kind": .string("mach_port")], // unknown fd_kind
            ["stream_id": .uint(1), "transport": .string("unix_path")], // unsupported transport
        ]
        for badParams in badParamsList {
            var fds: [Int32] = [-1, -1]
            XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &fds), 0)
            let serverFD = fds[1]
            let host = try Self.makeHost(clientFD: fds[0])
            try Self.writeFrame(fd: serverFD, envelope: .notify(method: "stream.open", seq: 1, tsMs: 1, params: badParams))
            XCTAssertThrowsError(try host.waitForEvent(timeoutMs: 1_000)) { err in
                guard case OwoCtlError.invalidFrame = err else {
                    return XCTFail("expected invalidFrame for \(badParams), got \(err)")
                }
            }
            XCTAssertTrue(host.client.isPoisoned)
            host.close()
            _ = Darwin.close(serverFD)
        }

        // 3. Mismatched stream_id tag in SCM_RIGHTS fails closed, poisons client, and leaks zero FDs.
        do {
            var fds: [Int32] = [-1, -1]
            XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &fds), 0)
            let serverFD = fds[1]
            let host = try Self.makeHost(clientFD: fds[0])
            try Self.writeFrame(fd: serverFD, envelope: .notify(
                method: "stream.open",
                seq: 1,
                tsMs: 1,
                params: ["stream_id": .uint(99), "transport": .string("shm")]
            ))
            try StreamFdHandoff.send(sockFD: serverFD, streamID: 100, fd: validShm.fd)
            XCTAssertThrowsError(try host.waitForEvent(timeoutMs: 1_000)) { err in
                guard case OwoCtlError.invalidFrame(let msg) = err else {
                    return XCTFail("expected invalidFrame on tag mismatch, got \(err)")
                }
                XCTAssertTrue(msg.contains("tag mismatch"))
            }
            XCTAssertTrue(host.client.isPoisoned)
            host.close()
            _ = Darwin.close(serverFD)
        }

        // 4. Closed wakeFd in OwoDaemonHost.waitForEvent throws EBADF via POLLNVAL instead of spinning.
        do {
            var fds: [Int32] = [-1, -1]
            XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &fds), 0)
            let host = try Self.makeHost(clientFD: fds[0])
            defer {
                host.close()
                _ = Darwin.close(fds[1])
            }
            var pipeFDs: [Int32] = [-1, -1]
            XCTAssertEqual(Darwin.pipe(&pipeFDs), 0)
            let closedWakeFD = pipeFDs[0]
            _ = Darwin.close(pipeFDs[0])
            _ = Darwin.close(pipeFDs[1])
            XCTAssertThrowsError(try host.waitForEvent(timeoutMs: 500, wakeFd: closedWakeFD)) { err in
                guard case OwoCtlError.ioError(_, let code, _) = err else {
                    return XCTFail("expected ioError(EBADF) on POLLNVAL wakeFd, got \(err)")
                }
                XCTAssertEqual(code, EBADF)
            }
        }

        XCTAssertEqual(Self.countOpenFDs(), baselineFDs, "interleaved and rejected stream.open tests must leak zero FDs")
    }

    func testDaemonHostSetConfigSendsTypedConfigSetParams() throws {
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
        let helloReq = HelloParams(
            role: .product,
            client: ClientIdentity(serviceId: "speak", version: "2.0.0", pid: UInt32(Darwin.getpid()), instanceId: "cfg-test")
        )

        let serverDone = expectation(description: "server verified hello + typed config.set")
        let serverMismatch = LockedString()
        DispatchQueue.global().async {
            defer { serverDone.fulfill() }
            do {
                guard case .control(.req(let hid, "hello", _)) = try Self.readFrame(fd: serverFD) else {
                    serverMismatch.set("expected hello")
                    return
                }
                try Self.writeFrame(fd: serverFD, envelope: .resOk(id: hid, result: try encodeToJSONObject(hello)))

                guard case .control(.req(let cid, "config.set", let params)) = try Self.readFrame(fd: serverFD) else {
                    serverMismatch.set("expected config.set")
                    return
                }
                let decoded = try decodeFromJSONObject(ConfigSetParams.self, from: params)
                if decoded.expectedRev != 7 || decoded.entries != [ConfigSetEntry(key: "speak.language", value: .string("en-US"))] {
                    serverMismatch.set("unexpected ConfigSetParams: \(decoded)")
                    return
                }
                try Self.writeFrame(fd: serverFD, envelope: .resOk(id: cid, result: ["config_rev": .uint(8)]))
            } catch {
                serverMismatch.set("\(error)")
            }
        }

        _ = try client.handshake(helloReq)
        let reply = try host.setConfig(ConfigSetParams(
            entries: [ConfigSetEntry(key: "speak.language", value: .string("en-US"))],
            expectedRev: 7
        ))
        XCTAssertEqual(reply["config_rev"]?.uintValue, 8)
        wait(for: [serverDone], timeout: 2.0)
        XCTAssertNil(serverMismatch.get())
        host.close()
    }

    func testConcurrentBackgroundCallWhileWaitForEventBlocksDoesNotStallOrTimeout() throws {
        let baselineFDs = Self.countOpenFDs()
        do {
            var fds: [Int32] = [-1, -1]
            XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &fds), 0)
            let clientFD = fds[0]
            let serverFD = fds[1]
            defer { _ = Darwin.close(serverFD) }

            var tv = timeval(tv_sec: 2, tv_usec: 0)
            XCTAssertEqual(
                Darwin.setsockopt(clientFD, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size)),
                0
            )
            XCTAssertEqual(
                Darwin.setsockopt(clientFD, SOL_SOCKET, SO_SNDTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size)),
                0
            )

            let host = try Self.makeHost(clientFD: clientFD)
            let wakePipe = try WakePipe()
            defer {
                wakePipe.close()
                host.close()
            }

            let stopping = LockedFlag()
            let serverErr = LockedString()
            let serveErr = LockedString()
            let inboundReceived = expectation(description: "inbound dictation_stop delivered promptly")
            let serverDone = expectation(description: "mock server exited cleanly")
            let serveDone = expectation(description: "waitForEvent loop exited cleanly")

            DispatchQueue.global(qos: .userInitiated).async {
                defer { serverDone.fulfill() }
                do {
                    var replied = 0
                    while !stopping.get() {
                        var pfd = pollfd(fd: serverFD, events: Int16(POLLIN), revents: 0)
                        let rc = Darwin.poll(&pfd, 1, 20)
                        if rc == 0 { continue }
                        if rc < 0 {
                            if errno == EINTR { continue }
                            break
                        }
                        if (pfd.revents & Int16(POLLHUP | POLLERR | POLLNVAL)) != 0 && (pfd.revents & Int16(POLLIN)) == 0 {
                            break
                        }
                        let frame = try Self.readFrame(fd: serverFD)
                        if case .control(.req(let id, _, _)) = frame {
                            replied += 1
                            if replied == 15 {
                                // Interleave inbound dictation_stop on the final call so zero subsequent socket
                                // bytes can mask a missing activeWakePipe signal.
                                try Self.writeFrame(fd: serverFD, envelope: .req(
                                    id: 500,
                                    method: "service.call",
                                    params: [
                                        "service_id": .string("speak"),
                                        "action": .string("dictation_stop"),
                                        "arguments": .object([:]),
                                    ]
                                ))
                            }
                            try Self.writeFrame(fd: serverFD, envelope: .resOk(id: id, result: ["ok": .bool(true), "n": .int(Int64(replied))]))
                        }
                    }
                } catch {
                    if !stopping.get() {
                        serverErr.set("\(error)")
                    }
                }
            }

            let serveStarted = DispatchSemaphore(value: 0)
            let stopReceivedAt = LockedDateBox()
            DispatchQueue.global(qos: .userInitiated).async {
                defer { serveDone.fulfill() }
                serveStarted.signal()
                while !stopping.get() {
                    do {
                        if let event = try host.waitForEvent(timeoutMs: -1, wakePipe: wakePipe) {
                            if case .request(let id, "service.call", let params) = event,
                               id == 500,
                               params["action"]?.stringValue == "dictation_stop"
                            {
                                stopReceivedAt.set(Date())
                                inboundReceived.fulfill()
                            } else if case .exit = event {
                                break
                            }
                        }
                    } catch {
                        if !stopping.get() {
                            serveErr.set("\(error)")
                        }
                        break
                    }
                }
            }

            XCTAssertEqual(serveStarted.wait(timeout: .now() + 2.0), .success)
            Thread.sleep(forTimeInterval: 0.02)

            let started = Date()
            var maxSingleCallElapsed: TimeInterval = 0
            var finalCallSentAt = Date()
            for i in 1...15 {
                let callT0 = Date()
                if i == 15 { finalCallSentAt = callT0 }
                let res = try host.call(method: "service.call", params: ["n": .int(Int64(i))])
                maxSingleCallElapsed = max(maxSingleCallElapsed, Date().timeIntervalSince(callT0))
                XCTAssertEqual(res["ok"]?.boolValue, true)
                if i < 15 {
                    Thread.sleep(forTimeInterval: 0.005)
                }
            }
            let callsElapsed = Date().timeIntervalSince(started)

            wait(for: [inboundReceived], timeout: 1.0)
            XCTAssertNil(serveErr.get(), "waitForEvent must not throw timeout or IO error on concurrent host.call: \(serveErr.get() ?? "")")
            XCTAssertLessThan(maxSingleCallElapsed, 0.050, "each concurrent host.call must complete in < 50ms (max=\(maxSingleCallElapsed)s)")
            XCTAssertLessThan(callsElapsed, 1.0, "15 concurrent background host.call RPCs must not stall on 2000ms ioLock freeze (took \(callsElapsed)s)")
            if let receivedAt = stopReceivedAt.get() {
                let deliveryLatency = receivedAt.timeIntervalSince(finalCallSentAt)
                XCTAssertLessThan(deliveryLatency, 0.250, "inbound dictation_stop must deliver in < 250ms (took \(deliveryLatency)s)")
            }

            stopping.set(true)
            wakePipe.signal()
            host.shutdownTransport()
            wait(for: [serveDone, serverDone], timeout: 2.0)
            XCTAssertNil(serverErr.get(), serverErr.get() ?? "")
        }
        XCTAssertEqual(Self.countOpenFDs(), baselineFDs, "concurrent host.call test must leak zero FDs")
    }

    func testConcurrentCallThrowingRemoteErrorOrPoisonStillWakesBlockedWaitForEventWithZeroFDLeak() throws {
        let baselineFDs = Self.countOpenFDs()

        // A. Interleaved inbound req ahead of .resErr(UNAVAILABLE) must still drain & wake waitForEvent(timeoutMs: -1).
        do {
            var fds: [Int32] = [-1, -1]
            XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &fds), 0)
            let serverFD = fds[1]
            defer { _ = Darwin.close(serverFD) }
            let host = try Self.makeHost(clientFD: fds[0])
            let wakePipe = try WakePipe()
            defer {
                wakePipe.close()
                host.close()
            }

            let serverDone = expectation(description: "resErr server done")
            DispatchQueue.global(qos: .userInitiated).async {
                defer { serverDone.fulfill() }
                guard let frame = try? Self.readFrame(fd: serverFD),
                      case .control(.req(let id, _, _)) = frame
                else { return }
                _ = try? Self.writeFrame(fd: serverFD, envelope: .req(
                    id: 501,
                    method: "service.call",
                    params: ["service_id": .string("speak"), "action": .string("dictation_stop"), "arguments": .object([:])]
                ))
                _ = try? Self.writeFrame(fd: serverFD, envelope: .resErr(
                    id: id,
                    error: ErrorObject(code: .unavailable, message: "service offline", retryable: true)
                ))
            }

            let received = expectation(description: "interleaved req woken after remoteError")
            let serveDone = expectation(description: "serve loop exited")
            let serveStarted = DispatchSemaphore(value: 0)
            let deliveredAt = LockedDateBox()
            DispatchQueue.global(qos: .userInitiated).async {
                defer { serveDone.fulfill() }
                serveStarted.signal()
                while true {
                    guard let event = try? host.waitForEvent(timeoutMs: -1, wakePipe: wakePipe) else { continue }
                    if case .request(let id, "service.call", _) = event, id == 501 {
                        deliveredAt.set(Date())
                        received.fulfill()
                        break
                    }
                    if case .exit = event { break }
                }
            }

            XCTAssertEqual(serveStarted.wait(timeout: .now() + 2.0), .success)
            Thread.sleep(forTimeInterval: 0.02)
            let callSentAt = Date()
            XCTAssertThrowsError(try host.call(method: "service.call", params: [:])) { err in
                guard case OwoCtlError.remoteError(let obj) = err else {
                    return XCTFail("expected remoteError, got \(err)")
                }
                XCTAssertEqual(obj.code, .unavailable)
            }
            wait(for: [received], timeout: 0.5)
            if let ts = deliveredAt.get() {
                XCTAssertLessThan(ts.timeIntervalSince(callSentAt), 0.250)
            }
            host.close()
            wait(for: [serveDone, serverDone], timeout: 2.0)
        }

        // B. Concurrent poisonAndClose() wakes blocked waitForEvent(timeoutMs: -1) promptly with EBADF and zero FD leak.
        do {
            var fds: [Int32] = [-1, -1]
            XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &fds), 0)
            let serverFD = fds[1]
            defer { _ = Darwin.close(serverFD) }
            let host = try Self.makeHost(clientFD: fds[0])
            let wakePipe = try WakePipe()
            defer {
                wakePipe.close()
                host.close()
            }

            let serverDone = expectation(description: "poison server done")
            DispatchQueue.global(qos: .userInitiated).async {
                defer { serverDone.fulfill() }
                guard let frame = try? Self.readFrame(fd: serverFD),
                      case .control(.req) = frame
                else { return }
                _ = try? Self.writeFrame(fd: serverFD, envelope: .resOk(id: 999, result: [:]))
            }

            let serveDone = expectation(description: "poisoned waitForEvent woke")
            let serveStarted = DispatchSemaphore(value: 0)
            let serveErr = LockedString()
            let wokeAt = LockedDateBox()
            DispatchQueue.global(qos: .userInitiated).async {
                defer { serveDone.fulfill() }
                serveStarted.signal()
                while true {
                    do {
                        if let event = try host.waitForEvent(timeoutMs: -1, wakePipe: wakePipe),
                           case .exit = event
                        {
                            break
                        }
                    } catch {
                        wokeAt.set(Date())
                        serveErr.set("\(error)")
                        break
                    }
                }
            }

            XCTAssertEqual(serveStarted.wait(timeout: .now() + 2.0), .success)
            Thread.sleep(forTimeInterval: 0.02)
            let poisonAt = Date()
            XCTAssertThrowsError(try host.call(method: "state.get", params: [:]))
            XCTAssertTrue(host.isPoisoned)
            wait(for: [serveDone, serverDone], timeout: 1.0)
            XCTAssertNotNil(serveErr.get(), "poisoned host must wake waitForEvent with transport error")
            if let ts = wokeAt.get() {
                XCTAssertLessThan(ts.timeIntervalSince(poisonAt), 0.250)
            }
        }

        XCTAssertEqual(Self.countOpenFDs(), baselineFDs, "remoteError and poison wakeup tests must leak zero FDs")
    }

    private static func countOpenFDs() -> Int {
        var count = 0
        for fd in Int32(0)..<Int32(256) where Darwin.fcntl(fd, F_GETFD) >= 0 {
            count += 1
        }
        return count
    }

    private static func sendFDs(
        sockFD: Int32,
        streamID: UInt32,
        fds: [Int32],
        tagByteCount: Int = 4
    ) throws {
        var tagBE = streamID.bigEndian
        let fdSize = MemoryLayout<Int32>.size
        let hdrAligned = (MemoryLayout<cmsghdr>.size + 3) & ~3
        let dataLen = fds.count * fdSize
        let controlSize = hdrAligned + ((dataLen + 3) & ~3)
        var controlWords = [UInt64](repeating: 0, count: (controlSize + 7) / 8)
        let rc: Int = withUnsafeMutableBytes(of: &tagBE) { tagBuf in
            controlWords.withUnsafeMutableBytes { cBuf in
                var iov = iovec(iov_base: tagBuf.baseAddress, iov_len: tagByteCount)
                var hdr = cmsghdr(
                    cmsg_len: socklen_t(hdrAligned + dataLen),
                    cmsg_level: SOL_SOCKET,
                    cmsg_type: SCM_RIGHTS
                )
                withUnsafeBytes(of: &hdr) { hdrBytes in
                    cBuf.baseAddress!.copyMemory(from: hdrBytes.baseAddress!, byteCount: hdrBytes.count)
                }
                fds.withUnsafeBytes { fdBytes in
                    cBuf.baseAddress!.advanced(by: hdrAligned).copyMemory(
                        from: fdBytes.baseAddress!,
                        byteCount: dataLen
                    )
                }
                return withUnsafeMutablePointer(to: &iov) { iovPtr in
                    var msg = msghdr()
                    msg.msg_iov = iovPtr
                    msg.msg_iovlen = 1
                    msg.msg_control = cBuf.baseAddress
                    msg.msg_controllen = socklen_t(controlSize)
                    return Darwin.sendmsg(sockFD, &msg, 0)
                }
            }
        }
        XCTAssertEqual(rc, tagByteCount)
    }

    private final class LockedString: @unchecked Sendable {
        private let lock = NSLock()
        private var value: String?
        func set(_ s: String) { lock.withLock { value = s } }
        func get() -> String? { lock.withLock { value } }
    }

    private final class LockedFlag: @unchecked Sendable {
        private let lock = NSLock()
        private var value = false
        func set(_ next: Bool) { lock.withLock { value = next } }
        func get() -> Bool { lock.withLock { value } }
    }

    private final class LockedDateBox: @unchecked Sendable {
        private let lock = NSLock()
        private var value: Date?
        func set(_ next: Date) { lock.withLock { value = next } }
        func get() -> Date? { lock.withLock { value } }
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
