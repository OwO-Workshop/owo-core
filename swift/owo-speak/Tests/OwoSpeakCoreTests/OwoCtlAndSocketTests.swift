import Darwin
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
import XCTest

final class OwoCtlAndSocketTests: XCTestCase {
    func testSharedOwoCtlSwiftWireCodecRoundTripHighBitUInt64AndFailClosedGuards() throws {
        let highID: UInt64 = UInt64(Int64.max) + 42
        let req = WireEnvelope.req(id: highID, method: "hello", params: ["protocol": .string("owo-ctl")])
        let frame = try WireCodec.encodeEnvelope(req)
        XCTAssertEqual(try WireCodec.decodeEnvelopeFrame(frame), req)

        // Reject req.id == 0 and unknown envelope fields fail-closed.
        XCTAssertThrowsError(try WireCodec.decodePayload(
            Data("{\"type\":\"req\",\"id\":0,\"method\":\"hello\",\"params\":{}}".utf8)
        ))
        XCTAssertThrowsError(try WireCodec.decodePayload(
            Data("{\"type\":\"ping\",\"ts_ms\":1,\"extra_field\":true}".utf8)
        ))

        // Reject bit 30 (reserved CBOR header) even if masked len is small or large.
        XCTAssertThrowsError(try WireCodec.parseWireHeader(CBOR_RESERVED_BIT | 32)) { err in
            guard case OwoCtlError.invalidFrame = err else {
                return XCTFail("expected invalidFrame for bit 30, got \(err)")
            }
        }

        // Reject bit 31 (inband binary on JSON control decoder).
        var inbandHeader = (INBAND_FRAME_BIT | 8).bigEndian
        var inbandFrame = Data()
        withUnsafeBytes(of: &inbandHeader) { inbandFrame.append(contentsOf: $0) }
        inbandFrame.append(Data(repeating: 0x01, count: 8))
        XCTAssertThrowsError(try WireCodec.decodeEnvelopeFrame(inbandFrame)) { err in
            guard case OwoCtlError.invalidFrame = err else {
                return XCTFail("expected invalidFrame for bit 31, got \(err)")
            }
        }

        // Reject zero-length and oversized frames.
        XCTAssertThrowsError(try WireCodec.parseWireHeader(0))
        XCTAssertThrowsError(try WireCodec.parseWireHeader(UInt32(MAX_FRAME_BYTES + 1)))

        // Reject trailing newline.
        XCTAssertThrowsError(try WireCodec.decodePayload(Data("{\"type\":\"ping\",\"ts_ms\":1}\n".utf8)))

        // Reject JSON depth > 64.
        let deep = Data((String(repeating: "[", count: 65) + String(repeating: "]", count: 65)).utf8)
        XCTAssertThrowsError(try WireCodec.checkJsonDepth(deep)) { err in
            guard case OwoCtlError.jsonDepthExceeded = err else {
                return XCTFail("expected jsonDepthExceeded, got \(err)")
            }
        }
    }

    func testColdLaunchdPostHandshakeReverificationAndTypedRemoteErrorViaOwoCtlSwift() throws {
        let launchdToken = try AuditToken(words: [0, 0, 0, 0, 0, 1, 0, 1])
        let launchdPeer = VerifiedPeer(euid: 0, egid: 0, pid: 1, pidversion: 1, auditToken: launchdToken)

        let daemonUID = Darwin.geteuid()
        let daemonToken = try AuditToken(words: [0, daemonUID, Darwin.getegid(), 0, 0, 4242, 0, 9])
        let daemonPeer = VerifiedPeer(
            euid: daemonUID,
            egid: Darwin.getegid(),
            pid: 4242,
            pidversion: 9,
            auditToken: daemonToken
        )

        func makeHelloOkFrame(id: UInt64, features: [String] = [FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL]) throws -> Data {
            try WireCodec.encodeEnvelope(.resOk(id: id, result: [
                "protocol": .string("owo-ctl"),
                "negotiated_protocol_version": .string("2.0.0"),
                "server_protocol_version": .string("2.0.0"),
                "server_min_protocol_version": .string("2.0.0"),
                "daemon_version": .string("2.0.0"),
                "session_id": .string("ses_0123456789abcdef"),
                "max_frame_bytes": .int(262_144),
                "ping_interval_ms": .int(0),
                "idle_timeout_ms": .int(45_000),
                "capabilities": .array([.string("commands"), .string("state")]),
                "snapshot": .object(["theme_preset": .string("owo_brass"), "config_rev": .int(1)]),
                "features": .array(features.map { .string($0) }),
                "hub_epoch": .int(1),
            ]))
        }

        // 1. Cold launchd (uid=0, pid=1) transitions to user-UID daemon on post-handshake LOCAL_PEERTOKEN reverify.
        let okTransport = InMemoryCtlTransport(queuedFrames: [
            try makeHelloOkFrame(id: 1),
            try WireCodec.encodeEnvelope(.resErr(
                id: 3,
                error: ErrorObject(code: .policyDenied, message: "denied by policy", retryable: false)
            )),
        ])
        var reverifyCount = 0
        let session = OwoSpeakCtlSession(
            transport: okTransport,
            peer: launchdPeer,
            authPolicy: .clientDefault,
            reverifyPeer: { _, _ in
                reverifyCount += 1
                return daemonPeer
            }
        )
        let hello = try session.handshake(.speakDefault())
        XCTAssertEqual(hello.negotiatedProtocolVersion, .v2_0_0)
        XCTAssertEqual(reverifyCount, 1)
        XCTAssertEqual(session.peer, daemonPeer)

        // 2. Typed OwoCtlError.remoteError(ErrorObject) is surfaced without raw String degradation.
        XCTAssertThrowsError(try session.sendRequest(method: "state.publish", params: [:])) { err in
            guard case OwoCtlError.remoteError(let obj) = err else {
                return XCTFail("expected typed OwoCtlError.remoteError(ErrorObject), got \(err)")
            }
            XCTAssertEqual(obj.code, .policyDenied)
            XCTAssertEqual(obj.message, "denied by policy")
            XCTAssertFalse(obj.retryable)
        }

        // 3. Cold launchd peer that fails to transition off uid=0/pid=1 MUST fail closed with peerAuth.
        let stuckTransport = InMemoryCtlTransport(queuedFrames: [try makeHelloOkFrame(id: 1)])
        let stuckSession = OwoSpeakCtlSession(
            transport: stuckTransport,
            peer: launchdPeer,
            authPolicy: .clientDefault,
            reverifyPeer: { _, _ in launchdPeer }
        )
        XCTAssertThrowsError(try stuckSession.handshake(.speakDefault())) { err in
            guard case OwoCtlError.peerAuth = err else {
                return XCTFail("expected OwoCtlError.peerAuth when launchd stays pid 1, got \(err)")
            }
        }

        // 4. Cold launchd peer with no reverify handler MUST fail closed with peerAuth.
        let noReverifyTransport = InMemoryCtlTransport(queuedFrames: [try makeHelloOkFrame(id: 1)])
        let noReverifySession = OwoSpeakCtlSession(
            transport: noReverifyTransport,
            peer: launchdPeer,
            authPolicy: .clientDefault,
            reverifyPeer: nil
        )
        XCTAssertThrowsError(try noReverifySession.handshake(.speakDefault())) { err in
            guard case OwoCtlError.peerAuth = err else {
                return XCTFail("expected OwoCtlError.peerAuth without reverify handler, got \(err)")
            }
        }

        // 5. Server negotiating an unrequested feature MUST fail closed.
        let badFeatureTransport = InMemoryCtlTransport(queuedFrames: [
            try makeHelloOkFrame(id: 1, features: ["unrequested_feature"]),
        ])
        let badFeatureSession = OwoSpeakCtlSession(transport: badFeatureTransport, peer: daemonPeer)
        XCTAssertThrowsError(try badFeatureSession.handshake(.speakDefault())) { err in
            guard case OwoCtlError.invalidFrame = err else {
                return XCTFail("expected OwoCtlError.invalidFrame for unrequested feature, got \(err)")
            }
        }
    }

    func testAbilityManifestV2MCPPrefixAndComponentManifestADR0002Compliance() throws {
        let manifest = SpeakController.buildAbilityManifest()
        try manifest.validate(forServiceID: OwoCtlConstants.speakServiceID)
        let names = Set(manifest.commands.map(\.name))
        XCTAssertTrue(names.contains("speak.dictation_start"))
        XCTAssertTrue(names.contains("speak.dictation_stop"))
        XCTAssertTrue(names.contains("speak.dictation_list"))
        XCTAssertTrue(names.contains("speak.dictation_read"))
        XCTAssertTrue(names.contains("speak.dictation_write"))
        XCTAssertTrue(names.contains("speak.dictation_delete"))
        XCTAssertTrue(names.contains("speak.meeting_start"))
        XCTAssertTrue(names.contains("speak.meeting_stop"))
        XCTAssertTrue(names.contains("speak.meeting_delete"))
        XCTAssertTrue(names.contains("speak.snippet_list"))
        XCTAssertTrue(names.contains("speak.snippet_read"))
        XCTAssertTrue(names.contains("speak.snippet_upsert"))
        XCTAssertTrue(names.contains("speak.snippet_delete"))
        XCTAssertTrue(names.contains("speak.panel_open"))
        XCTAssertTrue(names.contains("speak.panel_close"))
        XCTAssertTrue(names.contains("speak.capture"))
        XCTAssertTrue(names.contains("speak.inject"))

        let capSpec = try XCTUnwrap(manifest.commands.first { $0.name == "speak.capture" })
        let capProps = try XCTUnwrap(capSpec.inputSchema["properties"]?.objectValue)
        XCTAssertNotNil(capProps["out_path"])
        XCTAssertNotNil(capProps["include_layout_rects"])

        let injSpec = try XCTUnwrap(manifest.commands.first { $0.name == "speak.inject" })
        let injProps = try XCTUnwrap(injSpec.inputSchema["properties"]?.objectValue)
        XCTAssertNotNil(injProps["events"])

        XCTAssertEqual(manifest.surfaces.first?.surface, "speak")
        XCTAssertEqual(manifest.surfaces.first?.supportsCapture, true)
        XCTAssertEqual(manifest.surfaces.first?.supportsInject, true)

        let repoRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let componentURL = repoRoot.appendingPathComponent("owo-component.json")
        let raw = try Data(contentsOf: componentURL)
        let text = try XCTUnwrap(String(data: raw, encoding: .utf8))
        XCTAssertFalse(text.contains("/" + "Users/"))
        XCTAssertFalse(text.contains("/" + "Volumes/"))
        XCTAssertFalse(text.contains("/" + "opt/homebrew"))
        XCTAssertFalse(text.contains("direct_socket_path"))
        XCTAssertFalse(text.contains("unix_path"))

        let parsed = try JSONDecoder().decode(JSONValue.self, from: raw)
        let obj = try XCTUnwrap(parsed.objectValue)
        XCTAssertEqual(obj["schema_version"]?.intValue, 2)
        XCTAssertEqual(obj["service_id"]?.stringValue, "speak")
        XCTAssertEqual(obj["display_name"]?.stringValue, "OwO Speak")
        XCTAssertEqual(obj["bundle_name"]?.stringValue, "OwO Speak.app")
        XCTAssertEqual(obj["executable_rel"]?.stringValue, "Contents/MacOS/owo-speak")
        XCTAssertTrue(OwoCtlValidators.isValidServiceID(try XCTUnwrap(obj["service_id"]?.stringValue)))
        let validatedManifest = try ComponentManifest.loadAndValidate(data: raw)
        XCTAssertEqual(validatedManifest.serviceId, "speak")
        XCTAssertEqual(validatedManifest.launch.bundleName, "OwO Speak.app")
        XCTAssertEqual(validatedManifest.launch.executableRel, "Contents/MacOS/owo-speak")
        let props = try XCTUnwrap(obj["settings_meta"]?.objectValue?["properties"]?.objectValue)
        XCTAssertEqual(props["speak.encrypt"]?.objectValue?["default"]?.boolValue, false)
        XCTAssertEqual(props["speak.position"]?.objectValue?["default"]?.stringValue, "bottom")
        XCTAssertEqual(props["speak.auto_paste"]?.objectValue?["default"]?.boolValue, true)
        XCTAssertEqual(props["speak.language"]?.objectValue?["default"]?.stringValue, "en-US")
    }

