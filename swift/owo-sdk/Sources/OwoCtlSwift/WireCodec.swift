import Foundation

/// Length of the big-endian `u32` wire frame header in bytes.
public let FRAME_HEADER_LEN = 4

/// Maximum control-plane frame payload size in bytes (`256 KiB`, `SPEC.md` §3.1).
public let MAX_FRAME_BYTES = 262_144

/// Maximum JSON nesting depth enforced before invoking `JSONDecoder`.
public let MAX_JSON_DEPTH = 64

/// Frame header bit 31 (`0x8000_0000`): marks an `inband` binary stream frame.
public let INBAND_FRAME_BIT: UInt32 = 0x8000_0000

/// Frame header bit 30 (`0x4000_0000`): reserved for future opt-in CBOR framing (fail-closed).
public let CBOR_RESERVED_BIT: UInt32 = 0x4000_0000

/// Lower 30 bits of the `u32 BE` frame header carrying payload length in bytes.
public let FRAME_LEN_MASK: UInt32 = 0x3FFF_FFFF

/// Length of the `u32 BE` `stream_id` prefix inside an `inband` frame payload.
public let INBAND_STREAM_ID_LEN = 4

/// Classification of a decoded 4-byte `u32 BE` wire frame header.
public enum FrameHeaderKind: Sendable, Equatable {
    case json(payloadLen: Int)
    case inband(payloadLen: Int)
}

/// Decoded `inband` binary frame (`bit 31 = 1`, `stream_id: u32 BE`, raw payload bytes).
public struct InbandFrame: Sendable, Equatable {
    public let streamId: UInt32
    public let payload: Data

    public init(streamId: UInt32, payload: Data) {
        self.streamId = streamId
        self.payload = payload
    }
}

/// Multiplexed `owo-ctl` v2 wire frame: JSON control `WireEnvelope` (`bit 31 = 0`)
/// or binary `InbandFrame` (`bit 31 = 1`). Reserved `bit 30` fails closed.
public enum WireFrame: Sendable, Equatable {
    case control(WireEnvelope)
    case inband(InbandFrame)
}

/// Top-level bidirectional `owo-ctl` v2 wire envelope matching `crates/owo-ctl/src/model.rs`.
public enum WireEnvelope: Sendable, Equatable {
    case req(id: UInt64, method: String, params: [String: JSONValue])
    case resOk(id: UInt64, result: [String: JSONValue])
    case resErr(id: UInt64, error: ErrorObject)
    case notify(method: String, seq: UInt64?, tsMs: UInt64?, params: [String: JSONValue])
    case ping(tsMs: UInt64)
    case pong(tsMs: UInt64)

    public func validate() throws {
        switch self {
        case .req(let id, let method, _):
            if id == 0 {
                throw OwoCtlError.invalidParams("req.id must be >= 1")
            }
            if !isValidMethodName(method) {
                throw OwoCtlError.invalidParams("invalid req.method '\(method)'")
            }
        case .resOk(let id, _):
            if id == 0 {
                throw OwoCtlError.invalidParams("res.id must be >= 1")
            }
        case .resErr(let id, let error):
            if id == 0 {
                throw OwoCtlError.invalidParams("res.id must be >= 1")
            }
            try error.validate()
        case .notify(let method, _, _, _):
            if !isValidMethodName(method) {
                throw OwoCtlError.invalidParams("invalid notify.method '\(method)'")
            }
        case .ping, .pong:
            break
        }
    }
}

/// Single-pass dynamic coding key for strict unknown-field rejection on `WireEnvelope`.
private struct AnyCodingKey: CodingKey {
    let stringValue: String
    let intValue: Int?

    init?(stringValue: String) {
        self.stringValue = stringValue
        self.intValue = nil
    }

    init?(intValue: Int) {
        self.stringValue = String(intValue)
        self.intValue = intValue
    }
}

extension WireEnvelope: Codable {
    private enum EnvelopeKey: String, CodingKey {
        case type
        case id
        case ok
        case method
        case seq
        case tsMs = "ts_ms"
        case params
        case result
        case error
    }

