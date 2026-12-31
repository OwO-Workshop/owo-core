import Darwin
import Foundation

/// Bidirectional `owo-ctl` v2 Swift client using odd request IDs (`1, 3, 5, ...`),
/// mandatory frame #1 `hello` handshake, cold `launchd` post-handshake `LOCAL_PEERTOKEN`
/// re-verification, multiplexed frame buffering (handles interleaved `notify`/`ping`/`req`/`inband`),
/// and fail-closed `u32 BE` JSON framing.
public final class OwoCtlClient<Transport: OwoCtlTransport> {
    public typealias PeerReverifyHandler = (Transport, PeerAuthPolicy) throws -> VerifiedPeer

    /// Maximum timed-out or interleaved-capped request IDs tracked for one-shot late-reply draining
    /// before poisoning and closing the transport fail-closed.
    public static var maxAbandonedRequestIds: Int { 16 }

    /// Maximum non-matching interleaved frames tolerated while awaiting one RPC response.
    public static var maxInterleavedFramesPerRequest: Int { 1_024 }

    private let transport: Transport
    internal var rawTransport: Transport { transport }
    public private(set) var peer: VerifiedPeer
    private let authPolicy: PeerAuthPolicy
    private let reverifyPeer: PeerReverifyHandler?
    private var nextRequestId: UInt64 = 1
    public private(set) var maxFrameBytes: Int = MAX_FRAME_BYTES
    public private(set) var isHandshaken: Bool = false
    public private(set) var negotiatedFeatures: [String] = []
    public private(set) var hubEpoch: UInt64?
    public private(set) var clientId: String?

    /// Set `true` when framing or response-ID correlation fails closed and the transport is closed.
    public private(set) var isPoisoned: Bool = false

    /// Interleaved server pushes received while waiting for a correlated `res` frame.
    private var pendingIncoming: [WireFrame] = []

    /// When `true`, a `stream.open` notify validates params and consumes the trailing `SCM_RIGHTS`
    /// FD inline inside `readWireFrameFromTransport()` so subsequent `u32 BE` JSON framing stays
    /// aligned even when interleaved with outbound RPCs.
    public var autoConsumeStreamFDs: Bool = false

    /// Optional callback invoked synchronously inside `readWireFrameFromTransport()` after
    /// `stream.open` params and the trailing `SCM_RIGHTS` FD pass fail-closed validation.
    /// `OwoCtlClient` closes `fd` via `defer` as soon as the callback returns or throws.
    public var onStreamOpenFD: ((
        _ params: [String: JSONValue],
        _ streamID: UInt32,
        _ kind: StreamFdKind,
        _ fd: OwnedFileDescriptor
    ) throws -> Void)?

    /// Request IDs whose awaits stopped cleanly at a frame boundary (0-byte header timeout or interleaved cap).
    private var abandonedRequestIds: Set<UInt64> = []

    /// Count of abandoned request IDs currently tracked for late-reply draining.
    public var abandonedRequestCount: Int {
        abandonedRequestIds.count
    }

    public init(
        transport: Transport,
        peer: VerifiedPeer,
        authPolicy: PeerAuthPolicy = .clientDefault,
        reverifyPeer: PeerReverifyHandler? = nil
    ) {
        self.transport = transport
        self.peer = peer
        self.authPolicy = authPolicy
        self.reverifyPeer = reverifyPeer
    }

    /// Allocates the next odd client request ID (`1, 3, 5, ...`).
    public func allocateRequestId() -> UInt64 {
        let id = nextRequestId
        nextRequestId = nextRequestId &+ 2
        return id
    }

