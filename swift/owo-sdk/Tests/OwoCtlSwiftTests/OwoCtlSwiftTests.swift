import Darwin
import Foundation
import XCTest
@testable import OwoCtlSwift

/// In-memory transport for deterministic protocol, interleaved push, and cold `launchd` tests.
private final class InMemoryTransport: OwoCtlTransport {
    private var readBuffer: Data
    private(set) var writtenBytes = Data()
    private(set) var isClosed = false

    init(incomingFrames: [Data] = []) {
        var combined = Data()
        for f in incomingFrames { combined.append(f) }
        self.readBuffer = combined
    }

    func enqueue(_ data: Data) {
        readBuffer.append(data)
    }

    func readExact(count: Int) throws -> Data {
        guard count >= 0 else {
            throw OwoCtlError.invalidParams("readExact count must be >= 0")
        }
        guard readBuffer.count >= count else {
            throw OwoCtlError.invalidFrame("in-memory EOF (\(readBuffer.count)/\(count))")
        }
        let chunk = readBuffer.prefix(count)
        readBuffer.removeFirst(count)
        return Data(chunk)
    }

    func writeAll(_ data: Data) throws {
        writtenBytes.append(data)
    }

    func pollReadable(timeoutMs: Int32) throws -> Bool {
        guard timeoutMs >= 0 else {
            throw OwoCtlError.invalidParams("pollReadable timeoutMs must be >= 0")
        }
        return !readBuffer.isEmpty
    }

    func close() {
        isClosed = true
    }
}

final class OwoCtlSwiftTests: XCTestCase {
    // MARK: - Wire Framing & Fail-Closed Negative Tests

    func testEnvelopeRoundTripAllVariantsAndUInt64Precision() throws {
        let bigUInt: UInt64 = UInt64(Int64.max) + 123_456
        let envelopes: [WireEnvelope] = [
            .req(id: 1, method: "hello", params: ["protocol": .string("owo-ctl"), "big": .uint(bigUInt)]),
            .resOk(id: 1, result: ["registered": .bool(true), "registry_rev": .uint(bigUInt)]),
            .resErr(id: 3, error: ErrorObject(code: .cycleDetected, message: "loop blocked", retryable: false)),
            .notify(method: "log.emit", seq: bigUInt, tsMs: 1_700_000_000, params: ["message": .string("macro.fired")]),
            .ping(tsMs: bigUInt),
            .pong(tsMs: bigUInt),
        ]

        for env in envelopes {
            let encoded = try WireCodec.encodeEnvelope(env)
            let declaredLen = WireCodec.readBigEndianUInt32(encoded, offset: 0)
            XCTAssertEqual(Int(declaredLen), encoded.count - FRAME_HEADER_LEN)
            let decoded = try WireCodec.decodeEnvelopeFrame(encoded)
            XCTAssertEqual(decoded, env)
        }
    }