    func testAll15InjectEventVariantsRoundTrip() throws {
        let events: [SpeakInjectEvent] = [
            .keyDown(key: "fn", modifiers: ["cmd"]),
            .keyUp(key: "fn", modifiers: []),
            .keyTap(key: "o", modifiers: ["cmd"], count: 2),
            .keyHold(key: "fn", modifiers: [], durationMs: 500),
            .text("hello"),
            .pointerClick(x: 10, y: 20, button: "left", count: 1, targetId: "cancel_button"),
            .pointerDown(x: 10, y: 20, button: "left", targetId: nil),
            .pointerMove(x: 12, y: 22),
            .pointerUp(x: 12, y: 22, button: "left"),
            .pointerHold(x: 10, y: 20, durationMs: 600, button: "left", targetId: "cancel_button"),
            .scroll(x: 10, y: 20, dx: 0, dy: -5),
            .dropFiles(x: 10, y: 20, paths: ["/tmp/sample.wav"], targetId: nil),
            .audioFixture(path: "/tmp/sample.wav"),
            .hardwareKey(keyId: "k1", pressed: true),
            .advanceMs(250),
        ]
        let batch = SpeakInjectBatchParams(surface: "speak", events: events)
        try batch.validate()
        let encoded = try JSONEncoder().encode(batch)
        let decoded = try JSONDecoder().decode(SpeakInjectBatchParams.self, from: encoded)
        XCTAssertEqual(decoded, batch)
    }

    func testAuditTokenValidationViaOwoCtlSwiftRejectsZeroAndInvalidTokens() throws {
        XCTAssertThrowsError(try validateAuditTokenFields(
            AuditToken.zero,
            expectedEuid: 501,
            expectedEgid: 20,
            expectedPid: 100
        ))
        XCTAssertThrowsError(try validateAuditTokenFields(
            AuditToken.invalidSentinel,
            expectedEuid: 501,
            expectedEgid: 20,
            expectedPid: 100
        ))
        var words = [UInt32](repeating: 0, count: 8)
        words[AUDIT_TOKEN_EUID_INDEX] = 501
        words[AUDIT_TOKEN_EGID_INDEX] = 20
        words[AUDIT_TOKEN_PID_INDEX] = 4242
        words[AUDIT_TOKEN_PIDVERSION_INDEX] = 7
        let valid = try AuditToken(words: words)
        XCTAssertNoThrow(try validateAuditTokenFields(valid, expectedEuid: 501, expectedEgid: 20, expectedPid: 4242))
    }

    func testRmsShmSlot4KiBUnlinked0600SeqlockConcurrentZeroAllocReaderAndScmRights() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-shm-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        // 1. Create unlinked 0600 4 KiB shm slot and verify kernel fstat invariants.
        let (writerSlot, shmFD) = try RmsShmSlot.createUnlinked(in: tmpDir)
        XCTAssertEqual(writerSlot.mappedBytes, 4_096)

        var st = Darwin.stat()
        XCTAssertEqual(Darwin.fstat(shmFD.fd, &st), 0)
        XCTAssertEqual(st.st_mode & S_IFMT, S_IFREG)
        XCTAssertEqual(st.st_mode & 0o777, 0o600)
        XCTAssertEqual(st.st_nlink, 0)
        XCTAssertEqual(st.st_uid, Darwin.geteuid())
        XCTAssertEqual(st.st_size, 4_096)
        // Directory contains zero lingering shm entries on disk.
        let lingering = try FileManager.default.contentsOfDirectory(atPath: tmpDir.path)
        XCTAssertTrue(lingering.isEmpty)

        // 2. Verify VoiceActivityDetector computes 32 Float bands.
        let samples = (0..<3_200).map { idx -> Float in
            let amp = 0.05 + 0.85 * Float(idx) / 3_200.0
            return sin(Float(idx) * 0.25) * amp
        }
        let analysis = VoiceActivityDetector.analyze(samples: samples)
        XCTAssertEqual(analysis.rmsBands.count, 32)
        XCTAssertTrue(analysis.speechDetected)
        XCTAssertTrue(analysis.rmsBands.allSatisfy { $0.isFinite && $0 >= 0.0 && $0 <= 1.0 })