    /// Executes the mandatory frame #1 `hello` handshake and enforces cold `launchd`
    /// (`euid == 0 && pid == 1`) post-handshake `LOCAL_PEERTOKEN` re-verification.
    public func handshake(_ hello: HelloParams) throws -> HelloResult {
        try hello.validate()
        let resultObj = try callTypedUnchecked(method: "hello", params: hello)
        let res = try decodeFromJSONObject(HelloResult.self, from: resultObj)
        try res.validate()

        if res.negotiatedProtocolVersion.major != hello.protocolVersion.major
            || res.negotiatedProtocolVersion < hello.minProtocolVersion
            || res.negotiatedProtocolVersion > hello.protocolVersion
        {
            throw OwoCtlError.unsupportedVersion(
                "negotiated version \(res.negotiatedProtocolVersion) incompatible with client"
            )
        }
        if res.maxFrameBytes > hello.maxFrameBytes {
            throw OwoCtlError.invalidFrame(
                "server raised max_frame_bytes (\(res.maxFrameBytes)) above client cap (\(hello.maxFrameBytes))"
            )
        }

        let requested = Set(hello.features).union(hello.requiredFeatures)
        for feat in res.features where !requested.contains(feat) {
            throw OwoCtlError.invalidFrame("server negotiated unrequested feature '\(feat)'")
        }
        let negotiatedSet = Set(res.features)
        for req in hello.requiredFeatures where !negotiatedSet.contains(req) {
            throw OwoCtlError.invalidParams("server omitted required feature '\(req)'")
        }

        if isLaunchdSocketActivationPeer(peerUid: peer.euid, peerPid: peer.pid) {
            guard let reverifyPeer else {
                throw OwoCtlError.peerAuth(
                    "cold launchd peer requires post-handshake LOCAL_PEERTOKEN re-verification"
                )
            }
            let refreshed = try reverifyPeer(transport, authPolicy)
            if isLaunchdSocketActivationPeer(peerUid: refreshed.euid, peerPid: refreshed.pid) {
                throw OwoCtlError.peerAuth(
                    "cold launchd peer did not transition to user-UID daemon after hello handshake"
                )
            }
            if authPolicy.verifyCodeSigning {
                guard let peerSig = refreshed.codeSigning else {
                    throw OwoCtlError.peerAuth(
                        "cold launchd post-handshake re-verification did not verify peer code signing"
                    )
                }
                guard peerSig.isValid else {
                    throw OwoCtlError.peerAuth(
                        "cold launchd post-handshake peer has invalid code signature"
                    )
                }
                guard let signingId = peerSig.signingIdentifier, !signingId.isEmpty else {
                    throw OwoCtlError.peerAuth(
                        "cold launchd post-handshake peer lacks kSecCodeInfoIdentifier"
                    )
                }
                if let requiredTeam = authPolicy.requiredTeamId, !requiredTeam.isEmpty {
                    if peerSig.isAdhoc || peerSig.teamIdentifier != requiredTeam {
                        throw OwoCtlError.peerAuth(
                            "cold launchd post-handshake peer failed Team-ID check (expected \(requiredTeam))"
                        )
                    }
                }
            }
            self.peer = refreshed
        }

        self.maxFrameBytes = min(Int(res.maxFrameBytes), MAX_FRAME_BYTES)
        self.negotiatedFeatures = res.features
        self.hubEpoch = res.hubEpoch
        self.clientId = res.clientId
        self.isHandshaken = true
        return res
    }

    /// Registers a product daemon's `AbilityManifest` with `owod` via `service.register`.
    public func register(_ params: RegisterParams) throws -> RegisterResult {
        try requireHandshaken()
        try params.validate()
        let resultObj = try callTypedUnchecked(method: "service.register", params: params)
        return try decodeFromJSONObject(RegisterResult.self, from: resultObj)
    }

    /// Discovers registered products and their `AbilityManifest`s (including `macro_layers[]`) via `service.discover`.
    public func discoverServices(
        _ params: ServiceDiscoverParams = ServiceDiscoverParams()
    ) throws -> ServiceDiscoverResult {
        try requireHandshaken()
        try params.validate()
        let resultObj = try callTypedUnchecked(method: "service.discover", params: params)
        let res = try decodeFromJSONObject(ServiceDiscoverResult.self, from: resultObj)
        try res.validate()
        return res
    }