    public init(from decoder: Decoder) throws {
        let allContainer = try decoder.container(keyedBy: AnyCodingKey.self)
        let presentKeys = Set(allContainer.allKeys.map(\.stringValue))
        let allowedKeys: Set<String> = ["type", "id", "ok", "method", "seq", "ts_ms", "params", "result", "error"]
        for key in presentKeys where !allowedKeys.contains(key) {
            throw OwoCtlError.invalidFrame("unknown field '\(key)' in wire envelope")
        }

        let container = try decoder.container(keyedBy: EnvelopeKey.self)
        let kind = try container.decode(String.self, forKey: .type)
        let env: WireEnvelope

        switch kind {
        case "req":
            let forbidden: Set<String> = ["ok", "seq", "ts_ms", "result", "error"]
            if !presentKeys.isDisjoint(with: forbidden) {
                throw OwoCtlError.invalidFrame("unexpected field in req envelope")
            }
            let id = try container.decode(UInt64.self, forKey: .id)
            let method = try container.decode(String.self, forKey: .method)
            let params = try container.decode([String: JSONValue].self, forKey: .params)
            env = .req(id: id, method: method, params: params)

        case "res":
            let forbidden: Set<String> = ["method", "seq", "ts_ms", "params"]
            if !presentKeys.isDisjoint(with: forbidden) {
                throw OwoCtlError.invalidFrame("unexpected field in res envelope")
            }
            let id = try container.decode(UInt64.self, forKey: .id)
            let ok = try container.decode(Bool.self, forKey: .ok)
            if ok {
                if presentKeys.contains("error") {
                    throw OwoCtlError.invalidFrame("res envelope with ok=true cannot carry error")
                }
                let result = try container.decode([String: JSONValue].self, forKey: .result)
                env = .resOk(id: id, result: result)
            } else {
                if presentKeys.contains("result") {
                    throw OwoCtlError.invalidFrame("res envelope with ok=false cannot carry result")
                }
                let error = try container.decode(ErrorObject.self, forKey: .error)
                env = .resErr(id: id, error: error)
            }

        case "notify":
            let forbidden: Set<String> = ["id", "ok", "result", "error"]
            if !presentKeys.isDisjoint(with: forbidden) {
                throw OwoCtlError.invalidFrame("unexpected field in notify envelope")
            }
            let method = try container.decode(String.self, forKey: .method)
            let seq = try container.decodeIfPresent(UInt64.self, forKey: .seq)
            let tsMs = try container.decodeIfPresent(UInt64.self, forKey: .tsMs)
            let params = try container.decode([String: JSONValue].self, forKey: .params)
            env = .notify(method: method, seq: seq, tsMs: tsMs, params: params)

        case "ping", "pong":
            let forbidden: Set<String> = ["id", "ok", "method", "seq", "params", "result", "error"]
            if !presentKeys.isDisjoint(with: forbidden) {
                throw OwoCtlError.invalidFrame("unexpected field in \(kind) envelope")
            }
            let tsMs = try container.decode(UInt64.self, forKey: .tsMs)
            env = (kind == "ping") ? .ping(tsMs: tsMs) : .pong(tsMs: tsMs)

        default:
            throw OwoCtlError.invalidFrame("unknown envelope type '\(kind)'")
        }

        try env.validate()
        self = env
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: EnvelopeKey.self)
        switch self {
        case .req(let id, let method, let params):
            try container.encode("req", forKey: .type)
            try container.encode(id, forKey: .id)
            try container.encode(method, forKey: .method)
            try container.encode(params, forKey: .params)
        case .resOk(let id, let result):
            try container.encode("res", forKey: .type)
            try container.encode(id, forKey: .id)
            try container.encode(true, forKey: .ok)
            try container.encode(result, forKey: .result)
        case .resErr(let id, let error):
            try container.encode("res", forKey: .type)
            try container.encode(id, forKey: .id)
            try container.encode(false, forKey: .ok)
            try container.encode(error, forKey: .error)
        case .notify(let method, let seq, let tsMs, let params):
            try container.encode("notify", forKey: .type)
            try container.encode(method, forKey: .method)
            try container.encodeIfPresent(seq, forKey: .seq)
            try container.encodeIfPresent(tsMs, forKey: .tsMs)
            try container.encode(params, forKey: .params)
        case .ping(let tsMs):
            try container.encode("ping", forKey: .type)
            try container.encode(tsMs, forKey: .tsMs)
        case .pong(let tsMs):
            try container.encode("pong", forKey: .type)
            try container.encode(tsMs, forKey: .tsMs)
        }
    }
}