        // 3. Transfer shm FD over a real AF_UNIX socketpair via SCM_RIGHTS and map read-only.
        var pair: [Int32] = [-1, -1]
        XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &pair), 0)
        defer {
            _ = Darwin.close(pair[0])
            _ = Darwin.close(pair[1])
        }
        try StreamFDTransfer.send(sockFD: pair[0], streamID: 77, fd: shmFD.fd)
        let (receivedStreamID, receivedFD) = try StreamFDTransfer.recv(sockFD: pair[1], expectedKind: .shm)
        XCTAssertEqual(receivedStreamID, 77)
        let readerSlot = try RmsShmSlot.mapFromFD(receivedFD.fd, writable: false)
        // Closing backing FDs after mmap keeps shared mapping alive cleanly.
        shmFD.close()
        receivedFD.close()

        // Read-only mapping refuses writes fail-closed.
        XCTAssertThrowsError(try readerSlot.writeBands(analysis.rmsBands))

        // 4. Write 32 bands and decode into a pre-allocated buffer (zero heap allocations on read).
        let seq = try writerSlot.writeBands(analysis.rmsBands, flags: RmsShmSlot.speechDetectedFlag)
        XCTAssertEqual(seq % 2, 0)
        XCTAssertGreaterThanOrEqual(seq, 2)

        let decoded = UnsafeMutableBufferPointer<Float>.allocate(capacity: 32)
        defer { decoded.deallocate() }
        decoded.initialize(repeating: -1.0)
        let (readSeq, readFlags) = try readerSlot.readBands(into: decoded)
        XCTAssertEqual(readSeq, seq)
        XCTAssertEqual(readFlags, RmsShmSlot.speechDetectedFlag)
        for idx in 0..<32 {
            XCTAssertEqual(decoded[idx], analysis.rmsBands[idx], accuracy: 1e-6)
        }

        // 5. Concurrent writer/reader stress test: every decoded frame MUST be internally consistent (no torn reads).
        let done = expectation(description: "concurrent seqlock reads observed consistent frames")
        let writerErr = LockedErrorBox()
        let writeCount = 120
        let finalSeq = seq + UInt64(writeCount * 2)
        DispatchQueue.global().async {
            for step in 1...writeCount {
                let value = Float(step % 100) / 100.0
                let uniform = [Float](repeating: value, count: 32)
                do {
                    _ = try writerSlot.writeBands(uniform, flags: UInt32(step))
                } catch {
                    writerErr.set(error)
                    break
                }
                // 250 us inter-frame cadence (~4 kHz, >60x faster than 60 Hz audio) avoids starvation on 3-vCPU CI VMs.
                Darwin.usleep(250)
            }
            done.fulfill()
        }
        let readBuf = UnsafeMutableBufferPointer<Float>.allocate(capacity: 32)
        defer { readBuf.deallocate() }
        readBuf.initialize(repeating: 0.0)
        var consistentReads = 0
        var lastSeq = seq
        while lastSeq < finalSeq {
            let (s, _) = try readerSlot.readBands(into: readBuf, maxRetries: 2_048)
            XCTAssertEqual(s % 2, 0)
            if s > lastSeq {
                let first = readBuf[0]
                for idx in 1..<32 {
                    XCTAssertEqual(readBuf[idx], first, accuracy: 1e-6, "detected torn seqlock read at band \(idx)")
                }
                consistentReads += 1
                lastSeq = s
            } else {
                _ = Darwin.sched_yield()
            }
        }
        wait(for: [done], timeout: 10.0)
        XCTAssertNil(writerErr.get())
        XCTAssertGreaterThan(consistentReads, 0)
    }

    func testRealUnixSocketRoundTripOddRequestIDsInterleavedPingAndPermissions() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-sp-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let sockPath = tmpDir.appendingPathComponent("owod.sock").path

        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        var dirStat = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(tmpDir.path, &dirStat), 0)
        XCTAssertEqual(dirStat.st_mode & 0o777, 0o700)
        var sockStat = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(sockPath, &sockStat), 0)
        XCTAssertEqual(sockStat.st_mode & 0o777, 0o600)

        let serverDone = expectation(description: "server handled odd-ID hello + service.register + interleaved ping + state.publish + service.call")
        let serverError = LockedErrorBox()

        DispatchQueue.global().async {
            do {
                let conn = try server.acceptVerified()
                defer { conn.close() }
                guard conn.peer.euid == Darwin.geteuid(), conn.peer.pid == ProcessInfo.processInfo.processIdentifier else {
                    throw OwoCtlError.peerAuth("unexpected peer identity")
                }

                // 1. hello (must have odd id == 1)
                let env1 = try Self.readEnvelope(from: conn)
                guard case .req(let id1, let m1, _) = env1, m1 == "hello", id1 == 1 else {
                    throw OwoCtlError.invalidFrame("expected hello with odd id 1")
                }
                let helloRes: [String: JSONValue] = [
                    "protocol": .string("owo-ctl"),
                    "negotiated_protocol_version": .string("2.0.0"),
                    "server_protocol_version": .string("2.0.0"),
                    "server_min_protocol_version": .string("2.0.0"),
                    "daemon_version": .string("2.0.0"),
                    "session_id": .string("ses_0123456789abcdef"),
                    "max_frame_bytes": .int(262_144),
                    "ping_interval_ms": .int(0),
                    "idle_timeout_ms": .int(45_000),
                    "capabilities": .array([.string("commands"), .string("state")]),
                    "snapshot": .object(["theme_preset": .string("owo_brass"), "config_rev": .int(1)]),
                    "features": .array([.string(FEATURE_INBAND_STREAMS), .string(FEATURE_RPC_CANCEL)]),
                    "hub_epoch": .int(1),
                ]
                try Self.writeEnvelope(.resOk(id: id1, result: helloRes), to: conn)

                // 2. service.register (must have odd id == 3); inject an interleaved ping before replying!
                let env2 = try Self.readEnvelope(from: conn)
                guard case .req(let id2, let m2, let p2) = env2, m2 == "service.register", id2 == 3 else {
                    throw OwoCtlError.invalidFrame("expected service.register with odd id 3")
                }
                guard p2["service_id"]?.stringValue == "speak" else {
                    throw OwoCtlError.invalidParams("expected service_id=speak")
                }
                try Self.writeEnvelope(.ping(tsMs: 777), to: conn)
                let pong = try Self.readEnvelope(from: conn)
                guard case .pong(let ts) = pong, ts == 777 else {
                    throw OwoCtlError.invalidFrame("expected pong 777 to interleaved ping")
                }
                try Self.writeEnvelope(.resOk(id: id2, result: [
                    "registered": .bool(true),
                    "service_id": .string("speak"),
                    "registry_rev": .int(1),
                ]), to: conn)

                // 3. state.publish (odd id == 5)
                let env3 = try Self.readEnvelope(from: conn)
                guard case .req(let id3, let m3, _) = env3, m3 == "state.publish", id3 == 5 else {
                    throw OwoCtlError.invalidFrame("expected state.publish with odd id 5")
                }
                try Self.writeEnvelope(.resOk(id: id3, result: ["ok": .bool(true)]), to: conn)

                // 4. service.call (hw Tier 3 overlay lease, odd id == 7)
                let env4 = try Self.readEnvelope(from: conn)
                guard case .req(let id4, let m4, let p4) = env4, m4 == "service.call", id4 == 7 else {
                    throw OwoCtlError.invalidFrame("expected service.call with odd id 7")
                }
                guard p4["service_id"]?.stringValue == "hw",
                      p4["action"]?.stringValue == "lease_acquire",
                      let args4 = p4["arguments"]?.objectValue,
                      args4["owner_id"]?.stringValue == "speak",
                      (args4["owner_pid"]?.intValue ?? 0) >= 1,
                      args4["audio_policy"]?.stringValue == "mute"
                else {
                    throw OwoCtlError.invalidParams("unexpected service.call")
                }
                try Self.writeEnvelope(.resOk(id: id4, result: [
                    "lease_id": .string("lease-real-sock-1"),
                    "tier": .int(3),
                    "tier_name": .string("overlay"),
                    "audio_policy": .string("mute"),
                    "audio_muted": .bool(true),
                    "ttl_ms": .int(30_000),
                ]), to: conn)
            } catch {
                serverError.set(error)
            }
            serverDone.fulfill()
        }

        let session = try OwoSpeakCtlSession<UnixSocketStream>.connect(path: sockPath)
        defer { session.close() }
        XCTAssertEqual(session.peer.euid, Darwin.geteuid())
        XCTAssertEqual(session.peer.pid, ProcessInfo.processInfo.processIdentifier)
        XCTAssertNotEqual(session.peer.auditToken, AuditToken.invalidSentinel)

        let hello = try session.handshake(.speakDefault())
        XCTAssertEqual(hello.negotiatedProtocolVersion, .v2_0_0)
        XCTAssertEqual(hello.pingIntervalMs, 0)

        let reg = try session.register(.speakDefault(abilities: SpeakController.buildAbilityManifest()))
        XCTAssertTrue(reg.registered)
        XCTAssertEqual(reg.serviceId, "speak")

        try session.publishState(StatePublishParams(
            serviceId: OwoCtlConstants.speakServiceID,
            key: "speak.status",
            summaryState: .idle,
            payload: ["state": .string("idle")],
            hostId: "local"
        ))

        let broker = OwoCtlHardwareOverlayBroker(transport: session)
        let lease = try broker.acquireOverlayLease(
            config: try OverlayLeaseConfig(ttlMs: 30_000),
            title: "Listening",
            activeTarget: "OwO Mux",
            nowMs: 1_000
        )
        XCTAssertEqual(lease.leaseId, "lease-real-sock-1")
        XCTAssertEqual(lease.tier, 3)
        XCTAssertEqual(lease.layer, "overlay")
        XCTAssertEqual(lease.audioPolicy, "mute")

        wait(for: [serverDone], timeout: 5.0)
        if let err = serverError.get() {
            XCTFail("server error: \(err)")
        }

        // Fail-closed: insecure 0644 socket permissions and symlink socket must be rejected.
        XCTAssertEqual(Darwin.chmod(sockPath, 0o644), 0)
        XCTAssertThrowsError(try SpeakPathPolicy.verifySocketFile(sockPath)) { err in
            guard case OwoCtlError.insecurePermissions = err else {
                return XCTFail("expected insecurePermissions, got \(err)")
            }
        }

        let symlinkPath = tmpDir.appendingPathComponent("link.sock").path
        try FileManager.default.createSymbolicLink(atPath: symlinkPath, withDestinationPath: sockPath)
        XCTAssertThrowsError(try SpeakPathPolicy.verifySocketFile(symlinkPath)) { err in
            guard case OwoCtlError.symlinkRefused = err else {
                return XCTFail("expected symlinkRefused, got \(err)")
            }
        }
    }

    func testConfigGetSubscribeEventsAndLKG0600Persistence() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-cfg-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let sockPath = tmpDir.appendingPathComponent("owod.sock").path

        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let serverDone = expectation(description: "server handled hello + config.get + events.subscribe")
        let serverErr = LockedErrorBox()

        DispatchQueue.global().async {
            do {
                let conn = try server.acceptVerified()
                defer { conn.close() }

                let helloReq = try Self.readEnvelope(from: conn)
                guard case .req(let hid, "hello", _) = helloReq else {
                    throw OwoCtlError.invalidFrame("expected hello")
                }
                try Self.writeEnvelope(.resOk(id: hid, result: [
                    "protocol": .string("owo-ctl"),
                    "negotiated_protocol_version": .string("2.0.0"),
                    "server_protocol_version": .string("2.0.0"),
                    "server_min_protocol_version": .string("2.0.0"),
                    "daemon_version": .string("2.0.0"),
                    "session_id": .string("ses_0123456789abcdef"),
                    "max_frame_bytes": .int(262_144),
                    "ping_interval_ms": .int(0),
                    "idle_timeout_ms": .int(45_000),
                    "capabilities": .array([.string("commands")]),
                    "snapshot": .object(["theme_preset": .string("owo_brass"), "config_rev": .int(1)]),
                    "features": .array([]),
                    "hub_epoch": .int(1),
                ]), to: conn)

                let req1 = try Self.readEnvelope(from: conn)
                guard case .req(let id1, let m1, let p1) = req1,
                      m1 == "config.get",
                      p1["file"]?.stringValue == "config"
                else {
                    throw OwoCtlError.invalidFrame("expected config.get file=config")
                }
                try Self.writeEnvelope(.resOk(id: id1, result: [
                    "config_rev": .int(7),
                    "file": .string("config"),
                    "config": .object([
                        "display.biome": .string("cyber-arcade"),
                        "speak.skin": .string("pixel-biome"),
                        "speak.encrypt": .bool(true),
                        "speak.compute_units": .string("cpuAndGPU"),
                        "speak.overlay_ttl_ms": .int(15_000),
                        "speak.native_minimal_only": .bool(true),
                    ]),
                ]), to: conn)

                let req2 = try Self.readEnvelope(from: conn)
                guard case .req(let id2, let m2, let p2) = req2,
                      m2 == "events.subscribe",
                      case .array(let topics)? = p2["topics"],
                      topics.compactMap(\.stringValue) == ["config.changed"]
                else {
                    throw OwoCtlError.invalidFrame("expected events.subscribe topics=[config.changed]")
                }
                try Self.writeEnvelope(.resOk(id: id2, result: [
                    "subscribed": .array([.string("config.changed")]),
                ]), to: conn)
            } catch {
                serverErr.set(error)
            }
            serverDone.fulfill()
        }

        let session = try OwoSpeakCtlSession<UnixSocketStream>.connect(path: sockPath)
        defer { session.close() }
        _ = try session.handshake(.speakDefault())

        let cfg = try session.fetchConfig(file: "config")
        XCTAssertEqual(cfg.skin, "pixel-biome")
        XCTAssertTrue(cfg.encrypt)
        XCTAssertEqual(cfg.computeUnits, "cpuAndGPU")
        XCTAssertEqual(cfg.computeMode, .cpuAndGPU)
        XCTAssertEqual(cfg.overlayTTLMs, 15_000)
        XCTAssertTrue(cfg.nativeMinimalOnly)

        let subRes = try session.subscribeEvents(EventSubscribeParams(topics: ["config.changed"]))
        XCTAssertEqual(subRes.subscribed, ["config.changed"])

        wait(for: [serverDone], timeout: 5.0)
        if let err = serverErr.get() {
            XCTFail("server error: \(err)")
        }

        let lkgURL = tmpDir.appendingPathComponent("speak-lkg/lkg-config.json")
        XCTAssertNil(try SpeakRuntimeConfig.loadLKG(from: lkgURL))
        try SpeakRuntimeConfig.saveLKG(cfg, to: lkgURL)

        var st = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(lkgURL.path, &st), 0)
        XCTAssertEqual(st.st_mode & 0o777, 0o600)
        XCTAssertEqual(try SpeakRuntimeConfig.loadLKG(from: lkgURL), cfg)

        XCTAssertEqual(Darwin.chmod(lkgURL.path, 0o644), 0)
        XCTAssertThrowsError(try SpeakRuntimeConfig.loadLKG(from: lkgURL))

        let linkLKG = tmpDir.appendingPathComponent("speak-lkg/link-lkg.json")
        try FileManager.default.createSymbolicLink(atPath: linkLKG.path, withDestinationPath: lkgURL.path)
        XCTAssertThrowsError(try SpeakRuntimeConfig.loadLKG(from: linkLKG)) { err in
            guard case OwoeVaultError.symlinkRefused = err else {
                return XCTFail("expected symlinkRefused for symlinked LKG, got \(err)")
            }
        }
    }

    func testSetGlobalConfigEntriesAllowlistsDisplayBiomeAndRejectsDisplayModeAndPalette() throws {
        let daemonUID = Darwin.geteuid()
        let daemonToken = try AuditToken(words: [0, daemonUID, Darwin.getegid(), 0, 0, 4242, 0, 9])
        let daemonPeer = VerifiedPeer(
            euid: daemonUID,
            egid: Darwin.getegid(),
            pid: 4242,
            pidversion: 9,
            auditToken: daemonToken
        )

        let transport = InMemoryCtlTransport(queuedFrames: [
            try WireCodec.encodeEnvelope(.resOk(id: 1, result: ["ok": .bool(true)])),
            try WireCodec.encodeEnvelope(.resOk(id: 3, result: ["ok": .bool(true)])),
        ])
        let session = OwoSpeakCtlSession(transport: transport, peer: daemonPeer)

        // Allowlisted: display.biome and speak.* succeed.
        let biomeRes = try session.setGlobalConfigEntries([
            SpeakConfigEntry(key: "display.biome", value: .string("nord-clean")),
        ])
        XCTAssertEqual(biomeRes["ok"]?.boolValue, true)

        let speakRes = try session.setGlobalConfigEntries([
            SpeakConfigEntry(key: "speak.skin", value: .string("auto")),
        ])
        XCTAssertEqual(speakRes["ok"]?.boolValue, true)

        // Fail-closed: display.mode, display.palette, and unrelated global keys are rejected with invalidParams.
        for forbiddenKey in ["display.mode", "display.palette", "mux.theme", "core.log_level"] {
            XCTAssertThrowsError(try session.setGlobalConfigEntries([
                SpeakConfigEntry(key: forbiddenKey, value: .string("fun")),
            ])) { err in
                guard case OwoCtlError.invalidParams(let msg) = err else {
                    XCTFail("expected OwoCtlError.invalidParams for '\(forbiddenKey)', got \(err)")
                    return
                }
                XCTAssertTrue(msg.contains(forbiddenKey))
            }
        }
        XCTAssertEqual(transport.writtenFrames.count, 2, "rejected keys must never hit the wire")
    }

    func testSpeakRuntimeConfigDisplaySyncEffectiveSkinAndBackwardCompatLKG() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-cfg-display-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])

        // 0. Default display.biome is Biome #1 ("minimal") with color_scheme "slate-dark" -> native-minimal.
        XCTAssertEqual(SpeakRuntimeConfig.defaultDisplayBiome, "minimal")
        XCTAssertEqual(SpeakRuntimeConfig.defaultDisplayColorScheme, "slate-dark")
        XCTAssertEqual(SpeakRuntimeConfig.defaultConfig.displayBiome, "minimal")
        XCTAssertEqual(SpeakRuntimeConfig.defaultConfig.displayColorScheme, "slate-dark")
        XCTAssertEqual(SpeakRuntimeConfig.defaultConfig.skin, "native-minimal")
        XCTAssertEqual(SpeakRuntimeConfig.canonicalMinimalBiomes, ["minimal"])
        XCTAssertEqual(SpeakRuntimeConfig.canonicalColorSchemes.count, 5)
        XCTAssertEqual(SpeakRuntimeConfig.supportedMinimalBiomes.count, 6)
        XCTAssertEqual(SpeakRuntimeConfig.supportedPixelBiomes.count, 10)
        XCTAssertEqual(SpeakRuntimeConfig.supportedBiomes.count, 16)
        XCTAssertTrue(SpeakRuntimeConfig.supportedMinimalBiomes.contains("minimal"))
        XCTAssertTrue(SpeakRuntimeConfig.supportedMinimalBiomes.contains("high-contrast"))
        for slug in SpeakRuntimeConfig.supportedMinimalBiomes {
            let cfg = SpeakRuntimeConfig(displayBiome: slug)
            XCTAssertEqual(cfg.displayBiome, slug)
            XCTAssertEqual(cfg.displayPalette, slug == "minimal" ? "slate-dark" : slug)
            XCTAssertEqual(cfg.skin, "native-minimal", "minimal pack '\(slug)' must map to native-minimal")
        }
        for slug in SpeakRuntimeConfig.supportedPixelBiomes {
            let cfg = SpeakRuntimeConfig(displayBiome: slug)
            XCTAssertEqual(cfg.displayBiome, slug)
            XCTAssertEqual(cfg.skin, "pixel-biome", "pixel biome '\(slug)' must map to pixel-biome")
        }

        // 1. Flat display.biome drives effective skin directly without display.mode.
        let funCfg = SpeakRuntimeConfig.parse(fromConfigResult: [
            "config": .object([
                "display.biome": .string("sakura-shrine"),
                "display.palette": .string("nord-clean"),
                "display.reduce_motion": .bool(true),
            ]),
        ])
        XCTAssertEqual(funCfg.displayBiome, "sakura-shrine")
        XCTAssertEqual(funCfg.displayPalette, "nord-clean")
        XCTAssertTrue(funCfg.reduceMotion)
        XCTAssertNil(funCfg.skinOverride)
        XCTAssertEqual(funCfg.skin, "pixel-biome")

        // 2. speak.skin="auto" or explicit legacy speak.skin never overrides global display.biome.
        let autoCfg = SpeakRuntimeConfig.parse(fromConfigResult: [
            "display.biome": .string("space"),
            "speak.skin": .string("auto"),
            "accessibility.reduce_motion": .bool(true),
        ])
        XCTAssertNil(autoCfg.skinOverride)
        XCTAssertEqual(autoCfg.skin, "pixel-biome")
        XCTAssertEqual(autoCfg.displayBiome, "space")
        XCTAssertTrue(autoCfg.reduceMotion)

        let overrideCfg = SpeakRuntimeConfig.parse(fromConfigResult: [
            "display.biome": .string("cyber-arcade"),
            "speak.skin": .string("native-minimal"),
        ])
        XCTAssertEqual(overrideCfg.skinOverride, "native-minimal")
        XCTAssertEqual(overrideCfg.skin, "pixel-biome")

        // 3. Nested display/accessibility/speak objects with minimal BiomePack.
        let nestedCfg = SpeakRuntimeConfig.parse(fromConfigResult: [
            "display": .object([
                "biome": .string("paper-light"),
            ]),
            "accessibility": .object([
                "reduce_motion": .bool(false),
            ]),
        ])
        XCTAssertEqual(nestedCfg.displayBiome, "paper-light")
        XCTAssertEqual(nestedCfg.displayPalette, "paper-light")
        XCTAssertFalse(nestedCfg.reduceMotion)
        XCTAssertEqual(nestedCfg.skin, "native-minimal")

        // 4. Unknown values fall back safely to canonical defaults ("minimal" + "slate-dark").
        let unknownCfg = SpeakRuntimeConfig.parse(fromConfigResult: [
            "display.biome": .string("unknown-biome"),
            "display.palette": .string("nord-clean"),
            "speak.skin": .string("unknown-skin"),
        ])
        XCTAssertEqual(unknownCfg.displayBiome, "minimal", "present invalid display.biome must not fall through to legacy display.palette")
        XCTAssertEqual(unknownCfg.displayColorScheme, "slate-dark")
        XCTAssertEqual(unknownCfg.displayPalette, "slate-dark")
        XCTAssertNil(unknownCfg.skinOverride)
        XCTAssertEqual(unknownCfg.skin, "native-minimal")

        // 4b. updatingDisplayBiome canonicalizes Biome #1 presets to display.biome="minimal" + display.color_scheme="<preset>",
        //     clears skinOverride, and rejects unknown slugs fail-closed.
        let switchedToMinimal = try overrideCfg.updatingDisplayBiome("  NORD-CLEAN  ")
        XCTAssertEqual(switchedToMinimal.displayBiome, "minimal")
        XCTAssertEqual(switchedToMinimal.displayColorScheme, "nord-clean")
        XCTAssertEqual(switchedToMinimal.displayPalette, "nord-clean")
        XCTAssertEqual(switchedToMinimal.skin, "native-minimal")
        XCTAssertNil(switchedToMinimal.skinOverride)
        let switchedToPixel = try switchedToMinimal.updatingDisplayBiome("halloween")
        XCTAssertEqual(switchedToPixel.displayBiome, "halloween")
        XCTAssertEqual(switchedToPixel.skin, "pixel-biome")
        XCTAssertThrowsError(try switchedToPixel.updatingDisplayBiome("volcano-lair")) { err in
            guard case OwoCtlError.invalidParams = err else {
                XCTFail("expected invalidParams for unknown biome, got \(err)")
                return
            }
        }

        // 5. Backward-compatible decoding of legacy lkg-config.json (missing display.biome).
        let legacyJSON = """
        {
          "speak.compute_units": "cpuAndGPU",
          "speak.encrypt": true,
          "speak.native_minimal_only": false,
          "speak.overlay_ttl_ms": 20000,
          "speak.skin": "pixel-biome"
        }
        """
        let legacyURL = tmpDir.appendingPathComponent("legacy-lkg.json")
        try SpeakVault.atomicWrite0600(data: Data(legacyJSON.utf8), to: legacyURL, ensureSecureParent: true)
        let decodedLegacy = try XCTUnwrap(try SpeakRuntimeConfig.loadLKG(from: legacyURL))
        XCTAssertEqual(decodedLegacy.skin, "native-minimal")
        XCTAssertEqual(decodedLegacy.skinOverride, "pixel-biome")
        XCTAssertEqual(decodedLegacy.displayBiome, "minimal")
        XCTAssertEqual(decodedLegacy.displayColorScheme, "slate-dark")
        XCTAssertEqual(decodedLegacy.displayPalette, "slate-dark")
        XCTAssertFalse(decodedLegacy.reduceMotion)

        // 5b. Legacy LKG lacking display.biome but carrying valid display.palette migrates to that minimal pack.
        let legacyPaletteJSON = """
        {
          "display.palette": "graphite",
          "speak.encrypt": false
        }
        """
        let legacyPaletteURL = tmpDir.appendingPathComponent("legacy-palette-lkg.json")
        try SpeakVault.atomicWrite0600(data: Data(legacyPaletteJSON.utf8), to: legacyPaletteURL, ensureSecureParent: true)
        let decodedPaletteLegacy = try XCTUnwrap(try SpeakRuntimeConfig.loadLKG(from: legacyPaletteURL))
        XCTAssertEqual(decodedPaletteLegacy.displayBiome, "graphite")
        XCTAssertEqual(decodedPaletteLegacy.displayPalette, "graphite")
        XCTAssertEqual(decodedPaletteLegacy.skin, "native-minimal")

        // 6. Round-trip saveLKG/loadLKG preserves all display.* fields (both with nil and non-nil skinOverride).
        let roundTripURL = tmpDir.appendingPathComponent("modern-lkg.json")
        try SpeakRuntimeConfig.saveLKG(funCfg, to: roundTripURL)
        XCTAssertEqual(try SpeakRuntimeConfig.loadLKG(from: roundTripURL), funCfg)
        try SpeakRuntimeConfig.saveLKG(overrideCfg, to: roundTripURL)
        XCTAssertEqual(try SpeakRuntimeConfig.loadLKG(from: roundTripURL), overrideCfg)
    }

    func testStaleSpeakSkinNeverOverridesGlobalDisplayBiome() throws {
        // Global display.biome="nord-clean" with stale speak.skin="pixel-biome" must resolve to native-minimal.
        let staleMinimal = SpeakRuntimeConfig.parse(fromConfigResult: [
            "config": .object([
                "display.biome": .string("nord-clean"),
                "display.palette": .string("paper-light"),
                "speak.skin": .string("pixel-biome"),
            ]),
        ])
        XCTAssertEqual(staleMinimal.displayBiome, "nord-clean")
        XCTAssertEqual(staleMinimal.displayPalette, "nord-clean")
        XCTAssertEqual(staleMinimal.skinOverride, "pixel-biome", "stale speak.skin stays detectable for auto-heal")
        XCTAssertEqual(staleMinimal.skin, "native-minimal", "global display.biome must win over stale speak.skin")

        // Inverse: global display.biome="cyber-arcade" with stale speak.skin="native-minimal" must resolve to pixel-biome.
        let stalePixel = SpeakRuntimeConfig.parse(fromConfigResult: [
            "display.biome": .string("cyber-arcade"),
            "speak.skin": .string("native-minimal"),
        ])
        XCTAssertEqual(stalePixel.skinOverride, "native-minimal")
        XCTAssertEqual(stalePixel.skin, "pixel-biome")

        // Mixed-case legacy speak.skin is normalized and still ignored in favor of global display.biome.
        let mixedCaseStale = SpeakRuntimeConfig.parse(fromConfigResult: [
            "config": .object([
                "display.biome": .string("slate-dark"),
                "speak.skin": .string("PIXEL-BIOME"),
            ]),
        ])
        XCTAssertEqual(mixedCaseStale.skinOverride, "pixel-biome")
        XCTAssertEqual(mixedCaseStale.skin, "native-minimal")

        // Local setting path must refuse re-introducing a sticky speak.skin override with invalidParams (PROG-019).
        XCTAssertThrowsError(try SpeakRuntimeConfig.defaultConfig.updatingSpeakSetting(
            key: "speak.skin",
            value: .string("pixel-biome"),
            markStandaloneDirty: true
        )) { err in
            guard case OwoCtlError.invalidParams(let msg) = err else {
                XCTFail("expected OwoCtlError.invalidParams, got \(err)")
                return
            }
            XCTAssertTrue(msg.contains("display.biome"))
        }
        XCTAssertThrowsError(try SpeakRuntimeConfig.defaultConfig.updatingSpeakSetting(
            key: "speak.skin",
            value: .string("native-minimal"),
            markStandaloneDirty: false
        )) { err in
            guard case OwoCtlError.invalidParams(let msg) = err else {
                XCTFail("expected OwoCtlError.invalidParams, got \(err)")
                return
            }
            XCTAssertTrue(msg.contains("display.biome"))
        }
        let cleared = try staleMinimal.updatingSpeakSetting(
            key: "speak.skin",
            value: .string("auto"),
            markStandaloneDirty: true
        )
        XCTAssertNil(cleared.skinOverride)
        XCTAssertTrue(cleared.standaloneDirtyKeys.isEmpty)
    }

    func testSpeakPositionConfigParsingNormalizationAndBackwardCompatLKG() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-cfg-pos-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])

        XCTAssertEqual(SpeakRuntimeConfig.defaultConfig.panelPosition, "bottom")

        let flatTop = SpeakRuntimeConfig.parse(fromConfigResult: [
            "config": .object([
                "speak.position": .string("  TOP  "),
            ]),
        ])
        XCTAssertEqual(flatTop.panelPosition, "top")

        let nestedTop = SpeakRuntimeConfig.parse(fromConfigResult: [
            "speak": .object([
                "position": .string("top"),
            ]),
        ])
        XCTAssertEqual(nestedTop.panelPosition, "top")

        let unknownPos = SpeakRuntimeConfig.parse(fromConfigResult: [
            "speak.position": .string("left-floating"),
        ])
        XCTAssertEqual(unknownPos.panelPosition, "bottom")

        // Legacy lkg-config.json without speak.position decodes backward-compatibly to "bottom".
        let legacyJSON = """
        {
          "speak.compute_units": "cpuAndNeuralEngine",
          "speak.encrypt": false,
          "speak.native_minimal_only": false,
          "speak.overlay_ttl_ms": 30000
        }
        """
        let legacyURL = tmpDir.appendingPathComponent("legacy-pos-lkg.json")
        try SpeakVault.atomicWrite0600(data: Data(legacyJSON.utf8), to: legacyURL, ensureSecureParent: true)
        let decodedLegacy = try XCTUnwrap(try SpeakRuntimeConfig.loadLKG(from: legacyURL))
        XCTAssertEqual(decodedLegacy.panelPosition, "bottom")

        // Round-trip saveLKG/loadLKG preserves "top" and "bottom".
        let roundTripURL = tmpDir.appendingPathComponent("pos-lkg.json")
        try SpeakRuntimeConfig.saveLKG(flatTop, to: roundTripURL)
        XCTAssertEqual(try SpeakRuntimeConfig.loadLKG(from: roundTripURL), flatTop)
        XCTAssertEqual(try SpeakRuntimeConfig.loadLKG(from: roundTripURL)?.panelPosition, "top")
    }

    func testSpeakRuntimeConfigAutoPasteLanguageDirtyKeysAndReconciliation() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-cfg-sync-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])

        // Defaults: auto_paste=true, language="en-US", standaloneDirtyKeys=[]
        XCTAssertTrue(SpeakRuntimeConfig.defaultConfig.autoPaste)
        XCTAssertEqual(SpeakRuntimeConfig.defaultConfig.language, "en-US")
        XCTAssertEqual(SpeakRuntimeConfig.defaultConfig.standaloneDirtyKeys, [])

        // Backward-compatible decoding of legacy LKG lacking auto_paste, language, standalone_dirty_keys.
        let legacyJSON = """
        {
          "speak.encrypt": true,
          "speak.position": "top"
        }
        """
        let legacyURL = tmpDir.appendingPathComponent("legacy-sync-lkg.json")
        try SpeakVault.atomicWrite0600(data: Data(legacyJSON.utf8), to: legacyURL, ensureSecureParent: true)
        let decoded = try XCTUnwrap(try SpeakRuntimeConfig.loadLKG(from: legacyURL))
        XCTAssertTrue(decoded.autoPaste)
        XCTAssertEqual(decoded.language, "en-US")
        XCTAssertEqual(decoded.standaloneDirtyKeys, [])

        // Updating speak.* settings standalone marks them dirty; display.* writes fail closed.
        var local = try SpeakRuntimeConfig.defaultConfig.updatingSpeakSetting(
            key: "speak.auto_paste",
            value: .bool(false),
            markStandaloneDirty: true
        )
        local = try local.updatingSpeakSetting(
            key: "speak.language",
            value: .string("de-DE"),
            markStandaloneDirty: true
        )
        local = try local.updatingSpeakSetting(
            key: "speak.encrypt",
            value: .bool(true),
            markStandaloneDirty: true
        )
        XCTAssertThrowsError(try local.updatingSpeakSetting(
            key: "display.biome",
            value: .string("cyber-arcade"),
            markStandaloneDirty: true
        ))
        XCTAssertEqual(local.standaloneDirtyKeys, ["speak.auto_paste", "speak.encrypt", "speak.language"])

        // Persist and reload dirty keys cleanly.
        let lkgURL = tmpDir.appendingPathComponent("dirty-lkg.json")
        try SpeakRuntimeConfig.saveLKG(local, to: lkgURL)
        let reloaded = try XCTUnwrap(try SpeakRuntimeConfig.loadLKG(from: lkgURL))
        XCTAssertEqual(reloaded, local)
        XCTAssertEqual(reloaded.standaloneDirtyKeys, ["speak.auto_paste", "speak.encrypt", "speak.language"])

        // Reconciliation: owod has explicit speak.encrypt=false (owod wins!), but lacks speak.auto_paste and speak.language (local seeds!).
        let plan = SpeakRuntimeConfig.reconcileStandalone(
            localLKG: reloaded,
            remoteConfigResult: [
                "config": .object([
                    "speak.encrypt": .bool(false),
                    "display.biome": .string("cyber-arcade"),
                ]),
            ]
        )
        XCTAssertEqual(
            plan.entriesToSeed,
            [
                SpeakConfigEntry(key: "speak.auto_paste", value: .bool(false)),
                SpeakConfigEntry(key: "speak.language", value: .string("de-DE")),
            ]
        )
        XCTAssertFalse(plan.mergedConfig.encrypt, "explicit owod value must win over standalone dirty key")
        XCTAssertFalse(plan.mergedConfig.autoPaste, "unset owod key must keep seeded standalone value")
        XCTAssertEqual(plan.mergedConfig.language, "de-DE")
        XCTAssertEqual(plan.mergedConfig.displayBiome, "cyber-arcade")
        XCTAssertEqual(plan.mergedConfig.skin, "pixel-biome")
        XCTAssertEqual(plan.mergedConfig.standaloneDirtyKeys, [])
    }

    func testGoertzelVoiceBandExtractionAndPerceptualDBScaling() {
        let sampleRate = 48_000
        let n = 1_024

        func sineWave(freqHz: Double, amplitude: Float, count: Int = n) -> [Float] {
            (0..<count).map { i in
                amplitude * Float(sin(2.0 * Double.pi * freqHz * Double(i) / Double(sampleRate)))
            }
        }

        // Silence and ultra-quiet room floor (RMS ~0.0002, -74 dBFS) stay near zero (< 0.05).
        let silence = [Float](repeating: 0.0, count: n)
        let silentBands = VoiceActivityDetector.extractVisualBands8(samples: silence, sampleRateHz: sampleRate)
        XCTAssertEqual(silentBands.count, 8)
        XCTAssertTrue(silentBands.allSatisfy { $0 == 0.0 })

        let quietFloor = sineWave(freqHz: 400.0, amplitude: 0.00028)
        let quietBands = VoiceActivityDetector.extractVisualBands8(samples: quietFloor, sampleRateHz: sampleRate)
        XCTAssertTrue(quietBands.allSatisfy { $0 < 0.05 })

        // Broadband conversational-level speech (~0.012 RMS across voice harmonics 140..3200 Hz)
        // must drive multiple visual bars expressively (> 0.30), even inside a 4800-sample macOS tap buffer.
        let harmonics: [Double] = [145, 255, 420, 720, 1_180, 1_950, 3_100]
        var rawSpeech = [Float](repeating: 0.0, count: 4_800)
        for i in 0..<rawSpeech.count {
            var sum = 0.0
            for (hIdx, freq) in harmonics.enumerated() {
                sum += sin(2.0 * Double.pi * freq * Double(i) / Double(sampleRate) + Double(hIdx) * 0.7)
            }
            rawSpeech[i] = Float(sum)
        }
        let rawRMS = sqrt(rawSpeech.reduce(0.0) { $0 + Double($1 * $1) } / Double(rawSpeech.count))
        let targetRMS = 0.012
        let conversationalSpeech = rawSpeech.map { Float(Double($0) * (targetRMS / rawRMS)) }
        let speechBands = VoiceActivityDetector.extractVisualBands8(samples: conversationalSpeech, sampleRateHz: sampleRate)
        let activeBarCount = speechBands.filter { $0 > 0.30 }.count
        XCTAssertGreaterThanOrEqual(
            activeBarCount,
            5,
            "Conversational broadband speech (RMS=0.012) must drive >=5 bars above 0.30, got \(speechBands)"
        )

        // Pure 400 Hz tone excites band 2 (320-550 Hz) strongly while keeping distant bands low.
        let midLow = sineWave(freqHz: 400.0, amplitude: 0.08)
        let midLowBands = VoiceActivityDetector.extractVisualBands8(samples: midLow, sampleRateHz: sampleRate)
        XCTAssertGreaterThan(midLowBands[2], 0.65)
        XCTAssertGreaterThan(midLowBands[2], midLowBands[6] + 0.50)
        XCTAssertGreaterThan(midLowBands[2], midLowBands[7] + 0.50)

        // High formant (3000 Hz, band 6: 2500-4000 Hz) dominates low band 0 and band 1.
        let highTone = sineWave(freqHz: 3_000.0, amplitude: 0.08)
        let highBands = VoiceActivityDetector.extractVisualBands8(samples: highTone, sampleRateHz: sampleRate)
        XCTAssertGreaterThan(highBands[6], 0.65)
        XCTAssertGreaterThan(highBands[6], highBands[0] + 0.50)
        XCTAssertGreaterThan(highBands[6], highBands[1] + 0.50)

        // Monotonic perceptual dB scaling across soft / normal / loud levels in band 4 (950-1600 Hz).
        let soft = VoiceActivityDetector.extractVisualBands8(samples: sineWave(freqHz: 1_200.0, amplitude: 0.008), sampleRateHz: sampleRate)[4]
        let normal = VoiceActivityDetector.extractVisualBands8(samples: sineWave(freqHz: 1_200.0, amplitude: 0.03), sampleRateHz: sampleRate)[4]
        let loud = VoiceActivityDetector.extractVisualBands8(samples: sineWave(freqHz: 1_200.0, amplitude: 0.20), sampleRateHz: sampleRate)[4]
        XCTAssertGreaterThan(soft, 0.25)
        XCTAssertGreaterThan(normal, soft + 0.15)
        XCTAssertGreaterThan(loud, normal + 0.15)

        // Expanding 8 spectral bands to 32 SHM bands round-trips cleanly through SpeakState.normalizedBands.
        let expanded32 = VoiceActivityDetector.expandBands8To32(speechBands)
        XCTAssertEqual(expanded32.count, 32)
        XCTAssertEqual(SpeakState.normalizedBands(expanded32), speechBands)
    }

    func testWaitForNextFrameOrWakeInfiniteTimeoutWakesOnPipeFramePeerEOFAndLocalClose() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-wake-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let sockPath = tmpDir.appendingPathComponent("owod.sock").path

        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let acceptedSem = DispatchSemaphore(value: 0)
        final class StreamBox: @unchecked Sendable {
            private let lock = NSLock()
            var stream: UnixSocketStream?
            func set(_ s: UnixSocketStream) { lock.withLock { stream = s } }
            func get() -> UnixSocketStream? { lock.withLock { stream } }
        }
        let serverConnBox = StreamBox()
        let acceptErr = LockedErrorBox()

        DispatchQueue.global().async {
            do {
                serverConnBox.set(try server.acceptVerified())
            } catch {
                acceptErr.set(error)
            }
            acceptedSem.signal()
        }

        let session = try OwoSpeakCtlSession<UnixSocketStream>.connect(path: sockPath)
        defer { session.close() }
        XCTAssertEqual(acceptedSem.wait(timeout: .now() + 5.0), .success)
        if let err = acceptErr.get() { XCTFail("accept failed: \(err)") }
        let serverConn = try XCTUnwrap(serverConnBox.get())
        defer { serverConn.close() }

        let wakePipe = try WakePipe()
        defer { wakePipe.close() }

        // 1. Infinite timeout (`timeoutMs: -1`) blocks until WakePipe signal arrives, then returns nil promptly.
        let wakeDone = expectation(description: "woke on WakePipe with timeoutMs = -1")
        let wakeErr = LockedErrorBox()
        let wakeStart = DispatchTime.now().uptimeNanoseconds
        DispatchQueue.global().async {
            do {
                let frame = try session.waitForNextFrameOrWake(timeoutMs: -1, wakePipe: wakePipe)
                XCTAssertNil(frame)
            } catch {
                wakeErr.set(error)
            }
            wakeDone.fulfill()
        }
        Thread.sleep(forTimeInterval: 0.04)
        wakePipe.signal()
        wait(for: [wakeDone], timeout: 2.0)
        XCTAssertNil(wakeErr.get())
        let wakeElapsedMs = Double(DispatchTime.now().uptimeNanoseconds - wakeStart) / 1_000_000.0
        XCTAssertGreaterThanOrEqual(wakeElapsedMs, 30.0, "timeoutMs: -1 must actually block rather than busy-return")

        // 2. Infinite timeout wakes immediately on incoming WireFrame (both with wakePipe and without wakePipe).
        let frameDone = expectation(description: "woke on incoming ping frame with timeoutMs = -1")
        let frameErr = LockedErrorBox()
        DispatchQueue.global().async {
            do {
                let frame = try session.waitForNextFrameOrWake(timeoutMs: -1, wakePipe: wakePipe)
                XCTAssertEqual(frame, .control(.ping(tsMs: 1234)))
            } catch {
                frameErr.set(error)
            }
            frameDone.fulfill()
        }
        Thread.sleep(forTimeInterval: 0.03)
        try Self.writeEnvelope(.ping(tsMs: 1234), to: serverConn)
        wait(for: [frameDone], timeout: 2.0)
        XCTAssertNil(frameErr.get())

        // 2b. Simultaneous incoming WireFrame + WakePipe signal returns the frame AND preserves the wake signal.
        try Self.writeEnvelope(.ping(tsMs: 2468), to: serverConn)
        wakePipe.signal()
        Thread.sleep(forTimeInterval: 0.02)
        let simultaneousFrame = try session.waitForNextFrameOrWake(timeoutMs: -1, wakePipe: wakePipe)
        XCTAssertEqual(simultaneousFrame, .control(.ping(tsMs: 2468)))
        let preservedWake = try session.waitForNextFrameOrWake(timeoutMs: 200, wakePipe: wakePipe)
        XCTAssertNil(preservedWake, "simultaneous socketReadableAndWoken must preserve wake signal for next wait")

        // 3. waitForNextFrame(timeoutMs: -1) (no wakePipe) also blocks cleanly and receives incoming frames.
        let directDone = expectation(description: "waitForNextFrame(-1) received ping")
        let directErr = LockedErrorBox()
        DispatchQueue.global().async {
            do {
                let frame = try session.waitForNextFrame(timeoutMs: -1)
                XCTAssertEqual(frame, .control(.ping(tsMs: 5678)))
            } catch {
                directErr.set(error)
            }
            directDone.fulfill()
        }
        Thread.sleep(forTimeInterval: 0.03)
        try Self.writeEnvelope(.ping(tsMs: 5678), to: serverConn)
        wait(for: [directDone], timeout: 2.0)
        XCTAssertNil(directErr.get())

        // 4. Local session.close() unblocks an infinite waitForNextFrameOrWake(-1, wakePipe: nil) cleanly.
        let closeDone = expectation(description: "local close unblocked infinite poll")
        let closeErr = LockedErrorBox()
        DispatchQueue.global().async {
            do {
                _ = try session.waitForNextFrameOrWake(timeoutMs: -1, wakePipe: nil)
            } catch {
                closeErr.set(error)
            }
            closeDone.fulfill()
        }
        Thread.sleep(forTimeInterval: 0.03)
        session.close()
        wait(for: [closeDone], timeout: 2.0)
        XCTAssertNotNil(closeErr.get(), "closed socket must fail waitForNextFrameOrWake cleanly")

        // 5. Peer EOF (`serverConn2.close()`) unblocks an infinite waitForNextFrameOrWake(-1) cleanly.
        let acceptedSem2 = DispatchSemaphore(value: 0)
        let serverConnBox2 = StreamBox()
        let acceptErr2 = LockedErrorBox()
        DispatchQueue.global().async {
            do {
                serverConnBox2.set(try server.acceptVerified())
            } catch {
                acceptErr2.set(error)
            }
            acceptedSem2.signal()
        }
        let session2 = try OwoSpeakCtlSession<UnixSocketStream>.connect(path: sockPath)
        defer { session2.close() }
        XCTAssertEqual(acceptedSem2.wait(timeout: .now() + 5.0), .success)
        if let err = acceptErr2.get() { XCTFail("accept2 failed: \(err)") }
        let serverConn2 = try XCTUnwrap(serverConnBox2.get())

        let eofDone = expectation(description: "peer EOF unblocked infinite poll")
        let eofErr = LockedErrorBox()
        DispatchQueue.global().async {
            do {
                _ = try session2.waitForNextFrameOrWake(timeoutMs: -1, wakePipe: wakePipe)
            } catch {
                eofErr.set(error)
            }
            eofDone.fulfill()
        }
        Thread.sleep(forTimeInterval: 0.03)
        serverConn2.close()
        wait(for: [eofDone], timeout: 2.0)
        XCTAssertNotNil(eofErr.get(), "peer EOF must fail waitForNextFrameOrWake cleanly")

        // 6. Closed WakePipe throws EBADF instead of spinning at 100% CPU.
        let closedWakePipe = try WakePipe()
        closedWakePipe.close()
        let session3 = try OwoSpeakCtlSession<UnixSocketStream>.connect(path: sockPath)
        defer { session3.close() }
        XCTAssertThrowsError(try session3.waitForNextFrameOrWake(timeoutMs: -1, wakePipe: closedWakePipe))
    }

    func testSpeakSessionCleanTimeoutLateRepliesUnknownMismatchMidFrameTimeoutAndInterleavedRecovery() throws {
        let daemonUID = Darwin.geteuid()
        let daemonToken = try AuditToken(words: [0, daemonUID, Darwin.getegid(), 0, 0, 4242, 0, 9])
        let daemonPeer = VerifiedPeer(
            euid: daemonUID,
            egid: Darwin.getegid(),
            pid: 4242,
            pidversion: 9,
            auditToken: daemonToken
        )

        func makeHelloOkFrame(id: UInt64) throws -> Data {
            try WireCodec.encodeEnvelope(.resOk(id: id, result: [
                "protocol": .string("owo-ctl"),
                "negotiated_protocol_version": .string("2.0.0"),
                "server_protocol_version": .string("2.0.0"),
                "server_min_protocol_version": .string("2.0.0"),
                "daemon_version": .string("2.0.0"),
                "session_id": .string("ses_0123456789abcdef"),
                "max_frame_bytes": .int(262_144),
                "ping_interval_ms": .int(0),
                "idle_timeout_ms": .int(45_000),
                "capabilities": .array([.string("commands"), .string("state")]),
                "snapshot": .object(["theme_preset": .string("owo_brass"), "config_rev": .int(1)]),
                "features": .array([]),
                "hub_epoch": .int(1),
            ]))
        }

        // 1. Clean frame-boundary timeout on callService (id=3), followed by late resOk(3) + resOk(5) on sendRequest.
        // Proves callService and sendRequest share one abandonedRequestIds set (exact #570 auth.perm_report -> hw.lease_acquire sequence).
        let scripted = ScriptedCtlTransport(actions: [
            .frame(try makeHelloOkFrame(id: 1)),
            .headerTimeout,
            .frame(try WireCodec.encodeEnvelope(.resOk(id: 3, result: ["late": .bool(true)]))),
            .frame(try WireCodec.encodeEnvelope(.resOk(id: 5, result: ["lease_id": .string("lease_t3_000001")]))),
            // Next: clean timeout on sendRequest (id=7), followed by late resErr(7) + resOk(9).
            .headerTimeout,
            .frame(try WireCodec.encodeEnvelope(.resErr(
                id: 7,
                error: ErrorObject(code: .timeout, message: "late timeout error", retryable: true)
            ))),
            .frame(try WireCodec.encodeEnvelope(.resOk(id: 9, result: ["recovered": .bool(true)]))),
        ])
        let session = OwoSpeakCtlSession(transport: scripted, peer: daemonPeer)
        _ = try session.handshake(.speakDefault())

        XCTAssertThrowsError(try session.callService(ServiceCallParams(serviceId: "auth", action: "perm_report", timeoutMs: 2_000))) { err in
            guard case OwoCtlError.timeout = err else {
                return XCTFail("expected clean timeout on id 3, got \(err)")
            }
        }
        XCTAssertFalse(scripted.isClosed, "clean frame-boundary timeout must keep transport open")

        let leaseRes = try session.sendRequest(method: "service.call", params: ["service_id": .string("hw"), "action": .string("lease_acquire")])
        XCTAssertEqual(leaseRes["lease_id"]?.stringValue, "lease_t3_000001")
        XCTAssertFalse(scripted.isClosed)

        XCTAssertThrowsError(try session.sendRequest(method: "service.call", params: ["service_id": .string("hw"), "action": .string("draw")])) { err in
            guard case OwoCtlError.timeout = err else {
                return XCTFail("expected clean timeout on id 7, got \(err)")
            }
        }
        let recoveredRes = try session.sendRequest(method: "config.get", params: [:])
        XCTAssertEqual(recoveredRes["recovered"]?.boolValue, true)
        XCTAssertFalse(scripted.isClosed)
        XCTAssertFalse(session.isPoisoned)

        // 2. Unknown mismatched ID fails closed, poisons & closes transport, and fires onPoisoned once.
        let mismatchTransport = ScriptedCtlTransport(actions: [
            .frame(try makeHelloOkFrame(id: 1)),
            .frame(try WireCodec.encodeEnvelope(.resOk(id: 77, result: [:]))),
        ])
        let mismatchSession = OwoSpeakCtlSession(transport: mismatchTransport, peer: daemonPeer)
        let mismatchPoisonCount = LockedCounter()
        mismatchSession.setOnPoisoned { mismatchPoisonCount.increment() }
        _ = try mismatchSession.handshake(.speakDefault())

        XCTAssertThrowsError(try mismatchSession.sendRequest(method: "config.get", params: [:])) { err in
            guard case OwoCtlError.invalidFrame(let msg) = err else {
                return XCTFail("expected invalidFrame on unknown mismatch, got \(err)")
            }
            XCTAssertTrue(msg.contains("77"))
        }
        XCTAssertTrue(mismatchSession.isPoisoned)
        XCTAssertTrue(mismatchTransport.isClosed)
        XCTAssertEqual(mismatchPoisonCount.value, 1)
        // Subsequent call fails closed with EBADF and does not re-fire onPoisoned.
        XCTAssertThrowsError(try mismatchSession.sendRequest(method: "config.get", params: [:])) { err in
            guard case OwoCtlError.ioError(_, let code, _) = err else {
                return XCTFail("expected EBADF on poisoned session, got \(err)")
            }
            XCTAssertEqual(code, EBADF)
        }
        XCTAssertEqual(mismatchPoisonCount.value, 1)

        // 3. Mid-frame partial-read timeout (header consumed, payload timed out) fails closed + closes + fires onPoisoned.
        let sampleFrame = try WireCodec.encodeEnvelope(.resOk(id: 3, result: ["ok": .bool(true)]))
        let midFrameTransport = ScriptedCtlTransport(actions: [
            .frame(try makeHelloOkFrame(id: 1)),
            .payloadTimeout(header: Data(sampleFrame.prefix(FRAME_HEADER_LEN))),
        ])
        let midFrameSession = OwoSpeakCtlSession(transport: midFrameTransport, peer: daemonPeer)
        let midPoisonCount = LockedCounter()
        midFrameSession.setOnPoisoned { midPoisonCount.increment() }
        _ = try midFrameSession.handshake(.speakDefault())

        XCTAssertThrowsError(try midFrameSession.sendRequest(method: "config.get", params: [:])) { err in
            guard case OwoCtlError.invalidFrame(let msg) = err else {
                return XCTFail("expected invalidFrame on mid-frame payload timeout, got \(err)")
            }
            XCTAssertTrue(msg.contains("mid-frame timeout"))
        }
        XCTAssertTrue(midFrameSession.isPoisoned)
        XCTAssertTrue(midFrameTransport.isClosed)
        XCTAssertEqual(midPoisonCount.value, 1)

        // 4. Interleaved frame cap (1024): >64 succeeds directly, 1024 records abandoned ID & recovers on next request.
        var interleavedActions: [ScriptedCtlTransport.ReadAction] = [.frame(try makeHelloOkFrame(id: 1))]
        for i in 0..<100 {
            interleavedActions.append(.frame(try WireCodec.encodeEnvelope(.notify(
                method: "events.event",
                seq: UInt64(i + 1),
                tsMs: 1_000,
                params: ["n": .int(Int64(i))]
            ))))
        }
        interleavedActions.append(.frame(try WireCodec.encodeEnvelope(.resOk(id: 3, result: ["batch": .int(100)]))))
        for i in 0..<1_024 {
            interleavedActions.append(.frame(try WireCodec.encodeEnvelope(.notify(
                method: "events.event",
                seq: UInt64(101 + i),
                tsMs: 2_000,
                params: ["n": .int(Int64(i))]
            ))))
        }
        interleavedActions.append(.frame(try WireCodec.encodeEnvelope(.resOk(id: 5, result: ["stale": .bool(true)]))))
        interleavedActions.append(.frame(try WireCodec.encodeEnvelope(.resOk(id: 7, result: ["after_cap": .bool(true)]))))

        let interleavedTransport = ScriptedCtlTransport(actions: interleavedActions)
        let interleavedSession = OwoSpeakCtlSession(transport: interleavedTransport, peer: daemonPeer)
        _ = try interleavedSession.handshake(.speakDefault())

        let res100 = try interleavedSession.sendRequest(method: "config.get", params: [:])
        XCTAssertEqual(res100["batch"]?.intValue, 100)
        XCTAssertFalse(interleavedSession.isPoisoned)

        XCTAssertThrowsError(try interleavedSession.sendRequest(method: "config.get", params: [:])) { err in
            guard case OwoCtlError.invalidFrame(let msg) = err else {
                return XCTFail("expected invalidFrame at 1024 interleaved cap, got \(err)")
            }
            XCTAssertTrue(msg.contains("interleaved frame limit"))
        }
        XCTAssertFalse(interleavedSession.isPoisoned)
        XCTAssertEqual(interleavedSession.abandonedRequestCount, 1)

        let resAfterCap = try interleavedSession.sendRequest(method: "config.get", params: [:])
        XCTAssertEqual(resAfterCap["after_cap"]?.boolValue, true)
        XCTAssertEqual(interleavedSession.abandonedRequestCount, 0)
    }

    func testHardwareOverlayBrokerSetsExplicit3000msTimeoutOnAllHwCalls() throws {
        let recorder = RecordingRPCTransport()
        let broker = OwoCtlHardwareOverlayBroker(transport: recorder)
        let cfg = try OverlayLeaseConfig(ttlMs: 30_000)

        let lease = try broker.acquireOverlayLease(config: cfg, title: "Listening", activeTarget: nil, nowMs: 1_000)
        _ = try broker.renewOverlayLease(leaseId: lease.leaseId, config: cfg, nowMs: 26_000)
        try broker.drawOverlay(leaseId: lease.leaseId, commands: [["op": .string("present")]])
        try broker.releaseOverlayLease(leaseId: lease.leaseId, owner: cfg.owner)

        let calls = recorder.capturedCalls
        XCTAssertEqual(calls.count, 4)
        let expectedActions = ["lease_acquire", "lease_acquire", "draw", "lease_release"]
        for (idx, call) in calls.enumerated() {
            XCTAssertEqual(call.method, "service.call")
            XCTAssertEqual(call.params["service_id"]?.stringValue, "hw")
            XCTAssertEqual(call.params["action"]?.stringValue, expectedActions[idx])
            XCTAssertEqual(call.params["timeout_ms"]?.uint64Value, 3_000)
        }
    }

    func testOutboundPoisonClosesInboundAndUnblocksInfiniteWaitForReconnect() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-poison-rec-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let sockPath = tmpDir.appendingPathComponent("owod.sock").path

        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let serverReady = DispatchSemaphore(value: 0)
        let serverDone = expectation(description: "server accepted one full-duplex session and poisoned it")
        let serverErr = LockedErrorBox()

        DispatchQueue.global().async {
            do {
                let sessionServer = try server.acceptVerified(timeoutMs: 5_000)
                defer { sessionServer.close() }
                serverReady.signal()

                _ = try Self.readEnvelope(from: sessionServer)
                try Self.writeEnvelope(.resOk(id: 99, result: [:]), to: sessionServer)
                Thread.sleep(forTimeInterval: 0.25)
            } catch {
                serverErr.set(error)
                serverReady.signal()
            }
            serverDone.fulfill()
        }

        let session = try OwoSpeakCtlSession<UnixSocketStream>.connect(path: sockPath, timeoutMs: 2_000)
        defer { session.close() }
        XCTAssertEqual(serverReady.wait(timeout: .now() + 5.0), .success)

        let waitUnblocked = expectation(description: "waitForNextFrameOrWake(-1) unblocked when the unified session poisoned")
        let waitErr = LockedErrorBox()
        DispatchQueue.global().async {
            do {
                _ = try session.waitForNextFrameOrWake(timeoutMs: -1, wakePipe: nil)
            } catch {
                waitErr.set(error)
            }
            waitUnblocked.fulfill()
        }
        Thread.sleep(forTimeInterval: 0.04)

        XCTAssertThrowsError(try session.sendRequest(method: "config.get", params: [:])) { err in
            guard case OwoCtlError.invalidFrame(let msg) = err else {
                return XCTFail("expected invalidFrame on unknown mismatch, got \(err)")
            }
            XCTAssertTrue(msg.contains("99"))
        }
        XCTAssertTrue(session.isPoisoned)

        wait(for: [waitUnblocked], timeout: 2.0)
        XCTAssertNotNil(waitErr.get(), "poisoning the unified session must wake the serve loop for reconnect")
        wait(for: [serverDone], timeout: 5.0)
        if let err = serverErr.get() {
            XCTFail("server error: \(err)")
        }
    }

    private static func readEnvelope(from stream: UnixSocketStream) throws -> WireEnvelope {
        let hdr = try stream.readExact(count: FRAME_HEADER_LEN)
        let word = (UInt32(hdr[0]) << 24) | (UInt32(hdr[1]) << 16) | (UInt32(hdr[2]) << 8) | UInt32(hdr[3])
        guard case .json(let len) = try WireCodec.parseWireHeader(word) else {
            throw OwoCtlError.invalidFrame("expected JSON control frame")
        }
        let body = try stream.readExact(count: len)
        return try WireCodec.decodePayload(body)
    }

    private static func writeEnvelope(_ env: WireEnvelope, to stream: UnixSocketStream) throws {
        try stream.writeAll(try WireCodec.encodeEnvelope(env))
    }
}