    /// Invokes a target service action via `service.call` (zero-reflection JSON encode + `call_stack` guard).
    public func callService(_ params: ServiceCallParams) throws -> [String: JSONValue] {
        try requireHandshaken()
        try requireNotPoisoned()
        try params.validate()
        let reqId = allocateRequestId()
        let frame = try WireCodec.encodeServiceCallRequest(
            id: reqId,
            params: params,
            maxFrameBytes: maxFrameBytes
        )
        return try sendAndAwaitResponse(
            reqId: reqId,
            frame: frame,
            methodLabel: "service.call(\(params.serviceId).\(params.action))"
        )
    }

    /// Sends one raw JSON-object `req` and reads until its correlated `res(id:)` arrives.
    /// Shares bounded `abandonedRequestIds`, interleaved buffering, and fail-closed poison handling
    /// with `callService` and all other typed RPCs on this client.
    public func sendRequest(method: String, params: [String: JSONValue]) throws -> [String: JSONValue] {
        try requireNotPoisoned()
        let reqId = allocateRequestId()
        let frame = try WireCodec.encodeEnvelope(
            .req(id: reqId, method: method, params: params),
            maxFrameBytes: maxFrameBytes
        )
        return try sendAndAwaitResponse(reqId: reqId, frame: frame, methodLabel: method)
    }

    /// Emits a non-blocking observation log frame via `notify` `"log.emit"` (zero-reflection JSON encode).
    public func emitLog(_ params: LogEmitParams) throws {
        try requireHandshaken()
        try requireNotPoisoned()
        try params.validate()
        let frame = try WireCodec.encodeLogEmitNotify(
            params: params,
            maxFrameBytes: maxFrameBytes
        )
        try writeFrameFailClosed(frame)
    }

    /// Watches retained `StateTable` entries via `state.watch`.
    public func watchState(_ params: StateWatchParams) throws -> StateWatchResult {
        try requireHandshaken()
        let resultObj = try callTypedUnchecked(method: "state.watch", params: params)
        return try decodeFromJSONObject(StateWatchResult.self, from: resultObj)
    }

    /// Subscribes to `EventBus` topics (e.g. `["hw.input.key"]`) via `events.subscribe`.
    public func subscribeEvents(_ params: EventSubscribeParams) throws -> EventSubscribeResult {
        try requireHandshaken()
        try params.validate()
        let resultObj = try callTypedUnchecked(method: "events.subscribe", params: params)
        return try decodeFromJSONObject(EventSubscribeResult.self, from: resultObj)
    }

    /// Reads configuration entries from `owod` via `config.get`.
    public func getConfig(_ params: ConfigGetParams = ConfigGetParams()) throws -> [String: JSONValue] {
        try requireHandshaken()
        try params.validate()
        return try callTypedUnchecked(method: "config.get", params: params)
    }

    /// Atomically updates configuration entries on `owod` via `config.set`.
    public func setConfig(_ params: ConfigSetParams) throws -> [String: JSONValue] {
        try requireHandshaken()
        try params.validate()
        return try callTypedUnchecked(method: "config.set", params: params)
    }

    /// Publishes retained product state to `owod` via `state.publish`.
    @discardableResult
    public func publishState(_ params: StatePublishParams) throws -> [String: JSONValue] {
        try requireHandshaken()
        try params.validate()
        return try callTypedUnchecked(method: "state.publish", params: params)
    }

    /// Sends a response envelope back to `owod` (e.g. replying to an incoming `service.call`).
    public func sendEnvelope(_ envelope: WireEnvelope) throws {
        try requireNotPoisoned()
        let bytes = try WireCodec.encodeEnvelope(envelope, maxFrameBytes: maxFrameBytes)
        try writeFrameFailClosed(bytes)
    }

    /// Drains any interleaved server push frames (`notify`, server `req`, `inband`) buffered during RPCs.
    public func drainPendingIncoming() -> [WireFrame] {
        let drained = pendingIncoming
        pendingIncoming.removeAll(keepingCapacity: true)
        return drained
    }