/// Direct single-pass encoder for typed request/notify envelopes (avoids double JSON round-trip on hot paths).
private struct TypedReqEnvelope<P: Encodable>: Encodable {
    let type = "req"
    let id: UInt64
    let method: String
    let params: P
}

private struct TypedNotifyEnvelope<P: Encodable>: Encodable {
    let type = "notify"
    let method: String
    let seq: UInt64?
    let tsMs: UInt64?
    let params: P

    enum CodingKeys: String, CodingKey {
        case type
        case method
        case seq
        case tsMs = "ts_ms"
        case params
    }
}

/// Sans-IO `u32 BE` length-prefixed UTF-8 JSON and MSB `bit 31` inband framing codec.
public enum WireCodec {
    /// Iterative O(n) JSON nesting depth check over raw bytes before invoking `JSONDecoder`.
    public static func checkJsonDepth(_ raw: Data, maxDepth: Int = MAX_JSON_DEPTH) throws {
        var depth = 0
        var inString = false
        var escaped = false

        for byte in raw {
            if inString {
                if escaped {
                    escaped = false
                } else if byte == UInt8(ascii: "\\") {
                    escaped = true
                } else if byte == UInt8(ascii: "\"") {
                    inString = false
                }
                continue
            }
            switch byte {
            case UInt8(ascii: "\""):
                inString = true
            case UInt8(ascii: "{"), UInt8(ascii: "["):
                depth += 1
                if depth > maxDepth {
                    throw OwoCtlError.jsonDepthExceeded(maxDepth: maxDepth)
                }
            case UInt8(ascii: "}"), UInt8(ascii: "]"):
                if depth > 0 {
                    depth -= 1
                }
            default:
                break
            }
        }
    }

    /// Parses and validates a 4-byte `u32 BE` multiplexed wire header before allocating storage.
    ///
    /// Preserves `frameTooLarge` on legacy NDJSON crosstalk (`0x7B...` where `maskedLen > cap`),
    /// fails closed on reserved CBOR `bit 30`, zero-length frames, and short inband frames.
    public static func parseWireHeader(
        _ headerWord: UInt32,
        maxFrameBytes: Int = MAX_FRAME_BYTES
    ) throws -> FrameHeaderKind {
        let cap = min(maxFrameBytes, MAX_FRAME_BYTES)
        let payloadLen = Int(headerWord & FRAME_LEN_MASK)
        if payloadLen > cap {
            throw OwoCtlError.frameTooLarge(len: Int(headerWord), max: cap)
        }
        if (headerWord & CBOR_RESERVED_BIT) != 0 {
            throw OwoCtlError.invalidFrame("reserved CBOR frame header bit 30 is set")
        }
        if payloadLen == 0 {
            throw OwoCtlError.invalidFrame("zero-length frame is forbidden")
        }
        if (headerWord & INBAND_FRAME_BIT) != 0 {
            if payloadLen < INBAND_STREAM_ID_LEN {
                throw OwoCtlError.invalidFrame(
                    "inband frame body (\(payloadLen) B) shorter than 4-byte stream_id"
                )
            }
            return .inband(payloadLen: payloadLen)
        }
        return .json(payloadLen: payloadLen)
    }

    /// Validates a JSON control-plane frame header (rejecting `bit 30` and `bit 31`).
    public static func validateJsonFrameHeader(
        _ headerWord: UInt32,
        maxFrameBytes: Int = MAX_FRAME_BYTES
    ) throws -> Int {
        switch try parseWireHeader(headerWord, maxFrameBytes: maxFrameBytes) {
        case .json(let payloadLen):
            return payloadLen
        case .inband:
            throw OwoCtlError.invalidFrame(
                "unexpected inband binary frame (bit 31 = 1) on JSON control decoder"
            )
        }
    }

    private static func makeFramedBuffer(capacity: Int) -> [UInt8] {
        var buf: [UInt8] = []
        buf.reserveCapacity(FRAME_HEADER_LEN + capacity)
        buf.append(0)
        buf.append(0)
        buf.append(0)
        buf.append(0)
        return buf
    }