private final class InMemoryCtlTransport: OwoCtlTransport {
    private var readBuffer = Data()
    private(set) var writtenFrames: [Data] = []

    init(queuedFrames: [Data]) {
        for frame in queuedFrames {
            readBuffer.append(frame)
        }
    }

    func readExact(count: Int) throws -> Data {
        guard readBuffer.count >= count else {
            throw OwoCtlError.invalidFrame("unexpected EOF in InMemoryCtlTransport")
        }
        let chunk = Data(readBuffer.prefix(count))
        readBuffer.removeFirst(count)
        return chunk
    }

    func writeAll(_ data: Data) throws {
        writtenFrames.append(data)
    }

    func pollReadable(timeoutMs: Int32) throws -> Bool {
        !readBuffer.isEmpty
    }

    func close() {
        readBuffer.removeAll()
    }
}

private final class ScriptedCtlTransport: OwoCtlTransport {
    enum ReadAction {
        case frame(Data)
        case headerTimeout
        case payloadTimeout(header: Data)
    }

    private var actions: [ReadAction]
    private var pendingPayload: Data?
    private var pendingPayloadTimeout = false
    private(set) var writtenFrames: [Data] = []
    private(set) var isClosed = false

    init(actions: [ReadAction]) {
        self.actions = actions
    }