    /// Returns `true` when at least one interleaved push frame is already buffered in memory.
    public var hasBufferedIncoming: Bool {
        !pendingIncoming.isEmpty
    }

    /// Reads the next incoming `WireFrame` (returning any buffered push frame first).
    public func nextWireFrame() throws -> WireFrame {
        try requireNotPoisoned()
        if !pendingIncoming.isEmpty {
            return pendingIncoming.removeFirst()
        }
        let frame = try readWireFrameFromTransport()
        consumeAbandonedReplyIfPresent(frame)
        return frame
    }

    /// Polls up to `timeoutMs` ms for the next incoming `WireFrame` without blocking on `SO_RCVTIMEO`.
    /// Returns `nil` when no buffered or readable frame arrives before `timeoutMs` elapses.
    public func waitForNextFrame(timeoutMs: Int32) throws -> WireFrame? {
        guard timeoutMs >= 0 else {
            throw OwoCtlError.invalidParams("waitForNextFrame timeoutMs must be >= 0, got \(timeoutMs)")
        }
        try requireNotPoisoned()
        if !pendingIncoming.isEmpty {
            return pendingIncoming.removeFirst()
        }
        let readable: Bool
        do {
            readable = try transport.pollReadable(timeoutMs: timeoutMs)
        } catch {
            poisonAndClose()
            throw error
        }
        guard readable else {
            return nil
        }
        let frame = try readWireFrameFromTransport()
        consumeAbandonedReplyIfPresent(frame)
        return frame
    }

    public func close() {
        transport.close()
    }

    private func requireHandshaken() throws {
        guard isHandshaken else {
            throw OwoCtlError.handshakeRequired
        }
    }

    private func requireNotPoisoned() throws {
        if isPoisoned {
            throw OwoCtlError.ioError(
                context: "OwoCtlClient",
                code: EBADF,
                message: "transport closed after protocol desync"
            )
        }
    }

    internal func poisonAndClose() {
        isPoisoned = true
        abandonedRequestIds.removeAll(keepingCapacity: false)
        transport.close()
    }

    private func writeFrameFailClosed(_ data: Data) throws {
        do {
            try transport.writeAll(data)
        } catch let err as OwoCtlError {
            if case .timeout = err {
                // Clean 0-byte write timeout leaves outbound framing aligned (partial writes throw invalidFrame).
                throw err
            }
            poisonAndClose()
            throw err
        } catch {
            poisonAndClose()
            throw error
        }
    }

    private func consumeStreamOpenFDIfNeeded(_ frame: WireFrame) throws {
        guard autoConsumeStreamFDs else { return }
        guard case .control(.notify(let method, _, _, let params)) = frame, method == "stream.open" else {
            return
        }
        guard let rawStreamID = params["stream_id"]?.uintValue,
              rawStreamID >= 1,
              let expectedStreamID = UInt32(exactly: rawStreamID)
        else {
            throw OwoCtlError.invalidFrame("stream.open notify requires stream_id in 1..=\(UInt32.max)")
        }

        let transportName: String?
        if let rawTransport = params["transport"] {
            guard case .string(let name) = rawTransport,
                  name == "fd" || name == "shm" || name == "inband"
            else {
                throw OwoCtlError.invalidFrame("unsupported stream.open transport")
            }
            transportName = name
        } else {
            transportName = nil
        }

        let declaredKind: StreamFdKind?
        if let rawKindValue = params["fd_kind"] {
            guard case .string(let rawKind) = rawKindValue,
                  let parsed = StreamFdKind(rawValue: rawKind)
            else {
                throw OwoCtlError.invalidFrame("unsupported stream.open fd_kind")
            }
            declaredKind = parsed
        } else {
            declaredKind = nil
        }

        guard transportName != nil || declaredKind != nil else {
            throw OwoCtlError.invalidFrame("stream.open notify requires transport or fd_kind")
        }

        if transportName == "inband" {
            if declaredKind != nil {
                throw OwoCtlError.invalidFrame("inband stream.open notify must not declare fd_kind")
            }
            return
        }

        let expectedKind: StreamFdKind
        if transportName == "shm" {
            if let declaredKind, declaredKind != .shm {
                throw OwoCtlError.invalidFrame("shm stream.open notify fd_kind must be 'shm'")
            }
            expectedKind = .shm
        } else {
            expectedKind = declaredKind ?? .socket
        }

        guard let fdTransport = transport as? any StreamFDSocketTransport else { return }
        let (tag, ownedFD) = try StreamFdHandoff.recv(sockFD: fdTransport.fd, expectedKind: expectedKind)
        defer { ownedFD.close() }
        guard tag == expectedStreamID else {
            throw OwoCtlError.invalidFrame(
                "stream.open SCM_RIGHTS tag mismatch: expected \(expectedStreamID), got \(tag)"
            )
        }
        if let handler = onStreamOpenFD {
            try handler(params, tag, expectedKind, ownedFD)
        }
    }