    private static func finishFramedBuffer(_ buf: inout [UInt8], maxFrameBytes: Int) throws -> Data {
        let payloadLen = buf.count - FRAME_HEADER_LEN
        let cap = min(maxFrameBytes, MAX_FRAME_BYTES)
        if payloadLen <= 0 {
            throw OwoCtlError.invalidFrame("serialized envelope cannot be empty")
        }
        if payloadLen > cap {
            throw OwoCtlError.frameTooLarge(len: payloadLen, max: cap)
        }
        let len = UInt32(payloadLen)
        buf[0] = UInt8((len >> 24) & 0xFF)
        buf[1] = UInt8((len >> 16) & 0xFF)
        buf[2] = UInt8((len >> 8) & 0xFF)
        buf[3] = UInt8(len & 0xFF)
        return Data(buf)
    }

    /// Encodes a `WireEnvelope` into a compact `u32 BE` length-prefixed UTF-8 JSON frame
    /// directly into a single framed byte buffer (zero intermediate wrapper dictionaries).
    public static func encodeEnvelope(
        _ envelope: WireEnvelope,
        maxFrameBytes: Int = MAX_FRAME_BYTES
    ) throws -> Data {
        try envelope.validate()
        var buf = makeFramedBuffer(capacity: 192)
        switch envelope {
        case .req(let id, let method, let params):
            buf.append(contentsOf: #"{"type":"req","id":"#.utf8)
            JSONValue.appendUInt64(id, to: &buf)
            buf.append(contentsOf: #","method":"#.utf8)
            JSONValue.appendEscapedString(method, to: &buf)
            buf.append(contentsOf: #","params":"#.utf8)
            try JSONValue.appendObject(params, to: &buf)
            buf.append(0x7D)
        case .resOk(let id, let result):
            buf.append(contentsOf: #"{"type":"res","id":"#.utf8)
            JSONValue.appendUInt64(id, to: &buf)
            buf.append(contentsOf: #","ok":true,"result":"#.utf8)
            try JSONValue.appendObject(result, to: &buf)
            buf.append(0x7D)
        case .resErr(let id, let error):
            buf.append(contentsOf: #"{"type":"res","id":"#.utf8)
            JSONValue.appendUInt64(id, to: &buf)
            buf.append(contentsOf: #","ok":false,"error":{"code":"#.utf8)
            JSONValue.appendEscapedString(error.code.rawValue, to: &buf)
            buf.append(contentsOf: #","message":"#.utf8)
            JSONValue.appendEscapedString(error.message, to: &buf)
            buf.append(contentsOf: error.retryable ? #","retryable":true"#.utf8 : #","retryable":false"#.utf8)
            if let approvalId = error.approvalId {
                buf.append(contentsOf: #","approval_id":"#.utf8)
                JSONValue.appendEscapedString(approvalId, to: &buf)
            }
            if let data = error.data {
                buf.append(contentsOf: #","data":"#.utf8)
                try JSONValue.appendObject(data, to: &buf)
            }
            buf.append(0x7D)
            buf.append(0x7D)
        case .notify(let method, let seq, let tsMs, let params):
            buf.append(contentsOf: #"{"type":"notify","method":"#.utf8)
            JSONValue.appendEscapedString(method, to: &buf)
            if let seq {
                buf.append(contentsOf: #","seq":"#.utf8)
                JSONValue.appendUInt64(seq, to: &buf)
            }
            if let tsMs {
                buf.append(contentsOf: #","ts_ms":"#.utf8)
                JSONValue.appendUInt64(tsMs, to: &buf)
            }
            buf.append(contentsOf: #","params":"#.utf8)
            try JSONValue.appendObject(params, to: &buf)
            buf.append(0x7D)
        case .ping(let tsMs):
            buf.append(contentsOf: #"{"type":"ping","ts_ms":"#.utf8)
            JSONValue.appendUInt64(tsMs, to: &buf)
            buf.append(0x7D)
        case .pong(let tsMs):
            buf.append(contentsOf: #"{"type":"pong","ts_ms":"#.utf8)
            JSONValue.appendUInt64(tsMs, to: &buf)
            buf.append(0x7D)
        }
        return try finishFramedBuffer(&buf, maxFrameBytes: maxFrameBytes)
    }

    /// Zero-reflection hot-path encoder for `service.call` requests (single framed buffer).
    public static func encodeServiceCallRequest(
        id: UInt64,
        params: ServiceCallParams,
        maxFrameBytes: Int = MAX_FRAME_BYTES
    ) throws -> Data {
        guard id > 0 else {
            throw OwoCtlError.invalidParams("req.id must be >= 1")
        }
        var buf = makeFramedBuffer(capacity: 224)
        buf.append(contentsOf: #"{"type":"req","id":"#.utf8)
        JSONValue.appendUInt64(id, to: &buf)
        buf.append(contentsOf: #","method":"service.call","params":{"service_id":"#.utf8)
        JSONValue.appendEscapedString(params.serviceId, to: &buf)
        buf.append(contentsOf: #","action":"#.utf8)
        JSONValue.appendEscapedString(params.action, to: &buf)
        buf.append(contentsOf: #","arguments":"#.utf8)
        try JSONValue.appendObject(params.arguments, to: &buf)
        if let timeoutMs = params.timeoutMs {
            buf.append(contentsOf: #","timeout_ms":"#.utf8)
            JSONValue.appendUInt64(timeoutMs, to: &buf)
        }
        if !params.callStack.isEmpty {
            buf.append(contentsOf: #","call_stack":["#.utf8)
            for (idx, item) in params.callStack.enumerated() {
                if idx > 0 { buf.append(0x2C) }
                JSONValue.appendEscapedString(item, to: &buf)
            }
            buf.append(0x5D)
        }
        if let deadline = params.deadlineUnixMs {
            buf.append(contentsOf: #","deadline_unix_ms":"#.utf8)
            JSONValue.appendUInt64(deadline, to: &buf)
        }
        if let idem = params.idempotencyKey {
            buf.append(contentsOf: #","idempotency_key":"#.utf8)
            JSONValue.appendEscapedString(idem, to: &buf)
        }
        if let targetHost = params.targetHost {
            buf.append(contentsOf: #","target_host":"#.utf8)
            JSONValue.appendEscapedString(targetHost, to: &buf)
        }
        if let approvalToken = params.approvalToken {
            buf.append(contentsOf: #","approval_token":"#.utf8)
            JSONValue.appendEscapedString(approvalToken, to: &buf)
        }
        buf.append(0x7D)
        buf.append(0x7D)
        return try finishFramedBuffer(&buf, maxFrameBytes: maxFrameBytes)
    }

    /// Zero-reflection hot-path encoder for `log.emit` notifications (single framed buffer).
    public static func encodeLogEmitNotify(
        params: LogEmitParams,
        maxFrameBytes: Int = MAX_FRAME_BYTES
    ) throws -> Data {
        var buf = makeFramedBuffer(capacity: 256)
        buf.append(contentsOf: #"{"type":"notify","method":"log.emit""#.utf8)
        if let tsMs = params.tsMs {
            buf.append(contentsOf: #","ts_ms":"#.utf8)
            JSONValue.appendUInt64(tsMs, to: &buf)
        }
        buf.append(contentsOf: #","params":{"level":"#.utf8)
        JSONValue.appendEscapedString(params.level.rawValue, to: &buf)
        buf.append(contentsOf: #","service":"#.utf8)
        JSONValue.appendEscapedString(params.service, to: &buf)
        buf.append(contentsOf: #","kind":"#.utf8)
        JSONValue.appendEscapedString(params.kind.rawValue, to: &buf)
        buf.append(contentsOf: #","message":"#.utf8)
        JSONValue.appendEscapedString(params.message, to: &buf)
        buf.append(contentsOf: #","payload":"#.utf8)
        try params.payload.appendJSON(to: &buf)
        if let tsMs = params.tsMs {
            buf.append(contentsOf: #","ts_ms":"#.utf8)
            JSONValue.appendUInt64(tsMs, to: &buf)
        }
        if let tsMonoNs = params.tsMonoNs {
            buf.append(contentsOf: #","ts_mono_ns":"#.utf8)
            JSONValue.appendUInt64(tsMonoNs, to: &buf)
        }
        if let sessionId = params.sessionId {
            buf.append(contentsOf: #","session_id":"#.utf8)
            JSONValue.appendEscapedString(sessionId, to: &buf)
        }
        if let opId = params.opId {
            buf.append(contentsOf: #","op_id":"#.utf8)
            JSONValue.appendEscapedString(opId, to: &buf)
        }
        buf.append(0x7D)
        buf.append(0x7D)
        return try finishFramedBuffer(&buf, maxFrameBytes: maxFrameBytes)
    }

    /// Single-pass typed `req` frame encoder for low-latency RPC hot paths.
    public static func encodeTypedRequest<P: Encodable>(
        id: UInt64,
        method: String,
        params: P,
        maxFrameBytes: Int = MAX_FRAME_BYTES
    ) throws -> Data {
        guard id > 0 else {
            throw OwoCtlError.invalidParams("req.id must be >= 1")
        }
        guard isValidMethodName(method) else {
            throw OwoCtlError.invalidParams("invalid req.method '\(method)'")
        }
        let payload: Data
        do {
            payload = try JSONEncoder().encode(TypedReqEnvelope(id: id, method: method, params: params))
        } catch {
            throw OwoCtlError.invalidFrame("failed to serialize typed req: \(error)")
        }
        return try frameJsonPayload(payload, maxFrameBytes: maxFrameBytes)
    }

    /// Single-pass typed `notify` frame encoder for low-latency `log.emit` hot paths.
    public static func encodeTypedNotify<P: Encodable>(
        method: String,
        seq: UInt64? = nil,
        tsMs: UInt64? = nil,
        params: P,
        maxFrameBytes: Int = MAX_FRAME_BYTES
    ) throws -> Data {
        guard isValidMethodName(method) else {
            throw OwoCtlError.invalidParams("invalid notify.method '\(method)'")
        }
        let payload: Data
        do {
            payload = try JSONEncoder().encode(
                TypedNotifyEnvelope(method: method, seq: seq, tsMs: tsMs, params: params)
            )
        } catch {
            throw OwoCtlError.invalidFrame("failed to serialize typed notify: \(error)")
        }
        return try frameJsonPayload(payload, maxFrameBytes: maxFrameBytes)
    }

    /// Encodes an `inband` MSB binary frame (`bit 31 = 1`, `bit 30 = 0`).
    public static func encodeInbandFrame(
        streamId: UInt32,
        payload: Data,
        maxFrameBytes: Int = MAX_FRAME_BYTES
    ) throws -> Data {
        let cap = min(maxFrameBytes, MAX_FRAME_BYTES)
        let (bodyLen, overflow) = INBAND_STREAM_ID_LEN.addingReportingOverflow(payload.count)
        if overflow || bodyLen > cap {
            throw OwoCtlError.frameTooLarge(len: overflow ? Int.max : bodyLen, max: cap)
        }
        let headerWord = (INBAND_FRAME_BIT | UInt32(bodyLen)).bigEndian
        let streamWord = streamId.bigEndian
        var out = Data(capacity: FRAME_HEADER_LEN + bodyLen)
        withUnsafeBytes(of: headerWord) { out.append(contentsOf: $0) }
        withUnsafeBytes(of: streamWord) { out.append(contentsOf: $0) }
        out.append(payload)
        return out
    }

    private static let allowedEnvelopeKeys: Set<String> = [
        "type", "id", "ok", "method", "seq", "ts_ms", "params", "result", "error",
    ]

    private static func isValidUTF8(_ data: Data) -> Bool {
        let allASCII = data.withUnsafeBytes { rawBuf -> Bool in
            let bytes = rawBuf.bindMemory(to: UInt8.self)
            for b in bytes where b >= 0x80 {
                return false
            }
            return true
        }
        if allASCII {
            return true
        }
        return String(data: data, encoding: .utf8) != nil
    }

    /// Decodes a validated JSON payload (without the 4-byte length prefix) into a `WireEnvelope`
    /// using the zero-throw `JSONValue.parseUTF8` parser for `< 150 us` p99 control dispatch.
    public static func decodePayload(_ payload: Data) throws -> WireEnvelope {
        if payload.isEmpty {
            throw OwoCtlError.invalidFrame("zero-length payload is forbidden")
        }
        if let last = payload.last, last == UInt8(ascii: "\n") || last == UInt8(ascii: "\r") {
            throw OwoCtlError.invalidFrame("trailing CR/LF is forbidden on wire frames")
        }
        guard isValidUTF8(payload) else {
            throw OwoCtlError.invalidUtf8("wire payload is not valid UTF-8")
        }
        let parsed = try JSONValue.parseUTF8(payload, maxDepth: MAX_JSON_DEPTH)
        guard case .object(let map) = parsed else {
            throw OwoCtlError.invalidFrame("wire envelope must be a JSON object")
        }
        return try buildEnvelope(from: map)
    }

    private static func buildEnvelope(from map: [String: JSONValue]) throws -> WireEnvelope {
        for key in map.keys where !allowedEnvelopeKeys.contains(key) {
            throw OwoCtlError.invalidFrame("unknown field '\(key)' in wire envelope")
        }
        guard case .string(let kind) = map["type"] else {
            throw OwoCtlError.invalidFrame("envelope missing string field 'type'")
        }
        let env: WireEnvelope
        switch kind {
        case "req":
            if map["ok"] != nil || map["seq"] != nil || map["ts_ms"] != nil || map["result"] != nil || map["error"] != nil {
                throw OwoCtlError.invalidFrame("unexpected field in req envelope")
            }
            guard let id = map["id"]?.uintValue else {
                throw OwoCtlError.invalidFrame("req envelope missing uint64 'id'")
            }
            guard let method = map["method"]?.stringValue else {
                throw OwoCtlError.invalidFrame("req envelope missing string 'method'")
            }
            guard let params = map["params"]?.objectValue else {
                throw OwoCtlError.invalidFrame("req envelope missing object 'params'")
            }
            env = .req(id: id, method: method, params: params)

        case "res":
            if map["method"] != nil || map["seq"] != nil || map["ts_ms"] != nil || map["params"] != nil {
                throw OwoCtlError.invalidFrame("unexpected field in res envelope")
            }
            guard let id = map["id"]?.uintValue else {
                throw OwoCtlError.invalidFrame("res envelope missing uint64 'id'")
            }
            guard let ok = map["ok"]?.boolValue else {
                throw OwoCtlError.invalidFrame("res envelope missing bool 'ok'")
            }
            if ok {
                if map["error"] != nil {
                    throw OwoCtlError.invalidFrame("res envelope with ok=true cannot carry error")
                }
                guard let result = map["result"]?.objectValue else {
                    throw OwoCtlError.invalidFrame("res envelope missing object 'result'")
                }
                env = .resOk(id: id, result: result)
            } else {
                if map["result"] != nil {
                    throw OwoCtlError.invalidFrame("res envelope with ok=false cannot carry result")
                }
                guard let errMap = map["error"]?.objectValue else {
                    throw OwoCtlError.invalidFrame("res envelope missing object 'error'")
                }
                guard let codeStr = errMap["code"]?.stringValue,
                    let code = ErrorCode(rawValue: codeStr),
                    let msg = errMap["message"]?.stringValue
                else {
                    throw OwoCtlError.invalidFrame("malformed error object in res envelope")
                }
                let retryable = errMap["retryable"]?.boolValue ?? false
                let approvalId = errMap["approval_id"]?.stringValue
                let data = errMap["data"]?.objectValue
                env = .resErr(
                    id: id,
                    error: ErrorObject(code: code, message: msg, retryable: retryable, approvalId: approvalId, data: data)
                )
            }

        case "notify":
            if map["id"] != nil || map["ok"] != nil || map["result"] != nil || map["error"] != nil {
                throw OwoCtlError.invalidFrame("unexpected field in notify envelope")
            }
            guard let method = map["method"]?.stringValue else {
                throw OwoCtlError.invalidFrame("notify envelope missing string 'method'")
            }
            guard let params = map["params"]?.objectValue else {
                throw OwoCtlError.invalidFrame("notify envelope missing object 'params'")
            }
            let seq = map["seq"].flatMap { $0 == .null ? nil : $0.uintValue }
            let tsMs = map["ts_ms"].flatMap { $0 == .null ? nil : $0.uintValue }
            env = .notify(method: method, seq: seq, tsMs: tsMs, params: params)

        case "ping", "pong":
            if map["id"] != nil || map["ok"] != nil || map["method"] != nil || map["seq"] != nil
                || map["params"] != nil || map["result"] != nil || map["error"] != nil
            {
                throw OwoCtlError.invalidFrame("unexpected field in \(kind) envelope")
            }
            guard let tsMs = map["ts_ms"]?.uintValue else {
                throw OwoCtlError.invalidFrame("\(kind) envelope missing uint64 'ts_ms'")
            }
            env = (kind == "ping") ? .ping(tsMs: tsMs) : .pong(tsMs: tsMs)

        default:
            throw OwoCtlError.invalidFrame("unknown envelope type '\(kind)'")
        }
        try env.validate()
        return env
    }

    /// Decodes a complete `u32 BE` length-prefixed JSON control frame (rejects `bit 31` inband).
    public static func decodeEnvelopeFrame(
        _ frameBytes: Data,
        maxFrameBytes: Int = MAX_FRAME_BYTES
    ) throws -> WireEnvelope {
        switch try decodeWireFrame(frameBytes, maxFrameBytes: maxFrameBytes) {
        case .control(let envelope):
            return envelope
        case .inband:
            throw OwoCtlError.invalidFrame(
                "unexpected inband binary frame (bit 31 = 1) on JSON control decoder"
            )
        }
    }

    /// Decodes a complete multiplexed `u32 BE` wire frame (`control` JSON or `inband` binary).
    public static func decodeWireFrame(
        _ frameBytes: Data,
        maxFrameBytes: Int = MAX_FRAME_BYTES
    ) throws -> WireFrame {
        let word = try readHeaderWord(frameBytes)
        let kind = try parseWireHeader(word, maxFrameBytes: maxFrameBytes)
        let body = frameBytes.dropFirst(FRAME_HEADER_LEN)
        switch kind {
        case .json(let payloadLen):
            guard body.count == payloadLen else {
                throw OwoCtlError.invalidFrame(
                    "declared length \(payloadLen) does not match payload length \(body.count)"
                )
            }
            return .control(try decodePayload(body))
        case .inband(let payloadLen):
            guard body.count == payloadLen else {
                throw OwoCtlError.invalidFrame(
                    "declared inband length \(payloadLen) does not match body length \(body.count)"
                )
            }
            let bodyData = Data(body)
            let streamId = readBigEndianUInt32(bodyData, offset: 0)
            let payload = Data(bodyData.dropFirst(INBAND_STREAM_ID_LEN))
            return .inband(InbandFrame(streamId: streamId, payload: payload))
        }
    }

    private static func frameJsonPayload(_ payload: Data, maxFrameBytes: Int) throws -> Data {
        let cap = min(maxFrameBytes, MAX_FRAME_BYTES)
        if payload.isEmpty {
            throw OwoCtlError.invalidFrame("serialized envelope cannot be empty")
        }
        if payload.count > cap {
            throw OwoCtlError.frameTooLarge(len: payload.count, max: cap)
        }
        let headerWord = UInt32(payload.count).bigEndian
        var frame = Data(capacity: FRAME_HEADER_LEN + payload.count)
        withUnsafeBytes(of: headerWord) { frame.append(contentsOf: $0) }
        frame.append(payload)
        return frame
    }

    static func readHeaderWord(_ bytes: Data) throws -> UInt32 {
        guard bytes.count >= FRAME_HEADER_LEN else {
            throw OwoCtlError.invalidFrame(
                "frame shorter than 4-byte header (\(bytes.count) B)"
            )
        }
        return readBigEndianUInt32(bytes, offset: 0)
    }

    static func readBigEndianUInt32(_ data: Data, offset: Int) -> UInt32 {
        let start = data.index(data.startIndex, offsetBy: offset)
        let b0 = UInt32(data[start])
        let b1 = UInt32(data[data.index(start, offsetBy: 1)])
        let b2 = UInt32(data[data.index(start, offsetBy: 2)])
        let b3 = UInt32(data[data.index(start, offsetBy: 3)])
        return (b0 << 24) | (b1 << 16) | (b2 << 8) | b3
    }
}