    func readExact(count: Int) throws -> Data {
        guard !isClosed else {
            throw OwoCtlError.ioError(context: "readExact", code: EBADF, message: "transport is closed")
        }
        if pendingPayloadTimeout {
            pendingPayloadTimeout = false
            throw OwoCtlError.timeout("simulated mid-frame payload timeout")
        }
        if let payload = pendingPayload {
            guard payload.count >= count else {
                throw OwoCtlError.invalidFrame("short scripted payload")
            }
            let chunk = Data(payload.prefix(count))
            let rem = Data(payload.dropFirst(count))
            pendingPayload = rem.isEmpty ? nil : rem
            return chunk
        }
        guard !actions.isEmpty else {
            throw OwoCtlError.invalidFrame("unexpected EOF in ScriptedCtlTransport")
        }
        let next = actions.removeFirst()
        switch next {
        case .headerTimeout:
            throw OwoCtlError.timeout("simulated clean frame-boundary timeout")
        case .payloadTimeout(let header):
            precondition(header.count == count)
            pendingPayloadTimeout = true
            return header
        case .frame(let frame):
            guard frame.count >= count else {
                throw OwoCtlError.invalidFrame("short scripted frame")
            }
            let chunk = Data(frame.prefix(count))
            let rem = Data(frame.dropFirst(count))
            pendingPayload = rem.isEmpty ? nil : rem
            return chunk
        }
    }