    private func consumeAbandonedReplyIfPresent(_ frame: WireFrame) {
        switch frame {
        case .control(.resOk(let id, _)), .control(.resErr(let id, _)):
            abandonedRequestIds.remove(id)
        default:
            break
        }
    }

    private func recordAbandonedRequestIdOrPoison(_ reqId: UInt64, reason: String) throws {
        if abandonedRequestIds.count >= Self.maxAbandonedRequestIds {
            poisonAndClose()
            throw OwoCtlError.invalidFrame(
                "exceeded abandoned request limit (\(Self.maxAbandonedRequestIds)); \(reason)"
            )
        }
        abandonedRequestIds.insert(reqId)
    }

    private func readWireFrameFromTransport() throws -> WireFrame {
        try requireNotPoisoned()
        let headerBytes: Data
        do {
            headerBytes = try transport.readExact(count: FRAME_HEADER_LEN)
        } catch let err as OwoCtlError {
            if case .timeout = err {
                // Clean frame-boundary timeout (0 bytes read of next header); partial header timeouts throw invalidFrame.
                throw err
            }
            poisonAndClose()
            throw err
        } catch {
            poisonAndClose()
            throw error
        }

        // Once the 4-byte header is consumed, any payload timeout/EOF/framing error desyncs the stream -> fail closed.
        do {
            let word = try WireCodec.readHeaderWord(headerBytes)
            let kind = try WireCodec.parseWireHeader(word, maxFrameBytes: maxFrameBytes)
            switch kind {
            case .json(let payloadLen):
                let payloadBytes = try transport.readExact(count: payloadLen)
                let frame = WireFrame.control(try WireCodec.decodePayload(payloadBytes))
                try consumeStreamOpenFDIfNeeded(frame)
                return frame
            case .inband(let payloadLen):
                let bodyBytes = try transport.readExact(count: payloadLen)
                let streamId = WireCodec.readBigEndianUInt32(bodyBytes, offset: 0)
                let payload = Data(bodyBytes.dropFirst(INBAND_STREAM_ID_LEN))
                return .inband(InbandFrame(streamId: streamId, payload: payload))
            }
        } catch OwoCtlError.timeout(let msg) {
            poisonAndClose()
            throw OwoCtlError.invalidFrame("mid-frame timeout while reading payload: \(msg)")
        } catch {
            poisonAndClose()
            throw error
        }
    }

    /// Sends one typed `req` and reads until its correlated `res(id: reqId)` arrives.
    /// Automatically replies `pong` to interleaved `ping` frames and buffers interleaved `notify`,
    /// server-forwarded `req`, and `inband` frames so bidirectional subscriptions never desync.
    private func callTypedUnchecked<P: Encodable>(
        method: String,
        params: P
    ) throws -> [String: JSONValue] {
        try requireNotPoisoned()
        let reqId = allocateRequestId()
        let frame = try WireCodec.encodeTypedRequest(
            id: reqId,
            method: method,
            params: params,
            maxFrameBytes: maxFrameBytes
        )
        return try sendAndAwaitResponse(reqId: reqId, frame: frame, methodLabel: method)
    }