    func testInbandBit31AndReservedBit30FailClosed() throws {
        let payload = Data([0xDE, 0xAD, 0xBE, 0xEF])
        let inbandBytes = try WireCodec.encodeInbandFrame(streamId: 7, payload: payload)
        let headerWord = WireCodec.readBigEndianUInt32(inbandBytes, offset: 0)
        XCTAssertNotEqual(headerWord & INBAND_FRAME_BIT, 0)
        XCTAssertEqual(headerWord & CBOR_RESERVED_BIT, 0)

        let decoded = try WireCodec.decodeWireFrame(inbandBytes)
        XCTAssertEqual(decoded, .inband(InbandFrame(streamId: 7, payload: payload)))

        XCTAssertThrowsError(try WireCodec.decodeEnvelopeFrame(inbandBytes)) { err in
            guard case OwoCtlError.invalidFrame = err else {
                return XCTFail("Expected invalidFrame, got \(err)")
            }
        }

        // Bit 30 (reserved CBOR), zero-length, short inband (< 4 B), and legacy NDJSON crosstalk.
        XCTAssertThrowsError(try WireCodec.parseWireHeader(CBOR_RESERVED_BIT | 16)) { err in
            guard case OwoCtlError.invalidFrame = err else { return XCTFail("Expected invalidFrame, got \(err)") }
        }
        XCTAssertThrowsError(try WireCodec.parseWireHeader(0)) { err in
            guard case OwoCtlError.invalidFrame = err else { return XCTFail("Expected invalidFrame, got \(err)") }
        }
        XCTAssertThrowsError(try WireCodec.parseWireHeader(INBAND_FRAME_BIT | 3)) { err in
            guard case OwoCtlError.invalidFrame = err else { return XCTFail("Expected invalidFrame, got \(err)") }
        }
        XCTAssertThrowsError(try WireCodec.parseWireHeader(0x7B22_7479)) { err in
            guard case OwoCtlError.frameTooLarge = err else { return XCTFail("Expected frameTooLarge, got \(err)") }
        }

        // Strict envelope negative checks: unknown field, id=0, ok=true with error.
        let unknownField = Data(#"{"type":"ping","ts_ms":1,"extra":true}"#.utf8)
        XCTAssertThrowsError(try WireCodec.decodePayload(unknownField))
        let zeroId = Data(#"{"type":"req","id":0,"method":"hello","params":{}}"#.utf8)
        XCTAssertThrowsError(try WireCodec.decodePayload(zeroId))
        let okWithError = Data(#"{"type":"res","id":1,"ok":true,"result":{},"error":{"code":"INTERNAL_ERROR","message":"x"}}"#.utf8)
        XCTAssertThrowsError(try WireCodec.decodePayload(okWithError))
    }

    func testMinimalRustWireDefaultsOpenRiskTierAndSemverLeadingZeroRejection() throws {
        // Minimal Rust-serialized JSON omitting `#[serde(default, skip_serializing_if = ...)]` fields.
        let minHello = Data(#"{"protocol":"owo-ctl","protocol_version":"2.0.0","min_protocol_version":"2.0.0","role":"product","client":{"version":"2.0.0","pid":12,"instance_id":"i1"}}"#.utf8)
        let hello = try JSONDecoder().decode(HelloParams.self, from: minHello)
        XCTAssertEqual(hello.maxFrameBytes, UInt32(MAX_FRAME_BYTES))
        XCTAssertTrue(hello.features.isEmpty)

        let minCall = Data(#"{"service_id":"buddy","action":"animate"}"#.utf8)
        let call = try JSONDecoder().decode(ServiceCallParams.self, from: minCall)
        XCTAssertTrue(call.arguments.isEmpty)
        XCTAssertTrue(call.callStack.isEmpty)

        let minCmd = Data(#"{"name":"buddy.ping","description":"Ping","input_schema":{},"output_schema":{},"risk_tier":"future_tier","requires_approval":false}"#.utf8)
        let cmd = try JSONDecoder().decode(CommandSpec.self, from: minCmd)
        XCTAssertEqual(cmd.riskTier, .unknown("future_tier"))
        XCTAssertFalse(cmd.idempotent)

        let minSurf = Data(#"{"surface":"mux","title":"Mux","description":"Terminal"}"#.utf8)
        let surf = try JSONDecoder().decode(SurfaceSpec.self, from: minSurf)
        XCTAssertFalse(surf.supportsCapture)
        XCTAssertFalse(surf.supportsInject)

        // LogLevel.off decodes cleanly.
        let offLevel = try JSONDecoder().decode(LogLevel.self, from: Data(#""off""#.utf8))
        XCTAssertEqual(offLevel, .off)

        // Leading zeros in SemVer fail closed.
        XCTAssertThrowsError(try ProtocolVersion(parsing: "01.0.0"))
        XCTAssertNoThrow(try ProtocolVersion(parsing: "2.0.0"))
    }

    func testHelloSnapshotAndHelloResultWireCompatibility() throws {
        let decoder = JSONDecoder()

        // v2 wire format: `owod` omits `theme_preset` (`None`, `skip_serializing_if = "Option::is_none"`).
        let v2Snap = try decoder.decode(HelloSnapshot.self, from: Data(#"{"config_rev":1}"#.utf8))
        XCTAssertEqual(v2Snap, HelloSnapshot(themePreset: "owo_brass", configRev: 1))

        // v2 wire format with unknown forward-compat field.
        let forwardSnap = try decoder.decode(
            HelloSnapshot.self,
            from: Data(#"{"config_rev":4,"future_snap":42}"#.utf8)
        )
        XCTAssertEqual(forwardSnap, HelloSnapshot(themePreset: "owo_brass", configRev: 4))

        // Explicit null `theme_preset` and empty object defaults.
        let nullPresetSnap = try decoder.decode(
            HelloSnapshot.self,
            from: Data(#"{"theme_preset":null,"config_rev":5}"#.utf8)
        )
        XCTAssertEqual(nullPresetSnap, HelloSnapshot(themePreset: "owo_brass", configRev: 5))

        let emptySnap = try decoder.decode(HelloSnapshot.self, from: Data(#"{}"#.utf8))
        XCTAssertEqual(emptySnap, HelloSnapshot(themePreset: "owo_brass", configRev: 0))

        // Legacy wire format with `theme_preset` present.
        let legacyBrass = try decoder.decode(
            HelloSnapshot.self,
            from: Data(#"{"theme_preset":"owo_brass","config_rev":1}"#.utf8)
        )
        XCTAssertEqual(legacyBrass, HelloSnapshot(themePreset: "owo_brass", configRev: 1))

        let legacyCustom = try decoder.decode(
            HelloSnapshot.self,
            from: Data(#"{"theme_preset":"midnight_teal","config_rev":9}"#.utf8)
        )
        XCTAssertEqual(legacyCustom, HelloSnapshot(themePreset: "midnight_teal", configRev: 9))

        // Malformed `theme_preset` type still fails closed.
        XCTAssertThrowsError(
            try decoder.decode(HelloSnapshot.self, from: Data(#"{"theme_preset":123,"config_rev":1}"#.utf8))
        )

        // Full `HelloResult` matching live `owod` v2 payload (omits `theme_preset`, includes `protocol_compat`
        // and unknown forward-compat snapshot key, omits optional `features`/`client_id`/`hub_epoch`).
        let liveV2HelloJSON = Data(#"""
        {
          "protocol": "owo-ctl",
          "negotiated_protocol_version": "2.0.0",
          "server_protocol_version": "2.0.0",
          "server_min_protocol_version": "2.0.0",
          "protocol_compat": "current",
          "daemon_version": "2.0.0",
          "session_id": "ses_0123456789abcdef",
          "max_frame_bytes": 262144,
          "ping_interval_ms": 0,
          "idle_timeout_ms": 45000,
          "capabilities": ["registry", "state"],
          "snapshot": {"config_rev": 1, "future_snap": 42}
        }
        """#.utf8)
        let v2Result = try decoder.decode(HelloResult.self, from: liveV2HelloJSON)
        try v2Result.validate()
        XCTAssertEqual(v2Result.snapshot, HelloSnapshot(themePreset: "owo_brass", configRev: 1))
        XCTAssertTrue(v2Result.features.isEmpty)
        XCTAssertNil(v2Result.clientId)
        XCTAssertNil(v2Result.hubEpoch)

        // Legacy `HelloResult` with `theme_preset` present via `decodeFromJSONObject` (client handshake path).
        let legacyObj: [String: JSONValue] = [
            "protocol": .string("owo-ctl"),
            "negotiated_protocol_version": .string("2.0.0"),
            "server_protocol_version": .string("2.0.0"),
            "server_min_protocol_version": .string("2.0.0"),
            "daemon_version": .string("2.0.0"),
            "session_id": .string("ses_0123456789abcdef"),
            "max_frame_bytes": .uint(UInt64(MAX_FRAME_BYTES)),
            "ping_interval_ms": .uint(0),
            "idle_timeout_ms": .uint(45_000),
            "capabilities": .array([.string("registry")]),
            "snapshot": .object(["theme_preset": .string("owo_brass"), "config_rev": .uint(1)]),
            "features": .array([.string(FEATURE_INBAND_STREAMS)]),
            "client_id": .string("cli_legacy"),
            "hub_epoch": .uint(2),
        ]
        let legacyResult = try decodeFromJSONObject(HelloResult.self, from: legacyObj)
        try legacyResult.validate()
        XCTAssertEqual(legacyResult.snapshot, HelloSnapshot(themePreset: "owo_brass", configRev: 1))
        XCTAssertEqual(legacyResult.features, [FEATURE_INBAND_STREAMS])
        XCTAssertEqual(legacyResult.clientId, "cli_legacy")
        XCTAssertEqual(legacyResult.hubEpoch, 2)
    }

    func testJsonDepthLimit64PassesAnd65FailsClosed() throws {
        let okNested = Data((String(repeating: "[", count: 64) + String(repeating: "]", count: 64)).utf8)
        XCTAssertNoThrow(try WireCodec.checkJsonDepth(okNested, maxDepth: 64))

        let tooDeep = Data((String(repeating: "[", count: 65) + String(repeating: "]", count: 65)).utf8)
        XCTAssertThrowsError(try WireCodec.checkJsonDepth(tooDeep, maxDepth: 64)) { err in
            XCTAssertEqual(err as? OwoCtlError, .jsonDepthExceeded(maxDepth: 64))
        }

        let inString = Data(#"{"text":"{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{"}"#.utf8)
        XCTAssertNoThrow(try WireCodec.checkJsonDepth(inString, maxDepth: 64))
    }

    func testTrailingNewlineAndInvalidUtf8FailClosed() {
        let trailingLF = Data("{\"type\":\"ping\",\"ts_ms\":1}\n".utf8)
        XCTAssertThrowsError(try WireCodec.decodePayload(trailingLF)) { err in
            guard case OwoCtlError.invalidFrame = err else { return XCTFail("Expected invalidFrame, got \(err)") }
        }

        let badUtf8 = Data([0xFF, 0xFE, 0x80])
        XCTAssertThrowsError(try WireCodec.decodePayload(badUtf8)) { err in
            guard case OwoCtlError.invalidUtf8 = err else { return XCTFail("Expected invalidUtf8, got \(err)") }
        }
    }

    // MARK: - Peer Auth & Cold launchd Re-Verification

    func testAuditTokenAndLaunchdActivationValidation() throws {
        XCTAssertThrowsError(try validateAuditTokenFields(.zero, expectedEuid: 501)) { err in
            guard case OwoCtlError.peerAuth = err else { return XCTFail("Expected peerAuth, got \(err)") }
        }
        XCTAssertThrowsError(try validateAuditTokenFields(.invalidSentinel, expectedEuid: 501)) { err in
            guard case OwoCtlError.peerAuth = err else { return XCTFail("Expected peerAuth, got \(err)") }
        }

        // Negative-cast PID (> Int32.max) and egid/pid mismatches MUST fail closed.
        let overflowPidToken = try AuditToken(words: [0, 501, 20, 501, 20, UInt32(Int32.max) + 1, 0, 1])
        XCTAssertThrowsError(try validateAuditTokenFields(overflowPidToken, expectedEuid: 501))

        let sameUidToken = try AuditToken(words: [0, 501, 20, 501, 20, 4242, 0, 99])
        XCTAssertThrowsError(try validateAuditTokenFields(sameUidToken, expectedEuid: 501, expectedEgid: 21, expectedPid: 4242))
        XCTAssertThrowsError(try validateAuditTokenFields(sameUidToken, expectedEuid: 501, expectedEgid: 20, expectedPid: 4243))

        let direct = try validateLaunchdActivationPeer(
            peerUid: 501, peerGid: 20, peerPid: 4242, expectedUid: 501,
            auditToken: sameUidToken, allowLaunchdActivation: false
        )
        XCTAssertEqual(direct, .directSameUid)

        let launchdToken = try AuditToken(words: [0, 0, 0, 0, 0, 1, 0, 1])
        let cold = try validateLaunchdActivationPeer(
            peerUid: 0, peerGid: 0, peerPid: 1, expectedUid: 501,
            auditToken: launchdToken, allowLaunchdActivation: true
        )
        XCTAssertEqual(cold, .coldLaunchd)

        XCTAssertThrowsError(try validateLaunchdActivationPeer(
            peerUid: 0, peerGid: 0, peerPid: 1, expectedUid: 501,
            auditToken: launchdToken, allowLaunchdActivation: false
        )) { err in
            XCTAssertEqual(err as? OwoCtlError, .peerUidMismatch(peerUid: 0, expectedUid: 501))
        }

        // Warm handoff succeeds when token.euid == expectedUid and fails closed when token.euid mismatches.
        let warmToken = try AuditToken(words: [0, 501, 20, 501, 20, 8888, 0, 7])
        XCTAssertEqual(try validateLaunchdActivationPeer(
            peerUid: 0, peerGid: 0, peerPid: 8888, expectedUid: 501,
            auditToken: warmToken, allowLaunchdActivation: true
        ), .warmHandoff)

        let wrongWarmToken = try AuditToken(words: [0, 502, 20, 502, 20, 8888, 0, 7])
        XCTAssertThrowsError(try validateLaunchdActivationPeer(
            peerUid: 0, peerGid: 0, peerPid: 8888, expectedUid: 501,
            auditToken: wrongWarmToken, allowLaunchdActivation: true
        )) { err in
            XCTAssertEqual(err as? OwoCtlError, .peerUidMismatch(peerUid: 502, expectedUid: 501))
        }
    }

    func testColdLaunchdPostHandshakeReverificationAndInterleavedFrames() throws {
        let helloResult = HelloResult(
            daemonVersion: "2.0.0",
            sessionId: "ses_0123456789abcdef",
            maxFrameBytes: UInt32(MAX_FRAME_BYTES),
            pingIntervalMs: 0,
            idleTimeoutMs: 45_000,
            capabilities: ["registry", "state"],
            snapshot: HelloSnapshot(themePreset: "owo_brass", configRev: 1),
            features: [FEATURE_INBAND_STREAMS],
            clientId: "cli_test_1",
            hubEpoch: 3
        )
        let resFrame = try WireCodec.encodeEnvelope(.resOk(id: 1, result: try encodeToJSONObject(helloResult)))
        let pingFrame = try WireCodec.encodeEnvelope(.ping(tsMs: 777))
        let notifyFrame = try WireCodec.encodeEnvelope(.notify(
            method: "state.delta",
            seq: 9,
            tsMs: 1_700_000_000,
            params: ["service_id": .string("buddy"), "key": .string("minigame"), "removed": .bool(false), "updated_at_unix_ms": .int(100)]
        ))
        let callResFrame = try WireCodec.encodeEnvelope(.resOk(id: 3, result: ["ok": .bool(true)]))

        let launchdToken = try AuditToken(words: [0, 0, 0, 0, 0, 1, 0, 1])
        let launchdPeer = VerifiedPeer(euid: 0, egid: 0, pid: 1, pidversion: 1, auditToken: launchdToken)

        let daemonToken = try AuditToken(words: [0, 501, 20, 501, 20, 5150, 0, 12])
        let daemonPeer = VerifiedPeer(euid: 501, egid: 20, pid: 5150, pidversion: 12, auditToken: daemonToken)

        let helloParams = HelloParams(
            role: .product,
            client: ClientIdentity(serviceId: "macros", version: "2.0.0", pid: 999, instanceId: "inst-1"),
            features: [FEATURE_INBAND_STREAMS]
        )

        // 1. Transitions cleanly from cold launchd to user-UID daemon AND survives interleaved ping + notify during RPC.
        let unsignedPolicy = PeerAuthPolicy(allowLaunchdActivation: true, verifyCodeSigning: false)
        let okTransport = InMemoryTransport(incomingFrames: [resFrame, pingFrame, notifyFrame, callResFrame])
        let okClient = OwoCtlClient(
            transport: okTransport,
            peer: launchdPeer,
            authPolicy: unsignedPolicy,
            reverifyPeer: { _, _ in daemonPeer }
        )
        let negotiated = try okClient.handshake(helloParams)
        XCTAssertEqual(negotiated.hubEpoch, 3)
        XCTAssertEqual(okClient.peer.pid, 5150)

        let callResult = try okClient.callService(ServiceCallParams(
            serviceId: "buddy", action: "animate", arguments: [:], callStack: ["macros"]
        ))
        XCTAssertEqual(callResult["ok"]?.boolValue, true)

        // Verify interleaved notify was preserved (not dropped!) and surfaced immediately via waitForNextFrame(0).
        XCTAssertTrue(okClient.hasBufferedIncoming)
        let bufferedFrame = try okClient.waitForNextFrame(timeoutMs: 0)
        XCTAssertFalse(okClient.hasBufferedIncoming)
        guard case .some(.control(.notify("state.delta", 9, _, _))) = bufferedFrame else {
            return XCTFail("Expected buffered state.delta notify, got \(String(describing: bufferedFrame))")
        }

        // 2. Fails closed if peer stays at launchd or reverifyPeer is nil.
        let stuckClient = OwoCtlClient(
            transport: InMemoryTransport(incomingFrames: [resFrame]),
            peer: launchdPeer,
            reverifyPeer: { _, _ in launchdPeer }
        )
        XCTAssertThrowsError(try stuckClient.handshake(helloParams))
        XCTAssertFalse(stuckClient.isHandshaken)

        let noReverifyClient = OwoCtlClient(
            transport: InMemoryTransport(incomingFrames: [resFrame]),
            peer: launchdPeer,
            reverifyPeer: nil
        )
        XCTAssertThrowsError(try noReverifyClient.handshake(helloParams))
    }

    // MARK: - Socket Path Resolution, Permissions & Listener Safety

    func testSocketPathResolutionAndFallback() throws {
        let viaOwoHome = try resolveSocketPath(
            envCtlSock: nil, envRuntimeDir: nil, envOwoHome: "/tmp/owo-root",
            homeDir: "/tmp/ignored", darwinTempDir: "/var/folders/xx"
        )
        XCTAssertEqual(viaOwoHome, "/tmp/owo-root/global/run/owod.sock")

        let viaHome = try resolveSocketPath(
            envCtlSock: nil, envRuntimeDir: nil, envOwoHome: nil,
            homeDir: "/tmp/home-a", darwinTempDir: "/var/folders/xx"
        )
        XCTAssertEqual(viaHome, "/tmp/home-a/.owo/global/run/owod.sock")

        let longHome = "/tmp/" + String(repeating: "a", count: 95)
        let viaFallback = try resolveSocketPath(
            envCtlSock: nil, envRuntimeDir: nil, envOwoHome: longHome,
            homeDir: nil, darwinTempDir: "/tmp/dtmp"
        )
        XCTAssertEqual(viaFallback, "/tmp/dtmp/owo/owod.sock")

        XCTAssertThrowsError(try validateSocketPath("/tmp/../etc/owod.sock"))
    }

    func testListenerProtectsActiveSocketAndEnsuresIntermediateDirModes() throws {
        let baseDir = "/tmp/owo-safe-\(UUID().uuidString.prefix(8))"
        let nestedDir = "\(baseDir)/global/run"
        let sockPath = "\(nestedDir)/owod.sock"
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let listener1 = try UnixSocketListener.bind(path: sockPath)
        defer { listener1.close() }

        // Every newly created intermediate directory must have mode 0700 (zero group/world bits).
        for dir in [baseDir, "\(baseDir)/global", nestedDir] {
            var st = stat()
            XCTAssertEqual(Darwin.lstat(dir, &st), 0)
            XCTAssertEqual(UInt32(st.st_mode) & 0o077, 0, "Intermediate dir \(dir) exposed group/world bits")
        }

        // Second bind on the same live socket MUST fail closed WITHOUT unlinking the live socket.
        XCTAssertThrowsError(try UnixSocketListener.bind(path: sockPath))
        var sockStat = stat()
        XCTAssertEqual(Darwin.lstat(sockPath, &sockStat), 0, "Failed second bind must not unlink live socket")
        XCTAssertEqual(sockStat.st_mode & S_IFMT, S_IFSOCK)
    }

    func testRealUnixSocketRoundTripWithLocalPeerToken() throws {
        let baseDir = "/tmp/owo-ctl-swift-\(UUID().uuidString.prefix(8))"
        let runDir = "\(baseDir)/run"
        let sockPath = "\(runDir)/owod.sock"
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        final class ServerResultBox: @unchecked Sendable {
            private let lock = NSLock()
            var error: Error?
            var logMessage: String?

            func setLog(_ msg: String?) { lock.lock(); logMessage = msg; lock.unlock() }
            func setError(_ err: Error) { lock.lock(); error = err; lock.unlock() }
            func snapshot() -> (Error?, String?) { lock.lock(); defer { lock.unlock() }; return (error, logMessage) }
        }

        let serverReady = expectation(description: "server handled hello + service.register + events.subscribe + service.call + log.emit")
        let resultBox = ServerResultBox()

        DispatchQueue.global(qos: .userInitiated).async {
            do {
                let conn = try listener.acceptVerified(timeoutMs: 3_000)
                defer { conn.close() }

                XCTAssertEqual(conn.peer.euid, Darwin.geteuid())
                XCTAssertEqual(conn.peer.pid, Darwin.getpid())
                XCTAssertFalse(conn.peer.auditToken.isAllZero)
                XCTAssertFalse(conn.peer.auditToken.isInvalidSentinel)

                func readFrame() throws -> WireEnvelope {
                    let hdr = try conn.readExact(count: FRAME_HEADER_LEN)
                    let word = try WireCodec.readHeaderWord(hdr)
                    let len = try WireCodec.validateJsonFrameHeader(word)
                    return try WireCodec.decodePayload(try conn.readExact(count: len))
                }

                guard case .req(let helloId, "hello", _) = try readFrame() else {
                    throw OwoCtlError.invalidFrame("expected hello request")
                }
                let helloRes = HelloResult(
                    daemonVersion: "2.0.0",
                    sessionId: "ses_abcdef0123456789",
                    pingIntervalMs: 0,
                    idleTimeoutMs: 45_000,
                    capabilities: ["registry", "state", "events", "log"],
                    features: [FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL],
                    clientId: "cli_unix_rt",
                    hubEpoch: 7
                )
                try conn.writeAll(
                    try WireCodec.encodeEnvelope(.resOk(id: helloId, result: try encodeToJSONObject(helloRes)))
                )

                guard case .req(let regId, "service.register", let regParams) = try readFrame() else {
                    throw OwoCtlError.invalidFrame("expected service.register request")
                }
                XCTAssertEqual(regParams["service_id"]?.stringValue, "macros")
                let regRes = RegisterResult(registered: true, serviceId: "macros", registryRev: 1)
                try conn.writeAll(
                    try WireCodec.encodeEnvelope(.resOk(id: regId, result: try encodeToJSONObject(regRes)))
                )

                guard case .req(let subId, "events.subscribe", let subParams) = try readFrame() else {
                    throw OwoCtlError.invalidFrame("expected events.subscribe request")
                }
                XCTAssertEqual(
                    subParams["topics"]?.arrayValue?.compactMap(\.stringValue),
                    ["hw.input.key", "config.changed"]
                )
                try conn.writeAll(
                    try WireCodec.encodeEnvelope(.resOk(id: subId, result: [
                        "subscribed": .array([.string("hw.input.key"), .string("config.changed")]),
                        "hub_epoch": .int(7),
                        "seq": .int(1),
                        "resync_required": .bool(false),
                        "replayed_events": .array([]),
                    ]))
                )

                guard case .req(let callId, "service.call", let callParams) = try readFrame() else {
                    throw OwoCtlError.invalidFrame("expected service.call request")
                }
                XCTAssertEqual(callParams["service_id"]?.stringValue, "buddy")
                XCTAssertEqual(callParams["action"]?.stringValue, "minigame_input")
                try conn.writeAll(
                    try WireCodec.encodeEnvelope(.resOk(id: callId, result: ["accepted": .bool(true)]))
                )

                guard case .notify("log.emit", _, _, let logParams) = try readFrame() else {
                    throw OwoCtlError.invalidFrame("expected log.emit notify")
                }
                resultBox.setLog(logParams["message"]?.stringValue)
            } catch {
                resultBox.setError(error)
            }
            serverReady.fulfill()
        }

        let client = try OwoCtlClient.connect(path: sockPath, timeoutMs: 3_000)
        defer { client.close() }
        XCTAssertEqual(client.peer.euid, Darwin.geteuid())
        XCTAssertEqual(client.peer.pid, Darwin.getpid())

        let helloRes = try client.handshake(HelloParams(
            role: .product,
            client: ClientIdentity(
                serviceId: "macros",
                version: "2.0.0",
                pid: UInt32(Darwin.getpid()),
                instanceId: "test-rt"
            ),
            features: [FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL]
        ))
        XCTAssertEqual(helloRes.clientId, "cli_unix_rt")
        XCTAssertEqual(client.hubEpoch, 7)

        let regRes = try client.register(RegisterParams(
            serviceId: "macros",
            version: "2.0.0",
            pid: UInt32(Darwin.getpid()),
            capabilities: ["commands", "events", "state"],
            abilities: AbilityManifest()
        ))
        XCTAssertTrue(regRes.registered)
        XCTAssertEqual(regRes.serviceId, "macros")

        let subRes = try client.subscribeEvents(EventSubscribeParams(
            topics: ["hw.input.key", "config.changed"]
        ))
        XCTAssertEqual(subRes.subscribed, ["hw.input.key", "config.changed"])
        XCTAssertEqual(subRes.hubEpoch, 7)
        XCTAssertEqual(subRes.seq, 1)

        let callResult = try client.callService(ServiceCallParams(
            serviceId: "buddy",
            action: "minigame_input",
            arguments: ["key": .string("k1")],
            callStack: ["macros"]
        ))
        XCTAssertEqual(callResult["accepted"]?.boolValue, true)

        try client.emitLog(LogEmitParams(
            service: "macros",
            kind: .event,
            message: "macro.fired",
            payload: .object(["key": .string("k1")])
        ))

        wait(for: [serverReady], timeout: 5.0)
        let (finalServerError, finalLogMsg) = resultBox.snapshot()

        XCTAssertNil(finalServerError)
        XCTAssertEqual(finalLogMsg, "macro.fired")
    }

    func testInsecureSocketPermissionsAndSymlinkFailClosed() throws {
        let baseDir = "/tmp/owo-perm-\(UUID().uuidString.prefix(8))"
        let sockPath = "\(baseDir)/owod.sock"
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        XCTAssertEqual(Darwin.chmod(sockPath, 0o644), 0)
        XCTAssertThrowsError(try verifySocketFile(sockPath)) { err in
            guard case OwoCtlError.insecurePermissions = err else {
                return XCTFail("Expected insecurePermissions, got \(err)")
            }
        }

        let linkPath = "\(baseDir)/link.sock"
        XCTAssertEqual(Darwin.chmod(sockPath, 0o600), 0)
        XCTAssertEqual(Darwin.symlink(sockPath, linkPath), 0)
        XCTAssertThrowsError(try verifySocketFile(linkPath)) { err in
            guard case OwoCtlError.symlinkRefused = err else {
                return XCTFail("Expected symlinkRefused, got \(err)")
            }
        }

        // Insecure parent dir 0755 fails closed.
        XCTAssertEqual(Darwin.chmod(baseDir, 0o755), 0)
        XCTAssertThrowsError(try verifySocketDir(baseDir)) { err in
            guard case OwoCtlError.insecurePermissions = err else {
                return XCTFail("Expected insecurePermissions on dir, got \(err)")
            }
        }
    }

    func testCallStackMaxDepthAndCycleDetection() throws {
        let depth7 = ["s1", "s2", "s3", "s4", "s5", "s6", "s7"]
        let depth8 = try validateCallStack(depth7, targetService: "s8")
        XCTAssertEqual(depth8.count, MAX_CALL_STACK_DEPTH)

        XCTAssertThrowsError(try validateCallStack(depth8, targetService: "s9")) { err in
            guard case OwoCtlError.cycleDetected = err else {
                return XCTFail("Expected cycleDetected at max depth, got \(err)")
            }
        }

        XCTAssertThrowsError(try validateCallStack(["macros", "buddy"], targetService: "macros")) { err in
            guard case OwoCtlError.cycleDetected = err else {
                return XCTFail("Expected cycleDetected on re-entrant cycle, got \(err)")
            }
        }

        XCTAssertFalse(isValidServiceId("my_service"))
        XCTAssertTrue(isValidServiceId("my-service"))
    }

    // MARK: - Component Manifest (`owo-component.json`) Validation

    func testRepositoryOwoComponentJsonIsValidAndRejectsViolations() throws {
        let sdkRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let manifestURL = sdkRoot
            .deletingLastPathComponent()
            .appendingPathComponent("owo-macros")
            .appendingPathComponent("owo-component.json")
        let data = try Data(contentsOf: manifestURL)
        let manifest = try ComponentManifest.loadAndValidate(data: data)
        XCTAssertEqual(manifest.schemaVersion, 2)
        XCTAssertEqual(manifest.serviceId, "macros")
        XCTAssertEqual(manifest.launch.bundleName, "OwO Macros.app")
        XCTAssertEqual(manifest.launch.executableRel, "Contents/MacOS/owo-macrosd")
        XCTAssertNil(manifest.launch.binRel)

        let badPath = "/" + "Users/example/bin/owo-macrosd"
        let adrViolation = Data("""
        {
          "schema_version": 2,
          "service_id": "macros",
          "version": "2.0.0",
          "launch": { "bin_rel": "\(badPath)" }
        }
        """.utf8)
        XCTAssertThrowsError(try ComponentManifest.loadAndValidate(data: adrViolation))

        let sideSock = Data("""
        {
          "schema_version": 2,
          "service_id": "macros",
          "version": "2.0.0",
          "direct_socket_path": "run/side.sock",
          "launch": { "bin_rel": "bin/owo-macrosd" }
        }
        """.utf8)
        XCTAssertThrowsError(try ComponentManifest.loadAndValidate(data: sideSock))

        let badBundle = Data("""
        {
          "schema_version": 2,
          "service_id": "macros",
          "version": "2.0.0",
          "launch": { "bundle_name": "../Bad.app" }
        }
        """.utf8)
        XCTAssertThrowsError(try ComponentManifest.loadAndValidate(data: badBundle))
    }

    // MARK: - Non-Blocking pollReadable & waitForNextFrame

    func testPollReadableNonBlockingTimeoutAndWaitForNextFrame() throws {
        let baseDir = "/tmp/owo-poll-\(UUID().uuidString.prefix(8))"
        let sockPath = "\(baseDir)/owod.sock"
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        let sendPing = DispatchSemaphore(value: 0)
        let serverDone = expectation(description: "server sent delayed ping after idle poll")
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
                _ = sendPing.wait(timeout: .now() + .seconds(3))
                try conn.writeAll(try WireCodec.encodeEnvelope(.ping(tsMs: 42)))
                // Keep socket open briefly while client reads the frame.
                Thread.sleep(forTimeInterval: 0.05)
            } catch {
                errBox.set(error)
            }
            serverDone.fulfill()
        }

        // Connect with full 2,000 ms SO_RCVTIMEO; waitForNextFrame(15) must return nil well below 500 ms.
        let client = try OwoCtlClient.connect(path: sockPath, timeoutMs: 2_000)
        defer { client.close() }

        XCTAssertFalse(client.hasBufferedIncoming)
        XCTAssertThrowsError(try client.waitForNextFrame(timeoutMs: -1)) { err in
            guard case OwoCtlError.invalidParams = err else {
                return XCTFail("Expected invalidParams for negative poll timeout, got \(err)")
            }
        }

        let start = Date()
        let idleFrame = try client.waitForNextFrame(timeoutMs: 15)
        let elapsedMs = Date().timeIntervalSince(start) * 1_000
        XCTAssertNil(idleFrame)
        XCTAssertLessThan(elapsedMs, 500, "waitForNextFrame(15) must not block on 2,000 ms SO_RCVTIMEO (took \(elapsedMs) ms)")

        sendPing.signal()
        let received = try client.waitForNextFrame(timeoutMs: 1_000)
        XCTAssertEqual(received, .control(.ping(tsMs: 42)))

        wait(for: [serverDone], timeout: 5.0)
        XCTAssertNil(errBox.get())

        // After close, waitForNextFrame fails closed with EBADF ioError.
        client.close()
        XCTAssertThrowsError(try client.waitForNextFrame(timeoutMs: 15)) { err in
            guard case OwoCtlError.ioError(_, let code, _) = err else {
                return XCTFail("Expected ioError on closed socket, got \(err)")
            }
            XCTAssertEqual(code, EBADF)
        }
    }

    // MARK: - service.discover DTOs & Client RPC

    func testServiceDiscoverEncodesRequestAndDecodesMacroLayersAndPid() throws {
        let helloResult = HelloResult(
            daemonVersion: "2.0.0",
            sessionId: "ses_1234567890abcdef",
            pingIntervalMs: 0,
            idleTimeoutMs: 45_000,
            clientId: "cli_discover_1",
            hubEpoch: 2
        )
        let helloResFrame = try WireCodec.encodeEnvelope(.resOk(id: 1, result: try encodeToJSONObject(helloResult)))

        let djLayer = MacroLayerSpec(
            layerId: "dj_deck",
            whenState: MacroLayerTrigger(serviceId: "dj", key: "dj.deck", summaryState: .working),
            ttlMs: 120_000,
            priority: 4
        )
        let discoverResult = ServiceDiscoverResult(products: [
            ProductAbilitiesRecord(
                serviceId: "dj",
                version: "1.2.3",
                online: true,
                pid: 4242,
                capabilities: ["commands", "state"],
                abilities: AbilityManifest(macroLayers: [djLayer])
            )
        ])
        let discoverResFrame = try WireCodec.encodeEnvelope(.resOk(id: 3, result: try encodeToJSONObject(discoverResult)))

        let token = try AuditToken(words: [0, 501, 20, 501, 20, 999, 0, 1])
        let peer = VerifiedPeer(euid: 501, egid: 20, pid: 999, pidversion: 1, auditToken: token)
        let transport = InMemoryTransport(incomingFrames: [helloResFrame, discoverResFrame])
        let client = OwoCtlClient(transport: transport, peer: peer)

        _ = try client.handshake(HelloParams(
            role: .product,
            client: ClientIdentity(serviceId: "macros", version: "2.0.0", pid: 100, instanceId: "macros-100")
        ))

        let res = try client.discoverServices(ServiceDiscoverParams(serviceId: "dj", includeOffline: true))
        XCTAssertEqual(res.products.count, 1)
        XCTAssertEqual(res.products[0].serviceId, "dj")
        XCTAssertEqual(res.products[0].pid, 4242)
        XCTAssertEqual(res.products[0].abilities.macroLayers, [djLayer])

        // Decode the second written frame from transport to verify exact wire method & params.
        let written = transport.writtenBytes
        let firstLen = Int(WireCodec.readBigEndianUInt32(written, offset: 0))
        let secondOffset = FRAME_HEADER_LEN + firstLen
        let secondLen = Int(WireCodec.readBigEndianUInt32(written, offset: secondOffset))
        let secondPayload = written.subdata(in: (secondOffset + FRAME_HEADER_LEN)..<(secondOffset + FRAME_HEADER_LEN + secondLen))
        let secondEnv = try WireCodec.decodePayload(secondPayload)
        guard case .req(3, "service.discover", let reqParams) = secondEnv else {
            return XCTFail("Expected req(3, service.discover), got \(secondEnv)")
        }
        XCTAssertEqual(reqParams["service_id"]?.stringValue, "dj")
        XCTAssertEqual(reqParams["include_offline"]?.boolValue, true)

        // Validation rejects invalid service_id and pid == 0.
        XCTAssertThrowsError(try ServiceDiscoverParams(serviceId: "Bad_Service").validate())
        XCTAssertThrowsError(try ProductAbilitiesRecord(
            serviceId: "dj",
            version: "1.0.0",
            online: true,
            pid: 0,
            abilities: AbilityManifest()
        ).validate())
    }

    // MARK: - Golden Peer Auth Vectors & Security.framework Team-ID Verification

    private struct PeerAuthFixtureDocument: Decodable {
        let auditTokenVectors: [AuditTokenVector]
        let launchdActivationVectors: [LaunchdActivationVector]
        let codeSigningVectors: [CodeSigningVector]

        private enum CodingKeys: String, CodingKey {
            case auditTokenVectors = "audit_token_vectors"
            case launchdActivationVectors = "launchd_activation_vectors"
            case codeSigningVectors = "code_signing_vectors"
        }
    }

    private struct AuditTokenVector: Decodable {
        let id: String
        let auditToken: [UInt32]
        let expectedEuid: UInt32
        let expectedEgid: UInt32?
        let expectedPid: Int32?
        let expectedOk: Bool
        let expectedError: String?

        private enum CodingKeys: String, CodingKey {
            case id
            case auditToken = "audit_token"
            case expectedEuid = "expected_euid"
            case expectedEgid = "expected_egid"
            case expectedPid = "expected_pid"
            case expectedOk = "expected_ok"
            case expectedError = "expected_error"
        }
    }

    private struct LaunchdActivationVector: Decodable {
        let id: String
        let peerUid: UInt32
        let peerGid: UInt32
        let peerPid: Int32
        let expectedUid: UInt32
        let auditToken: [UInt32]
        let allowLaunchdActivation: Bool
        let verifyCodeSigning: Bool
        let expectedOk: Bool
        let expectedOutcome: String?
        let expectedVerifyCodeSigning: Bool?
        let expectedError: String?

        private enum CodingKeys: String, CodingKey {
            case id
            case peerUid = "peer_uid"
            case peerGid = "peer_gid"
            case peerPid = "peer_pid"
            case expectedUid = "expected_uid"
            case auditToken = "audit_token"
            case allowLaunchdActivation = "allow_launchd_activation"
            case verifyCodeSigning = "verify_code_signing"
            case expectedOk = "expected_ok"
            case expectedOutcome = "expected_outcome"
            case expectedVerifyCodeSigning = "expected_verify_code_signing"
            case expectedError = "expected_error"
        }
    }

    private struct CodeSigningVector: Decodable {
        let id: String
        let selfIdentity: PeerCodeSigningIdentity
        let peerIdentity: PeerCodeSigningIdentity
        let requiredTeamId: String?
        let expectedOk: Bool
        let expectedError: String?

        private enum CodingKeys: String, CodingKey {
            case id
            case selfIdentity = "self_identity"
            case peerIdentity = "peer_identity"
            case requiredTeamId = "required_team_id"
            case expectedOk = "expected_ok"
            case expectedError = "expected_error"
        }
    }

    private func classifyPeerAuthError(_ error: Error) -> String {
        guard let ctlErr = error as? OwoCtlError else { return "other" }
        switch ctlErr {
        case .peerUidMismatch:
            return "peer_uid_mismatch"
        case .peerAuth:
            return "peer_auth"
        default:
            return "other"
        }
    }

    func testGoldenPeerAuthVectorsParity() throws {
        guard let fixtureURL = Bundle.module.url(
            forResource: "peer-auth-vectors",
            withExtension: "json",
            subdirectory: "Fixtures"
        ) else {
            return XCTFail("Missing Fixtures/peer-auth-vectors.json in OwoCtlSwiftTests bundle")
        }
        let data = try Data(contentsOf: fixtureURL)
        let doc = try JSONDecoder().decode(PeerAuthFixtureDocument.self, from: data)

        XCTAssertGreaterThanOrEqual(doc.auditTokenVectors.count, 10)
        XCTAssertGreaterThanOrEqual(doc.launchdActivationVectors.count, 10)
        XCTAssertGreaterThanOrEqual(doc.codeSigningVectors.count, 12)

        for vec in doc.auditTokenVectors {
            let token = try AuditToken(words: vec.auditToken)
            do {
                try validateAuditTokenFields(
                    token,
                    expectedEuid: vec.expectedEuid,
                    expectedEgid: vec.expectedEgid,
                    expectedPid: vec.expectedPid
                )
                XCTAssertTrue(vec.expectedOk, "audit_token vector '\(vec.id)' unexpectedly passed")
            } catch {
                XCTAssertFalse(vec.expectedOk, "audit_token vector '\(vec.id)' unexpectedly failed: \(error)")
                XCTAssertEqual(
                    classifyPeerAuthError(error),
                    vec.expectedError,
                    "audit_token vector '\(vec.id)' error mismatch: \(error)"
                )
            }
        }

        for vec in doc.launchdActivationVectors {
            let token = try AuditToken(words: vec.auditToken)
            do {
                let outcome = try validateLaunchdActivationPeer(
                    peerUid: vec.peerUid,
                    peerGid: vec.peerGid,
                    peerPid: vec.peerPid,
                    expectedUid: vec.expectedUid,
                    auditToken: token,
                    allowLaunchdActivation: vec.allowLaunchdActivation
                )
                XCTAssertTrue(vec.expectedOk, "launchd vector '\(vec.id)' unexpectedly passed: \(outcome)")
                let outcomeName: String
                let shouldVerifySigning: Bool
                switch outcome {
                case .directSameUid:
                    outcomeName = "direct_same_uid"
                    shouldVerifySigning = vec.verifyCodeSigning
                case .coldLaunchd:
                    outcomeName = "cold_launchd"
                    shouldVerifySigning = false
                case .warmHandoff:
                    outcomeName = "warm_handoff"
                    shouldVerifySigning = vec.verifyCodeSigning
                }
                XCTAssertEqual(outcomeName, vec.expectedOutcome, "launchd vector '\(vec.id)' outcome mismatch")
                XCTAssertEqual(
                    shouldVerifySigning,
                    vec.expectedVerifyCodeSigning,
                    "launchd vector '\(vec.id)' verify_code_signing mismatch"
                )
            } catch {
                XCTAssertFalse(vec.expectedOk, "launchd vector '\(vec.id)' unexpectedly failed: \(error)")
                XCTAssertEqual(
                    classifyPeerAuthError(error),
                    vec.expectedError,
                    "launchd vector '\(vec.id)' error mismatch: \(error)"
                )
            }
        }

        for vec in doc.codeSigningVectors {
            do {
                try validatePeerCodeSigning(
                    selfIdentity: vec.selfIdentity,
                    peerIdentity: vec.peerIdentity,
                    requiredTeamId: vec.requiredTeamId
                )
                XCTAssertTrue(vec.expectedOk, "code_signing vector '\(vec.id)' unexpectedly passed")
            } catch {
                XCTAssertFalse(vec.expectedOk, "code_signing vector '\(vec.id)' unexpectedly failed: \(error)")
                XCTAssertEqual(
                    classifyPeerAuthError(error),
                    vec.expectedError,
                    "code_signing vector '\(vec.id)' error mismatch: \(error)"
                )
            }
        }
    }

    func testLiveSecCodeCopySelfAndUnixSocketCodeSigningEnforcement() throws {
        let selfIdentity = try PeerAuthenticator.querySelfCodeSigning()
        XCTAssertTrue(selfIdentity.isValid, "Live test binary SecCodeCopySelf must be valid offline")
        XCTAssertFalse(
            (selfIdentity.signingIdentifier ?? "").isEmpty,
            "Live test binary must report non-empty kSecCodeInfoIdentifier"
        )

        let baseDir = "/tmp/owo-cs-\(UUID().uuidString.prefix(8))"
        let sockPath = "\(baseDir)/owod.sock"
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        let signedPolicy = PeerAuthPolicy(
            allowLaunchdActivation: true,
            verifyCodeSigning: true,
            requiredTeamId: nil
        )
        let serverDone = expectation(description: "server verified peer code signing")
        final class ServerPeerBox: @unchecked Sendable {
            private let lock = NSLock()
            var peer: VerifiedPeer?
            var err: Error?
            func set(_ peer: VerifiedPeer?, _ err: Error?) {
                lock.lock()
                self.peer = peer
                self.err = err
                lock.unlock()
            }
            func get() -> (VerifiedPeer?, Error?) {
                lock.lock()
                defer { lock.unlock() }
                return (peer, err)
            }
        }
        let box = ServerPeerBox()
        DispatchQueue.global(qos: .userInitiated).async {
            do {
                let conn = try listener.acceptVerified(timeoutMs: 3_000, policy: signedPolicy)
                box.set(conn.peer, nil)
                conn.close()
            } catch {
                box.set(nil, error)
            }
            serverDone.fulfill()
        }

        let stream = try UnixSocketStream.connect(path: sockPath, timeoutMs: 3_000, policy: signedPolicy)
        defer { stream.close() }
        XCTAssertEqual(stream.peer.codeSigning?.isValid, true)
        XCTAssertEqual(stream.peer.codeSigning?.signingIdentifier, selfIdentity.signingIdentifier)

        wait(for: [serverDone], timeout: 5.0)
        let (serverPeer, serverErr) = box.get()
        XCTAssertNil(serverErr)
        XCTAssertEqual(serverPeer?.codeSigning?.isValid, true)

        // Mismatched requiredTeamId MUST fail closed over real AF_UNIX socket.
        let wrongTeamPolicy = PeerAuthPolicy(
            allowLaunchdActivation: true,
            verifyCodeSigning: true,
            requiredTeamId: "WRONGTEAM0"
        )
        let rejectServerDone = expectation(description: "accept finishes for mismatch client")
        DispatchQueue.global(qos: .userInitiated).async {
            if let conn = try? listener.acceptVerified(timeoutMs: 2_000, policy: signedPolicy) {
                conn.close()
            }
            rejectServerDone.fulfill()
        }
        XCTAssertThrowsError(
            try UnixSocketStream.connect(path: sockPath, timeoutMs: 2_000, policy: wrongTeamPolicy)
        ) { err in
            guard case OwoCtlError.peerAuth = err else {
                return XCTFail("Expected OwoCtlError.peerAuth for wrong Team ID, got \(err)")
            }
        }
        wait(for: [rejectServerDone], timeout: 5.0)
    }

    func testColdLaunchdHandshakeEnforcesCodeSigningOnReverify() throws {
        let helloResult = HelloResult(
            daemonVersion: "2.0.0",
            sessionId: "ses_1122334455667788",
            maxFrameBytes: UInt32(MAX_FRAME_BYTES),
            pingIntervalMs: 0,
            idleTimeoutMs: 45_000,
            capabilities: ["registry"],
            snapshot: HelloSnapshot(themePreset: "owo_brass", configRev: 1),
            features: [],
            clientId: "cli_cs_test",
            hubEpoch: 4
        )
        let resFrame = try WireCodec.encodeEnvelope(.resOk(id: 1, result: try encodeToJSONObject(helloResult)))
        let helloParams = HelloParams(
            role: .product,
            client: ClientIdentity(serviceId: "macros", version: "2.0.0", pid: 999, instanceId: "inst-cs")
        )
        let launchdToken = try AuditToken(words: [0, 0, 0, 0, 0, 1, 0, 1])
        let launchdPeer = VerifiedPeer(euid: 0, egid: 0, pid: 1, pidversion: 1, auditToken: launchdToken)
        let daemonToken = try AuditToken(words: [0, 501, 20, 501, 20, 5150, 0, 12])

        let strictPolicy = PeerAuthPolicy(
            allowLaunchdActivation: true,
            verifyCodeSigning: true,
            requiredTeamId: "TEAM123456"
        )

        // 1. Fails closed if reverify returns peer without codeSigning identity.
        let unsignedDaemon = VerifiedPeer(euid: 501, egid: 20, pid: 5150, pidversion: 12, auditToken: daemonToken, codeSigning: nil)
        let noSigClient = OwoCtlClient(
            transport: InMemoryTransport(incomingFrames: [resFrame]),
            peer: launchdPeer,
            authPolicy: strictPolicy,
            reverifyPeer: { _, policy in
                XCTAssertEqual(policy, strictPolicy)
                return unsignedDaemon
            }
        )
        XCTAssertThrowsError(try noSigClient.handshake(helloParams)) { err in
            guard case OwoCtlError.peerAuth = err else {
                return XCTFail("Expected peerAuth when codeSigning missing, got \(err)")
            }
        }
        XCTAssertFalse(noSigClient.isHandshaken)

        // 2. Fails closed if reverify returns ad-hoc or wrong Team ID peer.
        let wrongTeamSig = PeerCodeSigningIdentity(
            signingIdentifier: "com.other.owod",
            teamIdentifier: "OTHER99999",
            isAdhoc: false,
            isValid: true
        )
        let wrongTeamDaemon = VerifiedPeer(
            euid: 501, egid: 20, pid: 5150, pidversion: 12, auditToken: daemonToken, codeSigning: wrongTeamSig
        )
        let wrongTeamClient = OwoCtlClient(
            transport: InMemoryTransport(incomingFrames: [resFrame]),
            peer: launchdPeer,
            authPolicy: strictPolicy,
            reverifyPeer: { _, _ in wrongTeamDaemon }
        )
        XCTAssertThrowsError(try wrongTeamClient.handshake(helloParams))

        // 3. Succeeds when reverify returns valid matching Developer ID Team-ID peer.
        let validTeamSig = PeerCodeSigningIdentity(
            signingIdentifier: "dev.owo.owod",
            teamIdentifier: "TEAM123456",
            isAdhoc: false,
            isValid: true
        )
        let validDaemon = VerifiedPeer(
            euid: 501, egid: 20, pid: 5150, pidversion: 12, auditToken: daemonToken, codeSigning: validTeamSig
        )
        let validClient = OwoCtlClient(
            transport: InMemoryTransport(incomingFrames: [resFrame]),
            peer: launchdPeer,
            authPolicy: strictPolicy,
            reverifyPeer: { _, policy in
                XCTAssertEqual(policy, strictPolicy)
                return validDaemon
            }
        )
        _ = try validClient.handshake(helloParams)
        XCTAssertTrue(validClient.isHandshaken)
        XCTAssertEqual(validClient.peer.codeSigning, validTeamSig)
    }

    func testConfigGetSetAndStatePublishHelpersRoundTripAndValidate() throws {
        // Validation boundaries
        XCTAssertThrowsError(try ConfigSetParams(entries: []).validate())
        XCTAssertThrowsError(try ConfigSetParams(entries: [
            ConfigSetEntry(key: "macros.chord_window_ms", value: .int(50)),
            ConfigSetEntry(key: "macros.chord_window_ms", value: .int(60)),
        ]).validate())
        XCTAssertThrowsError(try ConfigSetEntry(key: "INVALID_UPPER", value: .int(1)).validate())
        XCTAssertThrowsError(try StatePublishParams(
            serviceId: "macros",
            key: "macros.state",
            payload: ["blob": .string(String(repeating: "a", count: MAX_STATE_PAYLOAD_BYTES + 10))]
        ).validate())

        let helloResult = HelloResult(
            daemonVersion: "2.0.0",
            sessionId: "ses_1122334455667788",
            maxFrameBytes: UInt32(MAX_FRAME_BYTES),
            pingIntervalMs: 0,
            idleTimeoutMs: 45_000,
            capabilities: ["registry", "config.get", "config.set", "state.publish"],
            snapshot: HelloSnapshot(themePreset: "owo_brass", configRev: 2),
            features: [],
            clientId: "cli_cfg_test",
            hubEpoch: 1
        )
        let f1 = try WireCodec.encodeEnvelope(.resOk(id: 1, result: try encodeToJSONObject(helloResult)))
        let f2 = try WireCodec.encodeEnvelope(.resOk(id: 3, result: [
            "config_rev": .int(2),
            "config": .object(["macros.chord_window_ms": .int(55)]),
        ]))
        let f3 = try WireCodec.encodeEnvelope(.resOk(id: 5, result: [
            "config_rev": .int(3),
            "changed_keys": .array([.string("macros.seize_wooting_uwu")]),
        ]))
        let f4 = try WireCodec.encodeEnvelope(.resOk(id: 7, result: [
            "service_id": .string("macros"),
            "key": .string("macros.devices"),
            "removed": .bool(false),
        ]))

        let transport = InMemoryTransport(incomingFrames: [f1, f2, f3, f4])
        let token = try AuditToken(words: [0, 501, 20, 501, 20, 4242, 0, 1])
        let peer = VerifiedPeer(euid: 501, egid: 20, pid: 4242, pidversion: 1, auditToken: token)
        let client = OwoCtlClient(transport: transport, peer: peer)

        _ = try client.handshake(HelloParams(
            role: .product,
            client: ClientIdentity(serviceId: "macros", version: "2.0.0", pid: 4242, instanceId: "cfg-test")
        ))
        let cfg = try client.getConfig(ConfigGetParams())
        XCTAssertEqual(cfg["config_rev"]?.intValue, 2)
        XCTAssertEqual(cfg["config"]?.objectValue?["macros.chord_window_ms"]?.intValue, 55)

        let setRes = try client.setConfig(ConfigSetParams(
            entries: [ConfigSetEntry(key: "macros.seize_wooting_uwu", value: .bool(true))],
            clientId: "cli_cfg_test"
        ))
        XCTAssertEqual(setRes["config_rev"]?.intValue, 3)

        let pubRes = try client.publishState(StatePublishParams(
            serviceId: "macros",
            key: "macros.devices",
            summaryState: .idle,
            payload: ["count": .int(1)]
        ))
        XCTAssertEqual(pubRes["service_id"]?.stringValue, "macros")
    }

    func testCleanTimeoutLateResOkResErrAndDuplicateIdFailClosed() throws {
        let token = try AuditToken(words: [0, 501, 20, 501, 20, 4242, 0, 1])
        let peer = VerifiedPeer(euid: 501, egid: 20, pid: 4242, pidversion: 1, auditToken: token)

        let transport = ScriptedTransport(actions: [
            .frame(try Self.makeHelloOkFrame(id: 1)),
            // id=3 times out cleanly at frame boundary
            .headerTimeout,
            // id=5 receives late resOk(3) then resOk(5)
            .frame(try WireCodec.encodeEnvelope(.resOk(id: 3, result: ["stale": .bool(true)]))),
            .frame(try WireCodec.encodeEnvelope(.resOk(id: 5, result: ["seq": .int(5)]))),
            // id=7 times out cleanly at frame boundary
            .headerTimeout,
            // id=9 receives late resErr(7) then resOk(9)
            .frame(try WireCodec.encodeEnvelope(.resErr(
                id: 7,
                error: ErrorObject(code: .timeout, message: "late timeout", retryable: true)
            ))),
            .frame(try WireCodec.encodeEnvelope(.resOk(id: 9, result: ["seq": .int(9)]))),
            // id=11 receives duplicate resOk(3) after id=3 was already consumed -> MUST fail closed + close
            .frame(try WireCodec.encodeEnvelope(.resOk(id: 3, result: ["dup": .bool(true)]))),
        ])
        let client = OwoCtlClient(transport: transport, peer: peer)
        _ = try client.handshake(HelloParams(
            role: .client,
            client: ClientIdentity(serviceId: nil, version: "2.0.0", pid: 4242, instanceId: "timeout-test")
        ))

        XCTAssertThrowsError(try client.getConfig()) { err in
            guard case OwoCtlError.timeout = err else {
                return XCTFail("Expected OwoCtlError.timeout on id=3, got \(err)")
            }
        }
        XCTAssertFalse(client.isPoisoned)
        XCTAssertFalse(transport.isClosed)
        XCTAssertEqual(client.abandonedRequestCount, 1)

        let res5 = try client.getConfig()
        XCTAssertEqual(res5["seq"]?.intValue, 5)
        XCTAssertEqual(client.abandonedRequestCount, 0)
        XCTAssertFalse(client.isPoisoned)

        XCTAssertThrowsError(try client.sendRequest(method: "config.get", params: [:])) { err in
            guard case OwoCtlError.timeout = err else {
                return XCTFail("Expected OwoCtlError.timeout on id=7, got \(err)")
            }
        }
        XCTAssertEqual(client.abandonedRequestCount, 1)

        let res9 = try client.sendRequest(method: "config.get", params: [:])
        XCTAssertEqual(res9["seq"]?.intValue, 9)
        XCTAssertEqual(client.abandonedRequestCount, 0)

        // Duplicate late reply for already-drained id=3 must fail closed and close transport.
        XCTAssertThrowsError(try client.getConfig()) { err in
            guard case OwoCtlError.invalidFrame(let msg) = err else {
                return XCTFail("Expected OwoCtlError.invalidFrame on duplicate id=3, got \(err)")
            }
            XCTAssertTrue(msg.contains("mismatched response id 3"))
        }
        XCTAssertTrue(client.isPoisoned)
        XCTAssertTrue(transport.isClosed)
    }

    func testUnknownMismatchedIdAndAbandonedOverflowFailClosedAndClose() throws {
        let token = try AuditToken(words: [0, 501, 20, 501, 20, 4242, 0, 1])
        let peer = VerifiedPeer(euid: 501, egid: 20, pid: 4242, pidversion: 1, auditToken: token)

        // 1. Unknown mismatched resOk closes & poisons transport; subsequent call fails closed without writing.
        let t1 = ScriptedTransport(actions: [
            .frame(try Self.makeHelloOkFrame(id: 1)),
            .frame(try WireCodec.encodeEnvelope(.resOk(id: 999, result: [:]))),
        ])
        let c1 = OwoCtlClient(transport: t1, peer: peer)
        _ = try c1.handshake(HelloParams(role: .client, client: ClientIdentity(serviceId: nil, version: "2.0.0", pid: 4242, instanceId: "m1")))
        XCTAssertThrowsError(try c1.getConfig()) { err in
            guard case OwoCtlError.invalidFrame(let msg) = err else {
                return XCTFail("Expected invalidFrame, got \(err)")
            }
            XCTAssertTrue(msg.contains("999"))
        }
        XCTAssertTrue(c1.isPoisoned)
        XCTAssertTrue(t1.isClosed)
        let bytesAfterPoison = t1.writtenBytes.count
        XCTAssertThrowsError(try c1.getConfig()) { err in
            guard case OwoCtlError.ioError(_, let code, _) = err else {
                return XCTFail("Expected ioError(EBADF) on poisoned client, got \(err)")
            }
            XCTAssertEqual(code, EBADF)
        }
        XCTAssertEqual(t1.writtenBytes.count, bytesAfterPoison)

        // 2. Unknown mismatched resErr closes & poisons transport.
        let t2 = ScriptedTransport(actions: [
            .frame(try Self.makeHelloOkFrame(id: 1)),
            .frame(try WireCodec.encodeEnvelope(.resErr(id: 777, error: ErrorObject(code: .internalError, message: "boom")))),
        ])
        let c2 = OwoCtlClient(transport: t2, peer: peer)
        _ = try c2.handshake(HelloParams(role: .client, client: ClientIdentity(serviceId: nil, version: "2.0.0", pid: 4242, instanceId: "m2")))
        XCTAssertThrowsError(try c2.getConfig()) { err in
            guard case OwoCtlError.invalidFrame(let msg) = err else {
                return XCTFail("Expected invalidFrame, got \(err)")
            }
            XCTAssertTrue(msg.contains("777"))
        }
        XCTAssertTrue(c2.isPoisoned)
        XCTAssertTrue(t2.isClosed)

        // 3. >16 abandoned request IDs fail closed and close transport.
        var overflowActions: [ScriptedTransport.Action] = [.frame(try Self.makeHelloOkFrame(id: 1))]
        overflowActions.append(contentsOf: Array(repeating: .headerTimeout, count: OwoCtlClient<ScriptedTransport>.maxAbandonedRequestIds + 1))
        let t3 = ScriptedTransport(actions: overflowActions)
        let c3 = OwoCtlClient(transport: t3, peer: peer)
        _ = try c3.handshake(HelloParams(role: .client, client: ClientIdentity(serviceId: nil, version: "2.0.0", pid: 4242, instanceId: "m3")))
        for idx in 1...OwoCtlClient<ScriptedTransport>.maxAbandonedRequestIds {
            XCTAssertThrowsError(try c3.getConfig()) { err in
                guard case OwoCtlError.timeout = err else {
                    return XCTFail("Expected timeout on attempt \(idx), got \(err)")
                }
            }
            XCTAssertFalse(c3.isPoisoned)
            XCTAssertFalse(t3.isClosed)
            XCTAssertEqual(c3.abandonedRequestCount, idx)
        }
        XCTAssertThrowsError(try c3.getConfig()) { err in
            guard case OwoCtlError.invalidFrame(let msg) = err else {
                return XCTFail("Expected invalidFrame on 17th abandoned request, got \(err)")
            }
            XCTAssertTrue(msg.contains("abandoned request limit"))
        }
        XCTAssertTrue(c3.isPoisoned)
        XCTAssertTrue(t3.isClosed)
    }

    func testMidFramePartialReadTimeoutAndRealUnixSocketCleanVsPartialTimeout() throws {
        let token = try AuditToken(words: [0, 501, 20, 501, 20, 4242, 0, 1])
        let peer = VerifiedPeer(euid: 501, egid: 20, pid: 4242, pidversion: 1, auditToken: token)

        // 1. Mock payload timeout after 4-byte header consumed -> must poison + close fail-closed.
        let validFrame = try WireCodec.encodeEnvelope(.resOk(id: 3, result: ["ok": .bool(true)]))
        let headerOnly = Data(validFrame.prefix(FRAME_HEADER_LEN))
        let mockTransport = ScriptedTransport(actions: [
            .frame(try Self.makeHelloOkFrame(id: 1)),
            .payloadTimeout(header: headerOnly),
        ])
        let mockClient = OwoCtlClient(transport: mockTransport, peer: peer)
        _ = try mockClient.handshake(HelloParams(role: .client, client: ClientIdentity(serviceId: nil, version: "2.0.0", pid: 4242, instanceId: "mid1")))
        XCTAssertThrowsError(try mockClient.getConfig()) { err in
            guard case OwoCtlError.invalidFrame(let msg) = err else {
                return XCTFail("Expected invalidFrame on mid-frame payload timeout, got \(err)")
            }
            XCTAssertTrue(msg.contains("mid-frame timeout"))
        }
        XCTAssertTrue(mockClient.isPoisoned)
        XCTAssertTrue(mockTransport.isClosed)

        // 2. Real AF_UNIX socket: partial 2-byte header timeout closes socket & poisons client fail-closed.
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-mid-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let sockPath = tmpDir.appendingPathComponent("owod.sock").path
        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        let partialDone = expectation(description: "server sent partial header then waited")
        DispatchQueue.global().async {
            if let conn = try? listener.acceptVerified(timeoutMs: 3_000) {
                defer { conn.close() }
                if let hdr = try? conn.readExact(count: FRAME_HEADER_LEN),
                   let word = try? WireCodec.readHeaderWord(hdr),
                   case .json(let len) = try? WireCodec.parseWireHeader(word),
                   (try? conn.readExact(count: len)) != nil
                {
                    if let helloReply = try? Self.makeHelloOkFrame(id: 1) {
                        try? conn.writeAll(helloReply)
                    }
                    // Read request id=3, then write ONLY 2 bytes of the 4-byte header and stall past 150ms.
                    if let hdr2 = try? conn.readExact(count: FRAME_HEADER_LEN),
                       let word2 = try? WireCodec.readHeaderWord(hdr2),
                       case .json(let len2) = try? WireCodec.parseWireHeader(word2),
                       (try? conn.readExact(count: len2)) != nil
                    {
                        try? conn.writeAll(Data([0x00, 0x00]))
                        Thread.sleep(forTimeInterval: 0.30)
                    }
                }
            }
            partialDone.fulfill()
        }

        let partialClient = try OwoCtlClient.connect(path: sockPath, timeoutMs: 150)
        defer { partialClient.close() }
        _ = try partialClient.handshake(HelloParams(
            role: .client,
            client: ClientIdentity(serviceId: nil, version: "2.0.0", pid: UInt32(getpid()), instanceId: "partial-unix")
        ))
        XCTAssertThrowsError(try partialClient.getConfig()) { err in
            guard case OwoCtlError.invalidFrame(let msg) = err else {
                return XCTFail("Expected invalidFrame on partial 2/4 header timeout, got \(err)")
            }
            XCTAssertTrue(msg.contains("mid-frame timeout"))
        }
        XCTAssertTrue(partialClient.isPoisoned)
        XCTAssertEqual(partialClient.socketFileDescriptor, -1)
        wait(for: [partialDone], timeout: 5.0)

        // 3. Real AF_UNIX socket: clean 0-byte timeout stays open and discards late resOk(3) on id=5.
        let cleanDone = expectation(description: "server sent late reply after clean 0-byte timeout")
        DispatchQueue.global().async {
            if let conn = try? listener.acceptVerified(timeoutMs: 3_000) {
                defer { conn.close() }
                func readOne() -> WireEnvelope? {
                    guard let hdr = try? conn.readExact(count: FRAME_HEADER_LEN),
                          let word = try? WireCodec.readHeaderWord(hdr),
                          case .json(let len) = try? WireCodec.parseWireHeader(word),
                          let body = try? conn.readExact(count: len)
                    else { return nil }
                    return try? WireCodec.decodePayload(body)
                }
                if case .req(let id1, "hello", _) = readOne(), let helloReply = try? Self.makeHelloOkFrame(id: id1) {
                    try? conn.writeAll(helloReply)
                }
                if case .req(let id3, _, _) = readOne() {
                    // Delay past client's 150ms SO_RCVTIMEO, then send late resOk(id3).
                    Thread.sleep(forTimeInterval: 0.25)
                    if let late = try? WireCodec.encodeEnvelope(.resOk(id: id3, result: ["late": .bool(true)])) {
                        try? conn.writeAll(late)
                    }
                }
                if case .req(let id5, _, _) = readOne(),
                   let ok5 = try? WireCodec.encodeEnvelope(.resOk(id: id5, result: ["fresh": .bool(true)]))
                {
                    try? conn.writeAll(ok5)
                }
            }
            cleanDone.fulfill()
        }

        let cleanClient = try OwoCtlClient.connect(path: sockPath, timeoutMs: 150)
        defer { cleanClient.close() }
        _ = try cleanClient.handshake(HelloParams(
            role: .client,
            client: ClientIdentity(serviceId: nil, version: "2.0.0", pid: UInt32(getpid()), instanceId: "clean-unix")
        ))
        XCTAssertThrowsError(try cleanClient.getConfig()) { err in
            guard case OwoCtlError.timeout = err else {
                return XCTFail("Expected clean OwoCtlError.timeout, got \(err)")
            }
        }
        XCTAssertFalse(cleanClient.isPoisoned)
        XCTAssertGreaterThanOrEqual(cleanClient.socketFileDescriptor, 0)
        XCTAssertEqual(cleanClient.abandonedRequestCount, 1)

        // Wait briefly for server's late reply to land, then issue id=5 and verify seamless recovery.
        Thread.sleep(forTimeInterval: 0.15)
        let fresh = try cleanClient.getConfig()
        XCTAssertEqual(fresh["fresh"]?.boolValue, true)
        XCTAssertEqual(cleanClient.abandonedRequestCount, 0)
        XCTAssertFalse(cleanClient.isPoisoned)
        wait(for: [cleanDone], timeout: 5.0)
    }

    func testInterleavedFrameCap1024Recovery() throws {
        let token = try AuditToken(words: [0, 501, 20, 501, 20, 4242, 0, 1])
        let peer = VerifiedPeer(euid: 501, egid: 20, pid: 4242, pidversion: 1, auditToken: token)

        // 1. 100 interleaved notifications (> old 64 cap) succeed directly.
        var frames100: [ScriptedTransport.Action] = [.frame(try Self.makeHelloOkFrame(id: 1))]
        for i in 0..<100 {
            frames100.append(.frame(try WireCodec.encodeEnvelope(.notify(
                method: "events.event",
                seq: UInt64(i + 1),
                tsMs: 1_000,
                params: ["idx": .int(Int64(i))]
            ))))
        }
        frames100.append(.frame(try WireCodec.encodeEnvelope(.resOk(id: 3, result: ["ok": .bool(true)]))))
        let t100 = ScriptedTransport(actions: frames100)
        let c100 = OwoCtlClient(transport: t100, peer: peer)
        _ = try c100.handshake(HelloParams(role: .client, client: ClientIdentity(serviceId: nil, version: "2.0.0", pid: 4242, instanceId: "i100")))
        let res100 = try c100.getConfig()
        XCTAssertEqual(res100["ok"]?.boolValue, true)
        XCTAssertEqual(c100.drainPendingIncoming().count, 100)

        // 2. 1024 interleaved notifications hit cap -> records id=3 abandoned (stays open),
        // then id=5 discards late resOk(3) and returns resOk(5) cleanly.
        let cap = OwoCtlClient<ScriptedTransport>.maxInterleavedFramesPerRequest
        XCTAssertEqual(cap, 1_024)
        var framesCap: [ScriptedTransport.Action] = [.frame(try Self.makeHelloOkFrame(id: 1))]
        for i in 0..<cap {
            framesCap.append(.frame(try WireCodec.encodeEnvelope(.notify(
                method: "events.event",
                seq: UInt64(i + 1),
                tsMs: 2_000,
                params: ["idx": .int(Int64(i))]
            ))))
        }
        framesCap.append(.frame(try WireCodec.encodeEnvelope(.resOk(id: 3, result: ["late": .bool(true)]))))
        framesCap.append(.frame(try WireCodec.encodeEnvelope(.resOk(id: 5, result: ["recovered": .bool(true)]))))

        let tCap = ScriptedTransport(actions: framesCap)
        let cCap = OwoCtlClient(transport: tCap, peer: peer)
        _ = try cCap.handshake(HelloParams(role: .client, client: ClientIdentity(serviceId: nil, version: "2.0.0", pid: 4242, instanceId: "icap")))
        XCTAssertThrowsError(try cCap.getConfig()) { err in
            guard case OwoCtlError.invalidFrame(let msg) = err else {
                return XCTFail("Expected invalidFrame on interleaved cap, got \(err)")
            }
            XCTAssertTrue(msg.contains("interleaved frame limit"))
        }
        XCTAssertFalse(cCap.isPoisoned)
        XCTAssertFalse(tCap.isClosed)
        XCTAssertEqual(cCap.abandonedRequestCount, 1)
        XCTAssertEqual(cCap.drainPendingIncoming().count, cap)

        let resCap = try cCap.getConfig()
        XCTAssertEqual(resCap["recovered"]?.boolValue, true)
        XCTAssertEqual(cCap.abandonedRequestCount, 0)
    }

    func testFull15VariantInjectEventRoundTripAndFailClosedValidation() throws {
        let events: [InjectEvent] = [
            .keyDown(key: "fn", modifiers: ["cmd"]),
            .keyUp(key: "fn", modifiers: []),
            .keyTap(key: "o", modifiers: ["cmd"], count: 2),
            .keyHold(key: "fn", modifiers: [], durationMs: 500),
            .text("hello"),
            .pointerClick(x: -120, y: 20, button: "left", count: 1, targetId: "cancel_button", meta: true),
            .pointerDown(x: 10, y: 20, button: "left", targetId: nil),
            .pointerMove(x: 12, y: 22),
            .pointerUp(x: 12, y: 22, button: "left"),
            .pointerHold(x: 10, y: 20, durationMs: 600, button: "left", targetId: "cancel_button"),
            .scroll(x: 10, y: 20, dx: 0, dy: -5),
            .dropFiles(x: 10, y: 20, paths: ["/tmp/sample.wav"], targetId: nil),
            .audioFixture(path: "/tmp/sample.wav"),
            .hardwareKey(keyId: "k1", pressed: true),
            .advanceMs(ms: 250),
        ]
        let batch = InjectBatchParams(surface: "speak", events: events)
        try batch.validate(expectedSurface: "speak")
        let encoded = try JSONEncoder().encode(batch)
        let decoded = try JSONDecoder().decode(InjectBatchParams.self, from: encoded)
        XCTAssertEqual(decoded, batch)

        // Verify meta omits when false and emits when true (matching Rust skip_serializing_if = Not::not).
        let clickFalse = try JSONEncoder().encode(InjectEvent.pointerClick(x: 1, y: 2, button: "left", count: 1, targetId: nil, meta: false))
        XCTAssertFalse(String(decoding: clickFalse, as: UTF8.self).contains("\"meta\""))
        let clickTrue = try JSONEncoder().encode(InjectEvent.pointerClick(x: 1, y: 2, button: "left", count: 1, targetId: nil, meta: true))
        XCTAssertTrue(String(decoding: clickTrue, as: UTF8.self).contains("\"meta\":true"))

        // Missing required numeric coordinates/deltas fail decode (no silent 0.0 default).
        XCTAssertThrowsError(try JSONDecoder().decode(InjectEvent.self, from: Data(#"{"kind":"pointer_click","target_id":"btn"}"#.utf8)))
        XCTAssertThrowsError(try JSONDecoder().decode(InjectEvent.self, from: Data(#"{"kind":"scroll","x":1,"y":2}"#.utf8)))

        // Negative validation counterexamples fail closed.
        XCTAssertThrowsError(try batch.validate(expectedSurface: "macros"))
        XCTAssertThrowsError(try InjectBatchParams(surface: "BAD SURFACE!", events: [.advanceMs(ms: 1)]).validate())
        XCTAssertThrowsError(try InjectEvent.text("a\0b").validate())
        XCTAssertThrowsError(try InjectEvent.pointerClick(x: .infinity, y: 0, button: "left", count: 1, targetId: nil).validate())
        XCTAssertThrowsError(try InjectEvent.pointerClick(x: 0, y: 0, button: "extra", count: 1, targetId: nil).validate())
        XCTAssertThrowsError(try InjectEvent.pointerClick(x: 0, y: 0, button: "left", count: 0, targetId: nil).validate())
        XCTAssertThrowsError(try InjectEvent.audioFixture(path: "https://evil.example/a.wav").validate())
        XCTAssertThrowsError(try InjectEvent.audioFixture(path: "relative.wav").validate())
        XCTAssertThrowsError(try InjectEvent.audioFixture(path: "/").validate())
        XCTAssertThrowsError(try InjectEvent.dropFiles(x: 0, y: 0, paths: ["/tmp/../etc/passwd"], targetId: nil).validate())
        XCTAssertThrowsError(try InjectEvent.dropFiles(x: 0, y: 0, paths: ["/tmp/dir/"], targetId: nil).validate())
        XCTAssertThrowsError(try InjectEvent.scroll(x: 0, y: 0, dx: .nan, dy: 0).validate())

        // Config key & ConfigSetParams parity with crates/owo-ctl/src/model.rs.
        XCTAssertTrue(isValidConfigKey("display.biome"))
        XCTAssertFalse(isValidConfigKey("display..biome"))
        XCTAssertFalse(isValidConfigKey("display.biome."))
        XCTAssertFalse(isValidConfigKey("speak."))
        try ConfigSetParams(
            entries: [ConfigSetEntry(key: "speak.language", value: .string("en-US"))],
            clientId: "cli_valid",
            batchId: "batch-01_ok"
        ).validate()
        XCTAssertThrowsError(try ConfigSetParams(
            entries: [ConfigSetEntry(key: "speak.language", value: .string("en-US"))],
            clientId: "bad\nclient"
        ).validate())
        XCTAssertThrowsError(try ConfigSetParams(
            entries: [ConfigSetEntry(key: "speak.language", value: .string("en-US"))],
            batchId: "BAD.BATCH"
        ).validate())

        // Promoted shared validators + constants paired positive & negative checks.
        XCTAssertEqual(FEATURE_SCM_RIGHTS, "scm_rights")
        XCTAssertTrue(isValidSHA256Hex(String(repeating: "a", count: 64)))
        XCTAssertFalse(isValidSHA256Hex(String(repeating: "A", count: 64)))
        XCTAssertFalse(isValidSHA256Hex("abcd"))
        try validatePrintableField("speak-ok", field: "f", maxLen: 16)
        XCTAssertThrowsError(try validatePrintableField("", field: "f", maxLen: 16))
        XCTAssertThrowsError(try validatePrintableField("bad\u{0007}", field: "f", maxLen: 16))
        try validateOptionalConcreteHostId(nil)
        try validateOptionalConcreteHostId("local")
        XCTAssertThrowsError(try validateOptionalConcreteHostId("all"))
        XCTAssertThrowsError(try validateOptionalConcreteHostId("BAD HOST"))
        try validateSafeFilePath("capture.png")
        XCTAssertThrowsError(try validateSafeFilePath("/"))
        XCTAssertThrowsError(try validateSafeFilePath("capture.png", requireAbsolute: true))
    }

    private static func makeHelloOkFrame(id: UInt64) throws -> Data {
        let helloResult = HelloResult(
            daemonVersion: "2.0.0",
            sessionId: "ses_1122334455667788",
            maxFrameBytes: UInt32(MAX_FRAME_BYTES),
            pingIntervalMs: 0,
            idleTimeoutMs: 45_000,
            capabilities: ["registry", "config.get", "config.set", "state.publish"],
            snapshot: HelloSnapshot(themePreset: "owo_brass", configRev: 1),
            features: [],
            clientId: "cli_test",
            hubEpoch: 1
        )
        return try WireCodec.encodeEnvelope(.resOk(id: id, result: try encodeToJSONObject(helloResult)))
    }
}

private final class ScriptedTransport: OwoCtlTransport {
    enum Action {
        case frame(Data)
        case headerTimeout
        case payloadTimeout(header: Data)
    }

    private var actions: [Action]
    private var pendingPayload: Data?
    private var failNextReadWithTimeout = false
    private(set) var writtenBytes = Data()
    private(set) var isClosed = false

    init(actions: [Action]) {
        self.actions = actions
    }

    func readExact(count: Int) throws -> Data {
        guard !isClosed else {
            throw OwoCtlError.ioError(context: "readExact", code: EBADF, message: "closed")
        }
        if failNextReadWithTimeout {
            failNextReadWithTimeout = false
            throw OwoCtlError.timeout("simulated payload timeout")
        }
        if let payload = pendingPayload {
            guard payload.count >= count else {
                throw OwoCtlError.invalidFrame("short payload")
            }
            let chunk = Data(payload.prefix(count))
            let rem = Data(payload.dropFirst(count))
            pendingPayload = rem.isEmpty ? nil : rem
            return chunk
        }
        guard !actions.isEmpty else {
            throw OwoCtlError.invalidFrame("unexpected EOF")
        }
        switch actions.removeFirst() {
        case .headerTimeout:
            throw OwoCtlError.timeout("simulated clean header timeout")
        case .payloadTimeout(let header):
            precondition(header.count == count)
            failNextReadWithTimeout = true
            return header
        case .frame(let data):
            guard data.count >= count else {
                throw OwoCtlError.invalidFrame("short frame")
            }
            let chunk = Data(data.prefix(count))
            let rem = Data(data.dropFirst(count))
            pendingPayload = rem.isEmpty ? nil : rem
            return chunk
        }
    }

    func writeAll(_ data: Data) throws {
        guard !isClosed else {
            throw OwoCtlError.ioError(context: "writeAll", code: EBADF, message: "closed")
        }
        writtenBytes.append(data)
    }

    func pollReadable(timeoutMs: Int32) throws -> Bool {
        !isClosed && (pendingPayload != nil || !actions.isEmpty)
    }

    func close() {
        isClosed = true
        actions.removeAll()
        pendingPayload = nil
        failNextReadWithTimeout = false
    }
}