    func writeAll(_ data: Data) throws {
        guard !isClosed else {
            throw OwoCtlError.ioError(context: "writeAll", code: EBADF, message: "transport is closed")
        }
        writtenFrames.append(data)
    }

    func pollReadable(timeoutMs: Int32) throws -> Bool {
        !isClosed && (pendingPayload != nil || !actions.isEmpty)
    }

    func close() {
        isClosed = true
        actions.removeAll()
        pendingPayload = nil
        pendingPayloadTimeout = false
    }
}

private final class LockedCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0

    func increment() {
        lock.withLock { count += 1 }
    }

    var value: Int {
        lock.withLock { count }
    }
}

private final class RecordingRPCTransport: OwoSpeakRPCTransport, @unchecked Sendable {
    struct Call: Sendable {
        let method: String
        let params: [String: JSONValue]
    }

    private let lock = NSLock()
    private var calls: [Call] = []

    var capturedCalls: [Call] {
        lock.withLock { calls }
    }

    func sendRequest(method: String, params: [String: JSONValue]) throws -> [String: JSONValue] {
        lock.withLock { calls.append(Call(method: method, params: params)) }
        return [
            "lease_id": .string("lease_t3_000001"),
            "tier": .int(3),
            "tier_name": .string("overlay"),
            "audio_policy": .string("mute"),
            "audio_muted": .bool(true),
            "ttl_ms": .int(30_000),
        ]
    }
}

private final class LockedErrorBox: @unchecked Sendable {
    private let lock = NSLock()
    private var error: Error?

    func set(_ err: Error) {
        lock.withLock { error = err }
    }

    func get() -> Error? {
        lock.withLock { error }
    }
}