    private func sendAndAwaitResponse(
        reqId: UInt64,
        frame: Data,
        methodLabel: String
    ) throws -> [String: JSONValue] {
        try requireNotPoisoned()
        try writeFrameFailClosed(frame)

        var skipped = 0
        while skipped < Self.maxInterleavedFramesPerRequest {
            let incoming: WireFrame
            do {
                incoming = try readWireFrameFromTransport()
            } catch let err as OwoCtlError {
                if case .timeout = err {
                    try recordAbandonedRequestIdOrPoison(
                        reqId,
                        reason: "timed out awaiting '\(methodLabel)'"
                    )
                }
                throw err
            }

            switch incoming {
            case .control(.resOk(let id, let result)):
                if id == reqId {
                    return result
                }
                if abandonedRequestIds.remove(id) != nil {
                    skipped += 1
                    continue
                }
                poisonAndClose()
                throw OwoCtlError.invalidFrame("mismatched response id \(id) (expected \(reqId))")

            case .control(.resErr(let id, let errorObj)):
                if id == reqId {
                    throw OwoCtlError.remoteError(errorObj)
                }
                if abandonedRequestIds.remove(id) != nil {
                    skipped += 1
                    continue
                }
                poisonAndClose()
                throw OwoCtlError.invalidFrame("mismatched error response id \(id) (expected \(reqId))")

            case .control(.ping(let tsMs)):
                let pongBytes = try WireCodec.encodeEnvelope(.pong(tsMs: tsMs), maxFrameBytes: maxFrameBytes)
                do {
                    try writeFrameFailClosed(pongBytes)
                } catch let err as OwoCtlError {
                    if case .timeout = err {
                        try recordAbandonedRequestIdOrPoison(
                            reqId,
                            reason: "timed out replying pong while awaiting '\(methodLabel)'"
                        )
                    }
                    throw err
                }
                skipped += 1

            case .control(.pong):
                skipped += 1

            case .control(.notify), .control(.req), .inband:
                pendingIncoming.append(incoming)
                skipped += 1
            }
        }

        try recordAbandonedRequestIdOrPoison(
            reqId,
            reason: "exceeded interleaved frame limit (\(Self.maxInterleavedFramesPerRequest)) awaiting '\(methodLabel)'"
        )
        throw OwoCtlError.invalidFrame(
            "exceeded interleaved frame limit (\(Self.maxInterleavedFramesPerRequest)) awaiting '\(methodLabel)'"
        )
    }
}

/// Transport exposing an underlying `AF_UNIX` descriptor capable of `SCM_RIGHTS` FD handoff.
public protocol StreamFDSocketTransport: OwoCtlTransport {
    /// Active Unix socket file descriptor (`-1` once closed).
    var fd: Int32 { get }
}

extension UnixSocketStream: StreamFDSocketTransport {}

extension OwoCtlClient where Transport == UnixSocketStream {
    /// Underlying Unix socket file descriptor for external `poll(2)` multiplexing (`-1` when closed).
    public var socketFileDescriptor: Int32 {
        transport.fd
    }

    /// Connects to a verified `0600` `AF_UNIX` `owod.sock` with automatic post-handshake
    /// `LOCAL_PEERTOKEN` re-verification on cold `launchd` activation.
    public static func connect(
        path: String? = nil,
        timeoutMs: UInt64 = HANDSHAKE_TIMEOUT_MS,
        policy: PeerAuthPolicy = .clientDefault
    ) throws -> OwoCtlClient<UnixSocketStream> {
        let resolvedPath = try path ?? resolveSocketPath()
        let stream = try UnixSocketStream.connect(path: resolvedPath, timeoutMs: timeoutMs, policy: policy)
        return OwoCtlClient(
            transport: stream,
            peer: stream.peer,
            authPolicy: policy,
            reverifyPeer: { transport, authPolicy in
                try transport.reverifyPeer(policy: authPolicy)
            }
        )
    }
}
