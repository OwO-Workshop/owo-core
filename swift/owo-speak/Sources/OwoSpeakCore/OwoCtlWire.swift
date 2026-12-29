import Foundation
@_exported import OwoCtlSwift
import OwoKit

/// Canonical `OwO Speak` constants complementing `OwoCtlSwift`.
public enum OwoCtlConstants {
    public static let protocolName = PROTOCOL_NAME
    public static let protocolVersion = ProtocolVersion.v2_0_0.description
    public static let minProtocolVersion = ProtocolVersion.v2_0_0.description
    public static let maxSunPathBytes = MAX_SUN_PATH_BYTES
    public static let maxFrameBytes = MAX_FRAME_BYTES
    public static let maxStatePayloadBytes = 4_096
    public static let maxJSONDepth = MAX_JSON_DEPTH
    public static let frameHeaderLen = FRAME_HEADER_LEN
    public static let cborReservedBit: UInt32 = CBOR_RESERVED_BIT
    public static let inbandFrameBit: UInt32 = INBAND_FRAME_BIT
    public static let frameLenMask: UInt32 = FRAME_LEN_MASK
    public static let speakServiceID = "speak"
    public static let speakVersion = "2.0.0"

    /// Resolves the live runtime version from `Bundle.main` (`CFBundleShortVersionString`),
    /// falling back to `speakVersion` for bare SwiftPM CLI/test runs.
    public static var runtimeVersion: String {
        resolveRuntimeVersion(bundle: .main)
    }

    public static func resolveRuntimeVersion(bundle: Bundle = .main) -> String {
        if let raw = bundle.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String {
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty {
                return trimmed
            }
        }
        return speakVersion
    }
    public static let maxOverlayTTLMs: UInt64 = 60_000
    public static let defaultOverlayTTLMs: UInt64 = 30_000
    public static let maxCapturePixelDimension = 8_192
    public static let maxCaptureTotalPixels = 16_777_216
    public static let rmsShmFormat = "rms.f32x32.v1"
    public static let rmsShmBandCount = 32
    public static let rmsShmHeaderBytes = 16
    public static let rmsShmTotalBytes = 4_096
    public static let rmsShmPayloadBytes = rmsShmBandCount * MemoryLayout<Float>.size
    public static let featureScmRights = "scm_rights"
}

/// Speak-specific wire validators delegating core protocol rules to `OwoCtlSwift`.
public enum OwoCtlValidators {
    public static func isValidServiceID(_ s: String) -> Bool {
        OwoCtlSwift.isValidServiceId(s)
    }

    public static func validateOptionalConcreteHostID(_ hostID: String?) throws {
        guard let hostID else { return }
        guard hostID != "all", OwoCtlSwift.isValidServiceId(hostID) else {
            throw OwoCtlError.invalidParams("invalid concrete host_id '\(hostID)'")
        }
    }

    public static func isValidCommandName(_ s: String) -> Bool {
        OwoCtlSwift.isValidCommandName(s)
    }

    public static func isValidMethodName(_ s: String) -> Bool {
        OwoCtlSwift.isValidMethodName(s)
    }

    public static func isValidEventTopic(_ s: String) -> Bool {
        OwoCtlSwift.isValidEventTopic(s)
    }

    public static func isValidStateKey(_ s: String) -> Bool {
        OwoCtlSwift.isValidStateKey(s)
    }

    /// Validates `^[a-z0-9][a-z0-9_-]{0,31}$`.
    public static func isValidSurfaceID(_ s: String) -> Bool {
        let bytes = Array(s.utf8)
        guard !bytes.isEmpty, bytes.count <= 32, isLowerOrDigit(bytes[0]) else { return false }
        return bytes.dropFirst().allSatisfy {
            isLowerOrDigit($0) || $0 == UInt8(ascii: "_") || $0 == UInt8(ascii: "-")
        }
    }

    /// Validates lowercase 64-char hex SHA-256 string.
    public static func isValidSHA256Hex(_ s: String) -> Bool {
        let bytes = Array(s.utf8)
        guard bytes.count == 64 else { return false }
        return bytes.allSatisfy {
            ($0 >= UInt8(ascii: "0") && $0 <= UInt8(ascii: "9"))
                || ($0 >= UInt8(ascii: "a") && $0 <= UInt8(ascii: "f"))
        }
    }

    public static func validatePrintableField(_ value: String, field: String, maxLen: Int) throws {
        let bytes = Array(value.utf8)
        guard !bytes.isEmpty, bytes.count <= maxLen else {
            throw OwoCtlError.invalidParams("\(field) length must be 1..=\(maxLen) bytes")
        }
        if bytes.contains(where: { $0 < 0x20 || $0 == 0x7F }) {
            throw OwoCtlError.invalidParams("\(field) must not contain control bytes")
        }
    }

    /// Fail-closed path validation: rejects empty, NUL/control bytes, `..` traversal,
    /// trailing `/`, and URL schemes.
    public static func validateSafePath(_ path: String, maxBytes: Int = 1_024) throws {
        let bytes = Array(path.utf8)
        guard !bytes.isEmpty, bytes.count <= maxBytes else {
            throw OwoCtlError.invalidPath(path: path, reason: "path length must be 1..=\(maxBytes) bytes")
        }
        if bytes.contains(where: { $0 == 0 || $0 < 0x20 || $0 == 0x7F }) {
            throw OwoCtlError.invalidPath(path: path, reason: "path contains NUL or control bytes")
        }
        if path.count > 1 && path.hasSuffix("/") {
            throw OwoCtlError.invalidPath(path: path, reason: "trailing slash is disallowed")
        }
        let lower = path.lowercased()
        if lower.hasPrefix("http://") || lower.hasPrefix("https://") || lower.hasPrefix("file://") {
            throw OwoCtlError.invalidPath(path: path, reason: "URL schemes are forbidden")
        }
        for segment in path.split(separator: "/", omittingEmptySubsequences: false) {
            if segment == ".." {
                throw OwoCtlError.invalidPath(path: path, reason: "disallowed '..' path traversal")
            }
        }
    }

    private static func isLowerOrDigit(_ b: UInt8) -> Bool {
        (b >= UInt8(ascii: "a") && b <= UInt8(ascii: "z"))
            || (b >= UInt8(ascii: "0") && b <= UInt8(ascii: "9"))
    }
}

// MARK: - OwoCtlSwift Convenience Extensions

public extension JSONValue {
    static func fromUInt64(_ value: UInt64) -> JSONValue {
        .uint(value)
    }

    var uint64Value: UInt64? {
        uintValue
    }

    static func fromEncodable<T: Encodable>(_ value: T) throws -> [String: JSONValue] {
        let data = try JSONEncoder().encode(value)
        let decoded = try JSONDecoder().decode(JSONValue.self, from: data)
        guard case .object(let map) = decoded else {
            throw OwoCtlError.invalidParams("expected encoded JSON object")
        }
        return map
    }

    func decode<T: Decodable>(_ type: T.Type) throws -> T {
        let data = try encodeUTF8()
        return try JSONDecoder().decode(type, from: data)
    }
}

public extension AbilityManifest {
    /// Validates `AbilityManifest` via `OwoCtlSwift` and enforces the `"\(serviceID)."` command namespace prefix
    /// (allowing canonical `lifecycle.*` and `update.*` control-plane verbs).
    func validate(forServiceID serviceID: String) throws {
        try validate()
        let requiredPrefix = "\(serviceID)."
        for cmd in commands where !cmd.name.hasPrefix(requiredPrefix)
            && !cmd.name.hasPrefix("lifecycle.")
            && !cmd.name.hasPrefix("update.")
        {
            throw OwoCtlError.invalidParams(
                "command '\(cmd.name)' must start with '\(requiredPrefix)', 'lifecycle.', or 'update.' for service '\(serviceID)'"
            )
        }
    }
}

public extension HelloParams {
    static func speakDefault(
        instanceId: String = "speak-\(UUID().uuidString.prefix(8).lowercased())",
        pid: UInt32 = UInt32(max(1, ProcessInfo.processInfo.processIdentifier))
    ) -> HelloParams {
        HelloParams(
            protocolName: PROTOCOL_NAME,
            protocolVersion: .v2_0_0,
            minProtocolVersion: .v2_0_0,
            specVersion: "2.0.0",
            maxFrameBytes: UInt32(MAX_FRAME_BYTES),
            role: .product,
            client: ClientIdentity(
                serviceId: OwoCtlConstants.speakServiceID,
                version: OwoCtlConstants.runtimeVersion,
                pid: pid,
                instanceId: instanceId
            ),
            capabilities: ["commands", "state", "events", "streams"],
            features: [
                FEATURE_INBAND_STREAMS,
                FEATURE_RPC_CANCEL,
                FEATURE_CALLER_IDENTITY,
                OwoCtlConstants.featureScmRights,
            ],
            requiredFeatures: []
        )
    }
}

public extension RegisterParams {
    static func speakDefault(
        abilities: AbilityManifest,
        pid: UInt32 = UInt32(max(1, ProcessInfo.processInfo.processIdentifier))
    ) -> RegisterParams {
        RegisterParams(
            serviceId: OwoCtlConstants.speakServiceID,
            version: OwoCtlConstants.runtimeVersion,
            pid: pid,
            hostId: "local",
            capabilities: ["commands", "state", "events", "streams"],
            abilities: abilities
        )
    }
}

// MARK: - Speak-Specific Control-Plane DTOs (Not Present in OwoCtlSwift)

/// Propagation metadata carried across nested `service.call` invocations (`CHARTER.md` §3, §6).
public struct CallContext: Sendable, Equatable {
    public let callStack: [String]
    public let deadlineUnixMs: UInt64?
    public let idempotencyKey: String?

    public init(callStack: [String] = [], deadlineUnixMs: UInt64? = nil, idempotencyKey: String? = nil) {
        self.callStack = callStack
        self.deadlineUnixMs = deadlineUnixMs
        self.idempotencyKey = idempotencyKey
    }
}

/// Negotiable `stream.open` transport modes matching `owo-ctl/src/stream.rs`.
public enum SpeakStreamTransport: String, Sendable, Equatable, Codable {
    case fd
    case shm
    case inband
}

/// Expected POSIX FD kind verified via `fstat(2)` on `SCM_RIGHTS` receipt.
public enum SpeakStreamFdKind: String, Sendable, Equatable, Codable {
    case socket
    case shm
    case blob
}

/// `stream.open` request parameters (accepting both `owod` `transports`/`purpose` and direct `kind`/`format`).
public struct SpeakStreamOpenParams: Sendable, Equatable {
    public let serviceId: String
    public let purpose: String
    public let format: String
    public let transports: [SpeakStreamTransport]
    public let fdKind: SpeakStreamFdKind?
    public let maxBytes: UInt64?
    public let hostId: String?

    public init(
        serviceId: String = OwoCtlConstants.speakServiceID,
        purpose: String = OwoCtlConstants.rmsShmFormat,
        format: String = OwoCtlConstants.rmsShmFormat,
        transports: [SpeakStreamTransport] = [.shm],
        fdKind: SpeakStreamFdKind? = .shm,
        maxBytes: UInt64? = UInt64(OwoCtlConstants.rmsShmTotalBytes),
        hostId: String? = nil
    ) {
        self.serviceId = serviceId
        self.purpose = purpose
        self.format = format
        self.transports = transports
        self.fdKind = fdKind
        self.maxBytes = maxBytes
        self.hostId = hostId
    }

    public static func parse(from params: [String: JSONValue]) throws -> SpeakStreamOpenParams {
        if params["unix_path"] != nil || params["direct_socket_path"] != nil {
            throw OwoCtlError.invalidParams("legacy side-socket keys (unix_path/direct_socket_path) are forbidden")
        }
        let serviceId = params["service_id"]?.stringValue ?? OwoCtlConstants.speakServiceID
        let format = params["format"]?.stringValue ?? params["purpose"]?.stringValue ?? OwoCtlConstants.rmsShmFormat
        let purpose = params["purpose"]?.stringValue ?? format

        var parsedTransports: [SpeakStreamTransport] = []
        if let rawKind = params["kind"]?.stringValue {
            guard let t = SpeakStreamTransport(rawValue: rawKind) else {
                throw OwoCtlError.invalidParams("unsupported stream kind '\(rawKind)' (allowed: shm)")
            }
            parsedTransports = [t]
        } else if let arr = params["transports"]?.arrayValue {
            for item in arr {
                guard let s = item.stringValue, let t = SpeakStreamTransport(rawValue: s) else {
                    throw OwoCtlError.invalidParams("unsupported stream transport in transports[]")
                }
                if parsedTransports.contains(t) {
                    throw OwoCtlError.invalidParams("duplicate stream transport '\(s)'")
                }
                parsedTransports.append(t)
            }
        } else {
            parsedTransports = [.shm]
        }

        let fdKind: SpeakStreamFdKind?
        if let rawFdKind = params["fd_kind"]?.stringValue {
            guard let parsed = SpeakStreamFdKind(rawValue: rawFdKind) else {
                throw OwoCtlError.invalidParams("unsupported fd_kind '\(rawFdKind)'")
            }
            fdKind = parsed
        } else {
            fdKind = parsedTransports.contains(.shm) ? .shm : nil
        }

        let maxBytes = params["max_bytes"]?.uint64Value
        let hostId = params["host_id"]?.stringValue
        let decoded = SpeakStreamOpenParams(
            serviceId: serviceId,
            purpose: purpose,
            format: format,
            transports: parsedTransports,
            fdKind: fdKind,
            maxBytes: maxBytes,
            hostId: hostId
        )
        try decoded.validate()
        return decoded
    }

    public func validate() throws {
        guard OwoCtlValidators.isValidServiceID(serviceId) else {
            throw OwoCtlError.invalidParams("invalid service_id '\(serviceId)'")
        }
        guard OwoCtlValidators.isValidStateKey(purpose) else {
            throw OwoCtlError.invalidParams("invalid stream purpose '\(purpose)'")
        }
        guard !transports.isEmpty, transports.count <= 3 else {
            throw OwoCtlError.invalidParams("stream.open transports length must be 1..=3")
        }
        try OwoCtlValidators.validateOptionalConcreteHostID(hostId)
        if let maxBytes, maxBytes == 0 || maxBytes > UInt64(RmsShmSlot.maxShmBytes) {
            throw OwoCtlError.invalidParams("stream.open max_bytes \(maxBytes) out of bounds")
        }
    }
}

/// `stream.open` result advertising the `rms.f32x32.v1` 4 KiB `shm` slot.
public struct SpeakStreamOpenResult: Sendable, Equatable, Codable {
    public let streamId: UInt32
    public let transport: SpeakStreamTransport
    public let kind: String
    public let fdKind: SpeakStreamFdKind
    public let format: String
    public let shmBytes: UInt64

    enum CodingKeys: String, CodingKey {
        case streamId = "stream_id"
        case transport
        case kind
        case fdKind = "fd_kind"
        case format
        case shmBytes = "shm_bytes"
    }

    public init(
        streamId: UInt32,
        transport: SpeakStreamTransport = .shm,
        kind: String = "shm",
        fdKind: SpeakStreamFdKind = .shm,
        format: String = OwoCtlConstants.rmsShmFormat,
        shmBytes: UInt64 = UInt64(OwoCtlConstants.rmsShmTotalBytes)
    ) {
        self.streamId = streamId
        self.transport = transport
        self.kind = kind
        self.fdKind = fdKind
        self.format = format
        self.shmBytes = shmBytes
    }
}

// MARK: - Headless Render & Input Parity DTOs (`CHARTER.md` §9)

public struct LayoutRect: Sendable, Equatable, Codable {
    public let id: String
    public let x: Double
    public let y: Double
    public let width: Double
    public let height: Double
    public let kind: String?

    public init(id: String, x: Double, y: Double, width: Double, height: Double, kind: String? = nil) {
        self.id = id
        self.x = x
        self.y = y
        self.width = width
        self.height = height
        self.kind = kind
    }

    public func contains(x px: Double, y py: Double) -> Bool {
        px >= x && px <= (x + width) && py >= y && py <= (y + height)
    }

    public var centerX: Double { x + width / 2.0 }
    public var centerY: Double { y + height / 2.0 }
}

public struct CaptureRequest: Sendable, Equatable, Codable {
    public let surface: String?
    public let outPath: String?
    public let width: UInt32?
    public let height: UInt32?
    public let scale: Double?
    public let includeLayoutRects: Bool
    public let hostId: String?

    enum CodingKeys: String, CodingKey {
        case surface
        case outPath = "out_path"
        case width, height, scale
        case includeLayoutRects = "include_layout_rects"
        case includeLayoutAlias = "include_layout"
        case hostId = "host_id"
    }

    public init(
        surface: String? = "speak",
        outPath: String? = nil,
        width: UInt32? = nil,
        height: UInt32? = nil,
        scale: Double? = nil,
        includeLayoutRects: Bool = false,
        hostId: String? = nil
    ) {
        self.surface = surface
        self.outPath = outPath
        self.width = width
        self.height = height
        self.scale = scale
        self.includeLayoutRects = includeLayoutRects
        self.hostId = hostId
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        surface = try c.decodeIfPresent(String.self, forKey: .surface)
        outPath = try c.decodeIfPresent(String.self, forKey: .outPath)
        width = try c.decodeIfPresent(UInt32.self, forKey: .width)
        height = try c.decodeIfPresent(UInt32.self, forKey: .height)
        scale = try c.decodeIfPresent(Double.self, forKey: .scale)
        let primary = try c.decodeIfPresent(Bool.self, forKey: .includeLayoutRects)
        let alias = try c.decodeIfPresent(Bool.self, forKey: .includeLayoutAlias)
        includeLayoutRects = primary ?? alias ?? false
        hostId = try c.decodeIfPresent(String.self, forKey: .hostId)
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encodeIfPresent(surface, forKey: .surface)
        try c.encodeIfPresent(outPath, forKey: .outPath)
        try c.encodeIfPresent(width, forKey: .width)
        try c.encodeIfPresent(height, forKey: .height)
        try c.encodeIfPresent(scale, forKey: .scale)
        if includeLayoutRects {
            try c.encode(includeLayoutRects, forKey: .includeLayoutRects)
        }
        try c.encodeIfPresent(hostId, forKey: .hostId)
    }

    public func validate(expectedSurface: String? = "speak") throws {
        let allowed: Set<String>? = expectedSurface.map { [$0] }
        try validate(allowedSurfaces: allowed, defaultWidth: 320, defaultHeight: 64)
    }

    public func validate(
        allowedSurfaces: Set<String>?,
        defaultWidth: UInt32 = 320,
        defaultHeight: UInt32 = 64
    ) throws {
        if let surface {
            guard OwoCtlValidators.isValidSurfaceID(surface) else {
                throw OwoCtlError.invalidParams("invalid surface id '\(surface)'")
            }
            if let allowedSurfaces, !allowedSurfaces.contains(surface) {
                let expectedList = allowedSurfaces.sorted().joined(separator: ", ")
                throw OwoCtlError.invalidParams("surface '\(surface)' does not match allowed surfaces [\(expectedList)]")
            }
        }
        if let outPath {
            try OwoCtlValidators.validateSafePath(outPath)
        }
        let resolvedW = width ?? defaultWidth
        let resolvedH = height ?? defaultHeight
        let resolvedScale = scale ?? 2.0
        guard (1...UInt32(OwoCtlConstants.maxCapturePixelDimension)).contains(resolvedW) else {
            throw OwoCtlError.invalidParams("capture width \(resolvedW) outside 1..=\(OwoCtlConstants.maxCapturePixelDimension)")
        }
        guard (1...UInt32(OwoCtlConstants.maxCapturePixelDimension)).contains(resolvedH) else {
            throw OwoCtlError.invalidParams("capture height \(resolvedH) outside 1..=\(OwoCtlConstants.maxCapturePixelDimension)")
        }
        guard resolvedScale.isFinite, resolvedScale > 0.0, resolvedScale <= 8.0 else {
            throw OwoCtlError.invalidParams("capture scale \(resolvedScale) outside (0.0, 8.0]")
        }
        let pixelW = Int((Double(resolvedW) * resolvedScale).rounded())
        let pixelH = Int((Double(resolvedH) * resolvedScale).rounded())
        guard pixelW >= 1, pixelH >= 1,
              pixelW <= OwoCtlConstants.maxCapturePixelDimension,
              pixelH <= OwoCtlConstants.maxCapturePixelDimension,
              pixelW * pixelH <= OwoCtlConstants.maxCaptureTotalPixels
        else {
            throw OwoCtlError.invalidParams("capture pixel dimensions \(pixelW)x\(pixelH) exceed hard memory cap")
        }
        try OwoCtlValidators.validateOptionalConcreteHostID(hostId)
    }
}

public struct CaptureResult: Sendable, Equatable, Codable {
    public let pngPath: String
    public let width: UInt32
    public let height: UInt32
    public let scale: Double
    public let sha256: String
    public let skin: String
    public let displayMode: String
    public let chromeStyle: String?
    public let slotMode: String?
    public let colorScheme: String?
    public let renderMs: UInt64
    public let layoutRects: [LayoutRect]?

    enum CodingKeys: String, CodingKey {
        case pngPath = "png_path"
        case width, height, scale, sha256, skin
        case displayMode = "display_mode"
        case chromeStyle = "chrome_style"
        case slotMode = "slot_mode"
        case colorScheme = "color_scheme"
        case renderMs = "render_ms"
        case layoutRects = "layout_rects"
    }

    public init(
        pngPath: String,
        width: UInt32,
        height: UInt32,
        scale: Double,
        sha256: String,
        skin: String,
        displayMode: String,
        chromeStyle: String? = nil,
        slotMode: String? = nil,
        colorScheme: String? = nil,
        renderMs: UInt64,
        layoutRects: [LayoutRect]?
    ) {
        self.pngPath = pngPath
        self.width = width
        self.height = height
        self.scale = scale
        self.sha256 = sha256
        self.skin = skin
        self.displayMode = displayMode
        self.chromeStyle = chromeStyle
        self.slotMode = slotMode
        self.colorScheme = colorScheme
        self.renderMs = renderMs
        self.layoutRects = layoutRects
    }
}

/// Complete 15-variant in-process GUI/audio/clock input event matching `owo-ctl/src/model.rs`.
public enum SpeakInjectEvent: Sendable, Equatable, Codable {
    case keyDown(key: String, modifiers: [String])
    case keyUp(key: String, modifiers: [String])
    case keyTap(key: String, modifiers: [String], count: UInt8)
    case keyHold(key: String, modifiers: [String], durationMs: UInt64)
    case text(String)
    case pointerClick(x: Double, y: Double, button: String?, count: UInt8, targetId: String?)
    case pointerDown(x: Double, y: Double, button: String?, targetId: String?)
    case pointerMove(x: Double, y: Double)
    case pointerUp(x: Double, y: Double, button: String?)
    case pointerHold(x: Double, y: Double, durationMs: UInt64, button: String?, targetId: String?)
    case scroll(x: Double, y: Double, dx: Double, dy: Double)
    case dropFiles(x: Double, y: Double, paths: [String], targetId: String?)
    case audioFixture(path: String)
    case hardwareKey(keyId: String, pressed: Bool)
    case advanceMs(UInt64)

    enum CodingKeys: String, CodingKey {
        case kind, key, modifiers, count
        case durationMs = "duration_ms"
        case text, x, y, dx, dy, button, paths
        case targetId = "target_id"
        case path
        case keyId = "key_id"
        case pressed, ms
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try c.decode(String.self, forKey: .kind)
        switch kind {
        case "key_down":
            self = .keyDown(
                key: try c.decode(String.self, forKey: .key),
                modifiers: try c.decodeIfPresent([String].self, forKey: .modifiers) ?? []
            )
        case "key_up":
            self = .keyUp(
                key: try c.decode(String.self, forKey: .key),
                modifiers: try c.decodeIfPresent([String].self, forKey: .modifiers) ?? []
            )
        case "key_tap":
            self = .keyTap(
                key: try c.decode(String.self, forKey: .key),
                modifiers: try c.decodeIfPresent([String].self, forKey: .modifiers) ?? [],
                count: try c.decodeIfPresent(UInt8.self, forKey: .count) ?? 1
            )
        case "key_hold":
            self = .keyHold(
                key: try c.decode(String.self, forKey: .key),
                modifiers: try c.decodeIfPresent([String].self, forKey: .modifiers) ?? [],
                durationMs: try c.decode(UInt64.self, forKey: .durationMs)
            )
        case "text":
            self = .text(try c.decode(String.self, forKey: .text))
        case "pointer_click":
            self = .pointerClick(
                x: try c.decodeIfPresent(Double.self, forKey: .x) ?? 0.0,
                y: try c.decodeIfPresent(Double.self, forKey: .y) ?? 0.0,
                button: try c.decodeIfPresent(String.self, forKey: .button),
                count: try c.decodeIfPresent(UInt8.self, forKey: .count) ?? 1,
                targetId: try c.decodeIfPresent(String.self, forKey: .targetId)
            )
        case "pointer_down":
            self = .pointerDown(
                x: try c.decodeIfPresent(Double.self, forKey: .x) ?? 0.0,
                y: try c.decodeIfPresent(Double.self, forKey: .y) ?? 0.0,
                button: try c.decodeIfPresent(String.self, forKey: .button),
                targetId: try c.decodeIfPresent(String.self, forKey: .targetId)
            )
        case "pointer_move":
            self = .pointerMove(
                x: try c.decode(Double.self, forKey: .x),
                y: try c.decode(Double.self, forKey: .y)
            )
        case "pointer_up":
            self = .pointerUp(
                x: try c.decodeIfPresent(Double.self, forKey: .x) ?? 0.0,
                y: try c.decodeIfPresent(Double.self, forKey: .y) ?? 0.0,
                button: try c.decodeIfPresent(String.self, forKey: .button)
            )
        case "pointer_hold":
            self = .pointerHold(
                x: try c.decodeIfPresent(Double.self, forKey: .x) ?? 0.0,
                y: try c.decodeIfPresent(Double.self, forKey: .y) ?? 0.0,
                durationMs: try c.decode(UInt64.self, forKey: .durationMs),
                button: try c.decodeIfPresent(String.self, forKey: .button),
                targetId: try c.decodeIfPresent(String.self, forKey: .targetId)
            )
        case "scroll":
            self = .scroll(
                x: try c.decode(Double.self, forKey: .x),
                y: try c.decode(Double.self, forKey: .y),
                dx: try c.decodeIfPresent(Double.self, forKey: .dx) ?? 0.0,
                dy: try c.decodeIfPresent(Double.self, forKey: .dy) ?? 0.0
            )
        case "drop_files":
            self = .dropFiles(
                x: try c.decodeIfPresent(Double.self, forKey: .x) ?? 0.0,
                y: try c.decodeIfPresent(Double.self, forKey: .y) ?? 0.0,
                paths: try c.decode([String].self, forKey: .paths),
                targetId: try c.decodeIfPresent(String.self, forKey: .targetId)
            )
        case "audio_fixture":
            self = .audioFixture(path: try c.decode(String.self, forKey: .path))
        case "hardware_key":
            self = .hardwareKey(
                keyId: try c.decode(String.self, forKey: .keyId),
                pressed: try c.decode(Bool.self, forKey: .pressed)
            )
        case "advance_ms":
            self = .advanceMs(try c.decode(UInt64.self, forKey: .ms))
        default:
            throw OwoCtlError.invalidParams("unknown inject event kind '\(kind)'")
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .keyDown(let key, let modifiers):
            try c.encode("key_down", forKey: .kind)
            try c.encode(key, forKey: .key)
            if !modifiers.isEmpty { try c.encode(modifiers, forKey: .modifiers) }
        case .keyUp(let key, let modifiers):
            try c.encode("key_up", forKey: .kind)
            try c.encode(key, forKey: .key)
            if !modifiers.isEmpty { try c.encode(modifiers, forKey: .modifiers) }
        case .keyTap(let key, let modifiers, let count):
            try c.encode("key_tap", forKey: .kind)
            try c.encode(key, forKey: .key)
            if !modifiers.isEmpty { try c.encode(modifiers, forKey: .modifiers) }
            try c.encode(count, forKey: .count)
        case .keyHold(let key, let modifiers, let durationMs):
            try c.encode("key_hold", forKey: .kind)
            try c.encode(key, forKey: .key)
            if !modifiers.isEmpty { try c.encode(modifiers, forKey: .modifiers) }
            try c.encode(durationMs, forKey: .durationMs)
        case .text(let value):
            try c.encode("text", forKey: .kind)
            try c.encode(value, forKey: .text)
        case .pointerClick(let x, let y, let button, let count, let targetId):
            try c.encode("pointer_click", forKey: .kind)
            try c.encode(x, forKey: .x)
            try c.encode(y, forKey: .y)
            try c.encodeIfPresent(button, forKey: .button)
            try c.encode(count, forKey: .count)
            try c.encodeIfPresent(targetId, forKey: .targetId)
        case .pointerDown(let x, let y, let button, let targetId):
            try c.encode("pointer_down", forKey: .kind)
            try c.encode(x, forKey: .x)
            try c.encode(y, forKey: .y)
            try c.encodeIfPresent(button, forKey: .button)
            try c.encodeIfPresent(targetId, forKey: .targetId)
        case .pointerMove(let x, let y):
            try c.encode("pointer_move", forKey: .kind)
            try c.encode(x, forKey: .x)
            try c.encode(y, forKey: .y)
        case .pointerUp(let x, let y, let button):
            try c.encode("pointer_up", forKey: .kind)
            try c.encode(x, forKey: .x)
            try c.encode(y, forKey: .y)
            try c.encodeIfPresent(button, forKey: .button)
        case .pointerHold(let x, let y, let durationMs, let button, let targetId):
            try c.encode("pointer_hold", forKey: .kind)
            try c.encode(x, forKey: .x)
            try c.encode(y, forKey: .y)
            try c.encode(durationMs, forKey: .durationMs)
            try c.encodeIfPresent(button, forKey: .button)
            try c.encodeIfPresent(targetId, forKey: .targetId)
        case .scroll(let x, let y, let dx, let dy):
            try c.encode("scroll", forKey: .kind)
            try c.encode(x, forKey: .x)
            try c.encode(y, forKey: .y)
            try c.encode(dx, forKey: .dx)
            try c.encode(dy, forKey: .dy)
        case .dropFiles(let x, let y, let paths, let targetId):
            try c.encode("drop_files", forKey: .kind)
            try c.encode(x, forKey: .x)
            try c.encode(y, forKey: .y)
            try c.encode(paths, forKey: .paths)
            try c.encodeIfPresent(targetId, forKey: .targetId)
        case .audioFixture(let path):
            try c.encode("audio_fixture", forKey: .kind)
            try c.encode(path, forKey: .path)
        case .hardwareKey(let keyId, let pressed):
            try c.encode("hardware_key", forKey: .kind)
            try c.encode(keyId, forKey: .keyId)
            try c.encode(pressed, forKey: .pressed)
        case .advanceMs(let ms):
            try c.encode("advance_ms", forKey: .kind)
            try c.encode(ms, forKey: .ms)
        }
    }

    public func validate() throws {
        switch self {
        case .keyDown(let key, let mods), .keyUp(let key, let mods):
            try validateKey(key, modifiers: mods)
        case .keyTap(let key, let mods, let count):
            try validateKey(key, modifiers: mods)
            guard (1...16).contains(count) else {
                throw OwoCtlError.invalidParams("key_tap count must be 1..=16")
            }
        case .keyHold(let key, let mods, let durationMs):
            try validateKey(key, modifiers: mods)
            guard (1...60_000).contains(durationMs) else {
                throw OwoCtlError.invalidParams("key_hold duration_ms must be 1..=60000")
            }
        case .text(let value):
            guard !value.isEmpty, value.utf8.count <= 4_096 else {
                throw OwoCtlError.invalidParams("text length must be 1..=4096 bytes")
            }
        case .pointerClick(let x, let y, let button, let count, let targetId):
            try validateCoords(x: x, y: y)
            try validateButton(button)
            try validateTargetID(targetId)
            guard (1...4).contains(count) else {
                throw OwoCtlError.invalidParams("pointer_click count must be 1..=4")
            }
        case .pointerDown(let x, let y, let button, let targetId):
            try validateCoords(x: x, y: y)
            try validateButton(button)
            try validateTargetID(targetId)
        case .pointerMove(let x, let y):
            try validateCoords(x: x, y: y)
        case .pointerUp(let x, let y, let button):
            try validateCoords(x: x, y: y)
            try validateButton(button)
        case .pointerHold(let x, let y, let durationMs, let button, let targetId):
            try validateCoords(x: x, y: y)
            try validateButton(button)
            try validateTargetID(targetId)
            guard (1...60_000).contains(durationMs) else {
                throw OwoCtlError.invalidParams("pointer_hold duration_ms must be 1..=60000")
            }
        case .scroll(let x, let y, let dx, let dy):
            try validateCoords(x: x, y: y)
            guard dx.isFinite, dy.isFinite else {
                throw OwoCtlError.invalidParams("scroll deltas must be finite")
            }
        case .dropFiles(let x, let y, let paths, let targetId):
            try validateCoords(x: x, y: y)
            try validateTargetID(targetId)
            guard (1...32).contains(paths.count) else {
                throw OwoCtlError.invalidParams("drop_files paths must be 1..=32")
            }
            for p in paths { try OwoCtlValidators.validateSafePath(p) }
        case .audioFixture(let path):
            try OwoCtlValidators.validateSafePath(path)
        case .hardwareKey(let keyId, _):
            guard OwoCtlValidators.isValidStateKey(keyId) else {
                throw OwoCtlError.invalidParams("invalid hardware key_id '\(keyId)'")
            }
        case .advanceMs(let ms):
            guard (1...3_600_000).contains(ms) else {
                throw OwoCtlError.invalidParams("advance_ms must be 1..=3600000")
            }
        }
    }

    private func validateKey(_ key: String, modifiers: [String]) throws {
        try OwoCtlValidators.validatePrintableField(key, field: "inject.key", maxLen: 64)
        guard modifiers.count <= 8 else {
            throw OwoCtlError.invalidParams("inject.modifiers count exceeds 8")
        }
        for mod in modifiers {
            try OwoCtlValidators.validatePrintableField(mod, field: "inject.modifier", maxLen: 32)
        }
    }

    private func validateCoords(x: Double, y: Double) throws {
        guard x.isFinite, y.isFinite, x >= 0.0, y >= 0.0 else {
            throw OwoCtlError.invalidParams("pointer coordinates must be finite and >= 0")
        }
    }

    private func validateButton(_ button: String?) throws {
        guard let button else { return }
        guard button == "left" || button == "right" || button == "middle" else {
            throw OwoCtlError.invalidParams("unsupported pointer button '\(button)'")
        }
    }

    private func validateTargetID(_ targetId: String?) throws {
        if let targetId {
            try OwoCtlValidators.validatePrintableField(targetId, field: "target_id", maxLen: 128)
        }
    }
}

public struct SpeakInjectBatchParams: Sendable, Equatable, Codable {
    public let surface: String?
    public let events: [SpeakInjectEvent]

    public init(surface: String? = "speak", events: [SpeakInjectEvent]) {
        self.surface = surface
        self.events = events
    }

    public func validate(expectedSurface: String? = "speak") throws {
        if let surface {
            guard OwoCtlValidators.isValidSurfaceID(surface) else {
                throw OwoCtlError.invalidParams("invalid surface id '\(surface)'")
            }
            if let expectedSurface, surface != expectedSurface {
                throw OwoCtlError.invalidParams("surface '\(surface)' does not match '\(expectedSurface)'")
            }
        }
        guard (1...256).contains(events.count) else {
            throw OwoCtlError.invalidParams("inject events count must be 1..=256")
        }
        for ev in events {
            try ev.validate()
        }
    }
}

/// Single `config.set` key/value entry for `speak.*` settings sync.
public struct SpeakConfigEntry: Sendable, Equatable {
    public let key: String
    public let value: JSONValue

    public init(key: String, value: JSONValue) {
        self.key = key
        self.value = value
    }
}

/// Deterministic plan produced when reconciling standalone `lkg-config.json` edits against `owod` `config.get`.
public struct StandaloneReconciliationPlan: Sendable, Equatable {
    public let entriesToSeed: [SpeakConfigEntry]
    public let mergedConfig: SpeakRuntimeConfig

    public init(entriesToSeed: [SpeakConfigEntry], mergedConfig: SpeakRuntimeConfig) {
        self.entriesToSeed = entriesToSeed
        self.mergedConfig = mergedConfig
    }
}

/// Runtime product configuration hydrated from `owod` `config.get` (`owo-component.json:35-75`)
/// and persisted atomically (`0600`) to `~/.owo/products/speak/lkg-config.json` for standalone fallback.
public struct SpeakRuntimeConfig: Sendable, Equatable, Codable {
    public static let minOverlayTTLMs: UInt64 = 1_000
    public static let maxOverlayTTLMs: UInt64 = OwoCtlConstants.maxOverlayTTLMs
    public static let defaultDisplayBiome = BiomeCatalog.defaultBiomeID
    public static let defaultDisplayColorScheme = BiomeCatalog.defaultColorSchemeID
    public static let defaultPixelBiome = "ancient-temple"
    public static let defaultDisplayPalette = BiomeCatalog.defaultColorSchemeID
    public static let defaultPanelPosition = "bottom"
    public static let defaultAutoPaste = true
    public static let defaultLanguage = "en-US"
    public static let defaultCameraOverlay = false
    public static let defaultNormalizeContractions = false
    public static let defaultFilterDisfluencies = false
    public static let canonicalMinimalBiomes: [String] = BiomeCatalog.canonicalMinimalIDs
    public static let canonicalColorSchemes: [String] = BiomeCatalog.canonicalColorSchemeIDs
    public static let canonicalBiomes: [String] = BiomeCatalog.canonicalIDs
    public static let supportedMinimalBiomes: Set<String> = BiomeCatalog.canonicalMinimalIDSet
        .union(BiomeCatalog.canonicalColorSchemeIDSet)
    public static let supportedPixelBiomes: Set<String> = BiomeCatalog.canonicalPixelIDSet
    public static let supportedBiomes: Set<String> = supportedMinimalBiomes
        .union(BiomeCatalog.canonicalPixelIDSet)
    public static let supportedPalettes: Set<String> = supportedMinimalBiomes
        .union([BiomeCatalog.customColorSchemeID])
    public static let defaultConfig = SpeakRuntimeConfig(catalog: .shared)

    /// Loads the active biome catalog (Biome #1 `minimal` with 5 color schemes + 10 pixel biomes + custom user packs under `$OWO_HOME/packs/biomes/` and `$OWO_HOME/global/palettes/`).
    public static func currentCatalog(
        owoHome: URL? = nil,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> BiomeCatalog {
        BiomeCatalog.load(owoHome: owoHome, environment: environment)
    }

    private static func resolveCatalogForLookup(_ raw: String, explicit: BiomeCatalog?) -> BiomeCatalog {
        if let explicit { return explicit }
        if BiomeCatalog.canonicalDescriptor(for: raw) != nil {
            return BiomeCatalog.shared
        }
        return BiomeCatalog.load()
    }

    public static func isSupportedBiome(
        _ raw: String,
        catalog: BiomeCatalog? = nil
    ) -> Bool {
        resolveCatalogForLookup(raw, explicit: catalog).contains(raw)
    }

    public static func isMinimalBiome(
        _ raw: String,
        catalog: BiomeCatalog? = nil
    ) -> Bool {
        resolveCatalogForLookup(raw, explicit: catalog).isMinimal(raw)
    }

    public static func isPixelBiome(
        _ raw: String,
        catalog: BiomeCatalog? = nil
    ) -> Bool {
        resolveCatalogForLookup(raw, explicit: catalog).isPixel(raw)
    }

    /// Maps any canonical or installed custom `BiomePack` slug to its pill chrome slug
    /// (`"native-minimal"` or `"pixel-biome"`).
    public static func skinSlug(
        forBiome raw: String,
        catalog: BiomeCatalog? = nil
    ) -> String {
        resolveCatalogForLookup(raw, explicit: catalog).skinSlug(for: raw)
    }

    /// Human-readable title for a canonical or installed custom `BiomePack` slug (used in Studio Settings).
    public static func displayName(
        forBiome raw: String,
        catalog: BiomeCatalog? = nil
    ) -> String {
        resolveCatalogForLookup(raw, explicit: catalog).displayName(for: raw)
    }

    private static let knownSpeakKeys: [(dotted: String, short: String)] = [
        ("speak.position", "position"),
        ("speak.encrypt", "encrypt"),
        ("speak.compute_units", "compute_units"),
        ("speak.overlay_ttl_ms", "overlay_ttl_ms"),
        ("speak.native_minimal_only", "native_minimal_only"),
        ("speak.auto_paste", "auto_paste"),
        ("speak.language", "language"),
        ("speak.camera_overlay", "camera_overlay"),
        ("speak.normalize_contractions", "normalize_contractions"),
        ("speak.filter_disfluencies", "filter_disfluencies"),
    ]

    /// Legacy `speak.skin` value parsed for backward-compatible LKG decoding and stale-override auto-healing; never overrides `display.biome`.
    public let skinOverride: String?
    public let displayBiome: String
    public let displayColorScheme: String
    public let displayCustomPalette: [String: JSONValue]?
    public let displayPalette: String
    public let reduceMotion: Bool
    public let encrypt: Bool
    public let computeUnits: String
    public let overlayTTLMs: UInt64
    public let nativeMinimalOnly: Bool
    public let panelPosition: String
    public let autoPaste: Bool
    public let language: String
    public let cameraOverlay: Bool
    /// Opt-in spoken contraction normalization (`wanna` -> `want to`, `gonna` -> `going to`); defaults to `false`.
    public let normalizeContractions: Bool
    /// Opt-in deterministic disfluency filtering (fillers, immediate stutters, simple restarts); defaults to `false`.
    public let filterDisfluencies: Bool
    public let standaloneDirtyKeys: [String]
    private let resolvedSkinSlug: String

    /// Derived post-processing configuration passed to `TranscriptPostProcessor.process`.
    public var postProcessorConfig: TranscriptPostProcessorConfig {
        TranscriptPostProcessorConfig(
            normalizeContractions: normalizeContractions,
            filterDisfluencies: filterDisfluencies
        )
    }

    /// Resolved skin slug before `NATIVE_MINIMAL_ONLY` enforcement, derived strictly from unified global `display.biome`.
    public var skin: String {
        resolvedSkinSlug
    }

    enum CodingKeys: String, CodingKey {
        case skin = "speak.skin"
        case displayBiome = "display.biome"
        case displayColorScheme = "display.color_scheme"
        case displayCustomPalette = "display.custom_palette"
        case displayPalette = "display.palette"
        case reduceMotion = "display.reduce_motion"
        case accessibilityReduceMotion = "accessibility.reduce_motion"
        case encrypt = "speak.encrypt"
        case computeUnits = "speak.compute_units"
        case overlayTTLMs = "speak.overlay_ttl_ms"
        case nativeMinimalOnly = "speak.native_minimal_only"
        case panelPosition = "speak.position"
        case autoPaste = "speak.auto_paste"
        case language = "speak.language"
        case cameraOverlay = "speak.camera_overlay"
        case normalizeContractions = "speak.normalize_contractions"
        case filterDisfluencies = "speak.filter_disfluencies"
        case standaloneDirtyKeys = "standalone_dirty_keys"
    }

    public init(
        skinOverride: String? = nil,
        displayBiome: String = SpeakRuntimeConfig.defaultDisplayBiome,
        displayColorScheme: String? = nil,
        displayCustomPalette: [String: JSONValue]? = nil,
        displayPalette: String = SpeakRuntimeConfig.defaultDisplayPalette,
        reduceMotion: Bool = false,
        encrypt: Bool = false,
        computeUnits: String = CoreMLANEASREngine.ComputeMode.cpuAndNeuralEngine.rawValue,
        overlayTTLMs: UInt64 = OwoCtlConstants.defaultOverlayTTLMs,
        nativeMinimalOnly: Bool = false,
        panelPosition: String = SpeakRuntimeConfig.defaultPanelPosition,
        autoPaste: Bool = SpeakRuntimeConfig.defaultAutoPaste,
        language: String = SpeakRuntimeConfig.defaultLanguage,
        cameraOverlay: Bool = SpeakRuntimeConfig.defaultCameraOverlay,
        normalizeContractions: Bool = SpeakRuntimeConfig.defaultNormalizeContractions,
        filterDisfluencies: Bool = SpeakRuntimeConfig.defaultFilterDisfluencies,
        standaloneDirtyKeys: [String] = [],
        catalog: BiomeCatalog? = nil
    ) {
        let activeCatalog = Self.resolveCatalogForLookup(displayBiome, explicit: catalog)
        self.skinOverride = Self.normalizeSkinOverride(skinOverride)
        let resolvedBiome = Self.normalizeBiome(displayBiome, catalog: activeCatalog)
        self.displayBiome = resolvedBiome
        let effectiveScheme: String
        if let explicitScheme = displayColorScheme?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(),
           !explicitScheme.isEmpty,
           BiomeCatalog.isValidColorSchemeSlug(explicitScheme)
        {
            effectiveScheme = explicitScheme
        } else if resolvedBiome != BiomeCatalog.defaultBiomeID,
                  let inferred = BiomeCatalog.resolveLegacyMinimalAlias(resolvedBiome)
        {
            effectiveScheme = inferred
        } else {
            effectiveScheme = Self.normalizePalette(displayPalette, catalog: activeCatalog)
        }
        self.displayColorScheme = effectiveScheme
        self.displayCustomPalette = displayCustomPalette
        self.resolvedSkinSlug = activeCatalog.skinSlug(for: resolvedBiome)
        let paletteCatalog = activeCatalog.isMinimal(resolvedBiome)
            ? activeCatalog
            : Self.resolveCatalogForLookup(displayPalette, explicit: catalog)
        self.displayPalette = activeCatalog.isMinimal(resolvedBiome)
            ? (resolvedBiome == BiomeCatalog.defaultBiomeID ? effectiveScheme : resolvedBiome)
            : Self.normalizePalette(displayPalette, catalog: paletteCatalog)
        self.reduceMotion = reduceMotion
        self.encrypt = encrypt
        self.computeUnits = Self.normalizeComputeUnits(computeUnits)
        self.overlayTTLMs = Self.clampOverlayTTL(overlayTTLMs)
        self.nativeMinimalOnly = nativeMinimalOnly
        self.panelPosition = Self.normalizePanelPosition(panelPosition)
        self.autoPaste = autoPaste
        self.language = Self.normalizeLanguage(language)
        self.cameraOverlay = cameraOverlay
        self.normalizeContractions = normalizeContractions
        self.filterDisfluencies = filterDisfluencies
        self.standaloneDirtyKeys = Self.normalizeDirtyKeys(standaloneDirtyKeys)
    }

    private init(
        skinOverride: String?,
        validatedDisplayBiome: String,
        validatedDisplayColorScheme: String,
        validatedDisplayCustomPalette: [String: JSONValue]?,
        validatedSkinSlug: String,
        validatedDisplayPalette: String,
        reduceMotion: Bool,
        encrypt: Bool,
        computeUnits: String,
        overlayTTLMs: UInt64,
        nativeMinimalOnly: Bool,
        panelPosition: String,
        autoPaste: Bool,
        language: String,
        cameraOverlay: Bool,
        normalizeContractions: Bool,
        filterDisfluencies: Bool,
        standaloneDirtyKeys: [String]
    ) {
        self.skinOverride = Self.normalizeSkinOverride(skinOverride)
        self.displayBiome = validatedDisplayBiome
        self.displayColorScheme = validatedDisplayColorScheme
        self.displayCustomPalette = validatedDisplayCustomPalette
        self.resolvedSkinSlug = validatedSkinSlug
        self.displayPalette = validatedDisplayPalette
        self.reduceMotion = reduceMotion
        self.encrypt = encrypt
        self.computeUnits = Self.normalizeComputeUnits(computeUnits)
        self.overlayTTLMs = Self.clampOverlayTTL(overlayTTLMs)
        self.nativeMinimalOnly = nativeMinimalOnly
        self.panelPosition = Self.normalizePanelPosition(panelPosition)
        self.autoPaste = autoPaste
        self.language = Self.normalizeLanguage(language)
        self.cameraOverlay = cameraOverlay
        self.normalizeContractions = normalizeContractions
        self.filterDisfluencies = filterDisfluencies
        self.standaloneDirtyKeys = Self.normalizeDirtyKeys(standaloneDirtyKeys)
    }

    /// Source-compatible convenience initializer mapping `skin` onto a default `displayBiome`.
    public init(
        skin: String,
        encrypt: Bool = false,
        computeUnits: String = CoreMLANEASREngine.ComputeMode.cpuAndNeuralEngine.rawValue,
        overlayTTLMs: UInt64 = OwoCtlConstants.defaultOverlayTTLMs,
        nativeMinimalOnly: Bool = false,
        panelPosition: String = SpeakRuntimeConfig.defaultPanelPosition,
        autoPaste: Bool = SpeakRuntimeConfig.defaultAutoPaste,
        language: String = SpeakRuntimeConfig.defaultLanguage,
        cameraOverlay: Bool = SpeakRuntimeConfig.defaultCameraOverlay,
        normalizeContractions: Bool = SpeakRuntimeConfig.defaultNormalizeContractions,
        filterDisfluencies: Bool = SpeakRuntimeConfig.defaultFilterDisfluencies,
        standaloneDirtyKeys: [String] = []
    ) {
        let lower = skin.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let derivedBiome: String
        if Self.isSupportedBiome(lower) {
            derivedBiome = lower
        } else if lower == "pixel-biome" {
            derivedBiome = Self.defaultPixelBiome
        } else {
            derivedBiome = Self.defaultDisplayBiome
        }
        self.init(
            skinOverride: nil,
            displayBiome: derivedBiome,
            displayPalette: Self.defaultDisplayPalette,
            reduceMotion: false,
            encrypt: encrypt,
            computeUnits: computeUnits,
            overlayTTLMs: overlayTTLMs,
            nativeMinimalOnly: nativeMinimalOnly,
            panelPosition: panelPosition,
            autoPaste: autoPaste,
            language: language,
            cameraOverlay: cameraOverlay,
            normalizeContractions: normalizeContractions,
            filterDisfluencies: filterDisfluencies,
            standaloneDirtyKeys: standaloneDirtyKeys
        )
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let rawSkin = try c.decodeIfPresent(String.self, forKey: .skin)
        let rawBiome = try c.decodeIfPresent(String.self, forKey: .displayBiome)
        let rawColorScheme = try c.decodeIfPresent(String.self, forKey: .displayColorScheme)
        let rawCustomPalette = try c.decodeIfPresent([String: JSONValue].self, forKey: .displayCustomPalette)
        let rawPalette = try c.decodeIfPresent(String.self, forKey: .displayPalette)
        let resolvedBiome = Self.resolveBiomeWithLegacyFallback(
            explicitBiome: rawBiome,
            legacyPalette: rawPalette,
            fallback: Self.defaultDisplayBiome
        )
        let rawReduceMotion = try c.decodeIfPresent(Bool.self, forKey: .reduceMotion)
            ?? (try c.decodeIfPresent(Bool.self, forKey: .accessibilityReduceMotion))
            ?? false
        let rawEncrypt = try c.decodeIfPresent(Bool.self, forKey: .encrypt) ?? false
        let rawUnits = try c.decodeIfPresent(String.self, forKey: .computeUnits)
            ?? CoreMLANEASREngine.ComputeMode.cpuAndNeuralEngine.rawValue
        let rawTTL = try c.decodeIfPresent(UInt64.self, forKey: .overlayTTLMs) ?? OwoCtlConstants.defaultOverlayTTLMs
        let rawMinimal = try c.decodeIfPresent(Bool.self, forKey: .nativeMinimalOnly) ?? false
        let rawPosition = try c.decodeIfPresent(String.self, forKey: .panelPosition) ?? Self.defaultPanelPosition
        let rawAutoPaste = try c.decodeIfPresent(Bool.self, forKey: .autoPaste) ?? Self.defaultAutoPaste
        let rawLanguage = try c.decodeIfPresent(String.self, forKey: .language) ?? Self.defaultLanguage
        let rawCameraOverlay = try c.decodeIfPresent(Bool.self, forKey: .cameraOverlay) ?? Self.defaultCameraOverlay
        let rawNormalizeContractions = try c.decodeIfPresent(Bool.self, forKey: .normalizeContractions)
            ?? Self.defaultNormalizeContractions
        let rawFilterDisfluencies = try c.decodeIfPresent(Bool.self, forKey: .filterDisfluencies)
            ?? Self.defaultFilterDisfluencies
        let rawDirty = try c.decodeIfPresent([String].self, forKey: .standaloneDirtyKeys) ?? []
        self.init(
            skinOverride: rawSkin,
            displayBiome: resolvedBiome,
            displayColorScheme: rawColorScheme,
            displayCustomPalette: rawCustomPalette,
            displayPalette: rawPalette ?? Self.defaultDisplayPalette,
            reduceMotion: rawReduceMotion,
            encrypt: rawEncrypt,
            computeUnits: rawUnits,
            overlayTTLMs: rawTTL,
            nativeMinimalOnly: rawMinimal,
            panelPosition: rawPosition,
            autoPaste: rawAutoPaste,
            language: rawLanguage,
            cameraOverlay: rawCameraOverlay,
            normalizeContractions: rawNormalizeContractions,
            filterDisfluencies: rawFilterDisfluencies,
            standaloneDirtyKeys: rawDirty
        )
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encodeIfPresent(skinOverride, forKey: .skin)
        try c.encode(displayBiome, forKey: .displayBiome)
        try c.encode(displayColorScheme, forKey: .displayColorScheme)
        try c.encodeIfPresent(displayCustomPalette, forKey: .displayCustomPalette)
        try c.encode(displayPalette, forKey: .displayPalette)
        try c.encode(reduceMotion, forKey: .reduceMotion)
        try c.encode(encrypt, forKey: .encrypt)
        try c.encode(computeUnits, forKey: .computeUnits)
        try c.encode(overlayTTLMs, forKey: .overlayTTLMs)
        try c.encode(nativeMinimalOnly, forKey: .nativeMinimalOnly)
        try c.encode(panelPosition, forKey: .panelPosition)
        try c.encode(autoPaste, forKey: .autoPaste)
        try c.encode(language, forKey: .language)
        try c.encode(cameraOverlay, forKey: .cameraOverlay)
        try c.encode(normalizeContractions, forKey: .normalizeContractions)
        try c.encode(filterDisfluencies, forKey: .filterDisfluencies)
        if !standaloneDirtyKeys.isEmpty {
            try c.encode(standaloneDirtyKeys, forKey: .standaloneDirtyKeys)
        }
    }

    public var computeMode: CoreMLANEASREngine.ComputeMode {
        CoreMLANEASREngine.ComputeMode(rawValue: computeUnits) ?? .cpuAndNeuralEngine
    }

    /// Parses `owod` `config.get` responses supporting wrapped `{"config": {...}}` and flat/nested `speak.*` + `display.*` maps.
    public static func parse(
        fromConfigResult result: [String: JSONValue],
        defaults: SpeakRuntimeConfig = .defaultConfig,
        catalog: BiomeCatalog = BiomeCatalog.load()
    ) -> SpeakRuntimeConfig {
        let root = result["config"]?.objectValue ?? result
        let nestedSpeak = root["speak"]?.objectValue
        let nestedDisplay = root["display"]?.objectValue
        let nestedAccessibility = root["accessibility"]?.objectValue

        func lookupSpeak(_ dottedKey: String, shortKey: String) -> JSONValue? {
            if let flat = root[dottedKey] { return flat }
            return nestedSpeak?[shortKey]
        }

        func lookupDisplay(_ dottedKey: String, shortKey: String) -> JSONValue? {
            if let flat = root[dottedKey] { return flat }
            return nestedDisplay?[shortKey]
        }

        let rawSkinOverride = lookupSpeak("speak.skin", shortKey: "skin")?.stringValue
        let skinOverride = rawSkinOverride != nil ? normalizeSkinOverride(rawSkinOverride) : defaults.skinOverride
        let rawDisplayBiome = lookupDisplay("display.biome", shortKey: "biome")?.stringValue
        let rawDisplayColorScheme = lookupDisplay("display.color_scheme", shortKey: "color_scheme")?.stringValue
        let rawDisplayCustomPalette = lookupDisplay("display.custom_palette", shortKey: "custom_palette")?.objectValue
        let rawDisplayPalette = lookupDisplay("display.palette", shortKey: "palette")?.stringValue
        let trimmedExplicitBiome = rawDisplayBiome?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let explicitBiomeInvalid = trimmedExplicitBiome != nil && !catalog.contains(trimmedExplicitBiome)
        let displayBiome = resolveBiomeWithLegacyFallback(
            explicitBiome: rawDisplayBiome,
            legacyPalette: rawDisplayPalette,
            fallback: defaults.displayBiome,
            catalog: catalog
        )
        let effectiveDisplayPalette = explicitBiomeInvalid
            ? Self.defaultDisplayPalette
            : (rawDisplayPalette ?? defaults.displayPalette)
        let isAuthoritativeConfigSnapshot = result["config"]?.objectValue != nil
        let effectiveDisplayColorScheme: String?
        if let rawDisplayColorScheme {
            effectiveDisplayColorScheme = rawDisplayColorScheme
        } else if explicitBiomeInvalid {
            effectiveDisplayColorScheme = Self.defaultDisplayColorScheme
        } else if isAuthoritativeConfigSnapshot {
            effectiveDisplayColorScheme = (rawDisplayBiome == nil)
                ? Self.defaultDisplayColorScheme
                : nil
        } else {
            effectiveDisplayColorScheme = (rawDisplayBiome == nil) ? defaults.displayColorScheme : nil
        }
        let rawCustomEntry = lookupDisplay("display.custom_palette", shortKey: "custom_palette")
        let effectiveCustomPalette: [String: JSONValue]?
        if let rawDisplayCustomPalette {
            effectiveCustomPalette = rawDisplayCustomPalette
        } else if rawCustomEntry == .null || isAuthoritativeConfigSnapshot {
            effectiveCustomPalette = nil
        } else {
            effectiveCustomPalette = defaults.displayCustomPalette
        }
        let reduceMotion = lookupDisplay("display.reduce_motion", shortKey: "reduce_motion")?.boolValue
            ?? root["accessibility.reduce_motion"]?.boolValue
            ?? nestedAccessibility?["reduce_motion"]?.boolValue
            ?? defaults.reduceMotion
        let encrypt = lookupSpeak("speak.encrypt", shortKey: "encrypt")?.boolValue ?? defaults.encrypt
        let computeUnits = lookupSpeak("speak.compute_units", shortKey: "compute_units")?.stringValue ?? defaults.computeUnits
        let overlayTTL = lookupSpeak("speak.overlay_ttl_ms", shortKey: "overlay_ttl_ms")?.uint64Value ?? defaults.overlayTTLMs
        let nativeMinimalOnly = lookupSpeak("speak.native_minimal_only", shortKey: "native_minimal_only")?.boolValue
            ?? defaults.nativeMinimalOnly
        let panelPosition = lookupSpeak("speak.position", shortKey: "position")?.stringValue
            ?? defaults.panelPosition
        let autoPaste = lookupSpeak("speak.auto_paste", shortKey: "auto_paste")?.boolValue
            ?? defaults.autoPaste
        let language = lookupSpeak("speak.language", shortKey: "language")?.stringValue
            ?? defaults.language
        let cameraOverlay = lookupSpeak("speak.camera_overlay", shortKey: "camera_overlay")?.boolValue
            ?? defaults.cameraOverlay
        let normalizeContractions = lookupSpeak("speak.normalize_contractions", shortKey: "normalize_contractions")?.boolValue
            ?? defaults.normalizeContractions
        let filterDisfluencies = lookupSpeak("speak.filter_disfluencies", shortKey: "filter_disfluencies")?.boolValue
            ?? defaults.filterDisfluencies

        return SpeakRuntimeConfig(
            skinOverride: skinOverride,
            displayBiome: displayBiome,
            displayColorScheme: effectiveDisplayColorScheme,
            displayCustomPalette: effectiveCustomPalette,
            displayPalette: effectiveDisplayPalette,
            reduceMotion: reduceMotion,
            encrypt: encrypt,
            computeUnits: computeUnits,
            overlayTTLMs: overlayTTL,
            nativeMinimalOnly: nativeMinimalOnly,
            panelPosition: panelPosition,
            autoPaste: autoPaste,
            language: language,
            cameraOverlay: cameraOverlay,
            normalizeContractions: normalizeContractions,
            filterDisfluencies: filterDisfluencies,
            catalog: catalog
        )
    }

    /// Returns the set of known `speak.*` keys explicitly present (non-null) in a raw `owod` `config.get` payload.
    public static func explicitSpeakKeys(inConfigResult result: [String: JSONValue]) -> Set<String> {
        let root = result["config"]?.objectValue ?? result
        let nestedSpeak = root["speak"]?.objectValue
        var present = Set<String>()
        for (dotted, short) in knownSpeakKeys {
            let val = root[dotted] ?? nestedSpeak?[short]
            if let val, val != .null {
                present.insert(dotted)
            }
        }
        return present
    }

    /// Returns the current wire `JSONValue` for a supported `speak.*` setting key.
    public func jsonValue(forSpeakKey key: String) -> JSONValue? {
        switch key {
        case "speak.skin": return .string(skinOverride ?? "auto")
        case "speak.position": return .string(panelPosition)
        case "speak.encrypt": return .bool(encrypt)
        case "speak.compute_units": return .string(computeUnits)
        case "speak.overlay_ttl_ms": return .uint(overlayTTLMs)
        case "speak.native_minimal_only": return .bool(nativeMinimalOnly)
        case "speak.auto_paste": return .bool(autoPaste)
        case "speak.language": return .string(language)
        case "speak.camera_overlay": return .bool(cameraOverlay)
        case "speak.normalize_contractions": return .bool(normalizeContractions)
        case "speak.filter_disfluencies": return .bool(filterDisfluencies)
        default: return nil
        }
    }

    /// Returns a validated copy with one `speak.*` setting updated, refusing `display.*` and unknown keys fail-closed.
    public func updatingSpeakSetting(
        key: String,
        value: JSONValue,
        markStandaloneDirty: Bool
    ) throws -> SpeakRuntimeConfig {
        guard key.hasPrefix("speak.") else {
            throw OwoCtlError.invalidParams("role=product can only write speak.* settings; refused '\(key)'")
        }

        var nextSkin = skinOverride
        var nextEncrypt = encrypt
        var nextComputeUnits = computeUnits
        var nextOverlayTTL = overlayTTLMs
        var nextNativeMinimalOnly = nativeMinimalOnly
        var nextPanelPosition = panelPosition
        var nextAutoPaste = autoPaste
        var nextLanguage = language
        var nextCameraOverlay = cameraOverlay
        var nextNormalizeContractions = normalizeContractions
        var nextFilterDisfluencies = filterDisfluencies

        switch key {
        case "speak.skin":
            guard let raw = value.stringValue else {
                throw OwoCtlError.invalidParams("speak.skin requires a string value")
            }
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            guard trimmed == "auto" || trimmed.isEmpty else {
                throw OwoCtlError.invalidParams("speak.skin override '\(raw)' is disabled; update global display.biome instead")
            }
            nextSkin = nil
        case "speak.position":
            guard let raw = value.stringValue else {
                throw OwoCtlError.invalidParams("speak.position requires a string value")
            }
            let lower = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            guard lower == "bottom" || lower == "top" else {
                throw OwoCtlError.invalidParams("unsupported speak.position '\(raw)'")
            }
            nextPanelPosition = lower
        case "speak.encrypt":
            guard let b = value.boolValue else {
                throw OwoCtlError.invalidParams("speak.encrypt requires a boolean value")
            }
            nextEncrypt = b
        case "speak.compute_units":
            guard let raw = value.stringValue, CoreMLANEASREngine.ComputeMode(rawValue: raw) != nil else {
                throw OwoCtlError.invalidParams("speak.compute_units requires 'cpuAndNeuralEngine' or 'cpuAndGPU'")
            }
            nextComputeUnits = raw
        case "speak.overlay_ttl_ms":
            guard let ttl = value.uint64Value, (Self.minOverlayTTLMs...Self.maxOverlayTTLMs).contains(ttl) else {
                throw OwoCtlError.invalidParams("speak.overlay_ttl_ms must be \(Self.minOverlayTTLMs)...\(Self.maxOverlayTTLMs)")
            }
            nextOverlayTTL = ttl
        case "speak.native_minimal_only":
            guard let b = value.boolValue else {
                throw OwoCtlError.invalidParams("speak.native_minimal_only requires a boolean value")
            }
            nextNativeMinimalOnly = b
        case "speak.auto_paste":
            guard let b = value.boolValue else {
                throw OwoCtlError.invalidParams("speak.auto_paste requires a boolean value")
            }
            nextAutoPaste = b
        case "speak.language":
            guard let raw = value.stringValue else {
                throw OwoCtlError.invalidParams("speak.language requires a string value")
            }
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            try OwoCtlValidators.validatePrintableField(trimmed, field: "speak.language", maxLen: 32)
            nextLanguage = trimmed
        case "speak.camera_overlay":
            guard let b = value.boolValue else {
                throw OwoCtlError.invalidParams("speak.camera_overlay requires a boolean value")
            }
            nextCameraOverlay = b
        case "speak.normalize_contractions":
            guard let b = value.boolValue else {
                throw OwoCtlError.invalidParams("speak.normalize_contractions requires a boolean value")
            }
            nextNormalizeContractions = b
        case "speak.filter_disfluencies":
            guard let b = value.boolValue else {
                throw OwoCtlError.invalidParams("speak.filter_disfluencies requires a boolean value")
            }
            nextFilterDisfluencies = b
        default:
            throw OwoCtlError.invalidParams("unsupported speak setting '\(key)'")
        }

        var nextDirty = standaloneDirtyKeys
        if markStandaloneDirty {
            nextDirty.append(key)
        }

        return SpeakRuntimeConfig(
            skinOverride: nextSkin,
            validatedDisplayBiome: displayBiome,
            validatedDisplayColorScheme: displayColorScheme,
            validatedDisplayCustomPalette: displayCustomPalette,
            validatedSkinSlug: resolvedSkinSlug,
            validatedDisplayPalette: displayPalette,
            reduceMotion: reduceMotion,
            encrypt: nextEncrypt,
            computeUnits: nextComputeUnits,
            overlayTTLMs: nextOverlayTTL,
            nativeMinimalOnly: nextNativeMinimalOnly,
            panelPosition: nextPanelPosition,
            autoPaste: nextAutoPaste,
            language: nextLanguage,
            cameraOverlay: nextCameraOverlay,
            normalizeContractions: nextNormalizeContractions,
            filterDisfluencies: nextFilterDisfluencies,
            standaloneDirtyKeys: nextDirty
        )
    }

    /// Returns a validated copy with global `display.biome` / `display.color_scheme` updated across
    /// Biome #1 color schemes and canonical/installed `BiomePack`s, clearing legacy `speak.skin` (`nil`)
    /// unless specified. Selecting a Biome #1 color scheme preset canonicalizes `displayBiome` to
    /// `"minimal"` and sets `displayColorScheme` to that preset so all fleet products converge.
    public func updatingDisplayBiome(
        _ rawBiome: String,
        skinOverride nextSkinOverride: String? = nil,
        catalog: BiomeCatalog? = nil
    ) throws -> SpeakRuntimeConfig {
        let lower = rawBiome.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let activeCatalog = Self.resolveCatalogForLookup(lower, explicit: catalog)
        guard activeCatalog.contains(lower) else {
            throw OwoCtlError.invalidParams("display.biome must be a canonical or installed BiomePack (got '\(rawBiome)')")
        }
        let isColorSchemePreset = activeCatalog.colorScheme(for: lower) != nil
        let canonicalBiome = isColorSchemePreset ? BiomeCatalog.defaultBiomeID : lower
        let nextScheme = isColorSchemePreset ? lower : displayColorScheme
        return SpeakRuntimeConfig(
            skinOverride: nextSkinOverride,
            validatedDisplayBiome: canonicalBiome,
            validatedDisplayColorScheme: nextScheme,
            validatedDisplayCustomPalette: displayCustomPalette,
            validatedSkinSlug: activeCatalog.skinSlug(for: canonicalBiome),
            validatedDisplayPalette: activeCatalog.isMinimal(canonicalBiome) ? nextScheme : displayPalette,
            reduceMotion: reduceMotion,
            encrypt: encrypt,
            computeUnits: computeUnits,
            overlayTTLMs: overlayTTLMs,
            nativeMinimalOnly: nativeMinimalOnly,
            panelPosition: panelPosition,
            autoPaste: autoPaste,
            language: language,
            cameraOverlay: cameraOverlay,
            normalizeContractions: normalizeContractions,
            filterDisfluencies: filterDisfluencies,
            standaloneDirtyKeys: standaloneDirtyKeys
        )
    }

    /// Returns a validated copy with legacy `skinOverride` cleared while preserving all other fields.
    public func clearingSkinOverride() -> SpeakRuntimeConfig {
        guard skinOverride != nil else { return self }
        return SpeakRuntimeConfig(
            skinOverride: nil,
            validatedDisplayBiome: displayBiome,
            validatedDisplayColorScheme: displayColorScheme,
            validatedDisplayCustomPalette: displayCustomPalette,
            validatedSkinSlug: resolvedSkinSlug,
            validatedDisplayPalette: displayPalette,
            reduceMotion: reduceMotion,
            encrypt: encrypt,
            computeUnits: computeUnits,
            overlayTTLMs: overlayTTLMs,
            nativeMinimalOnly: nativeMinimalOnly,
            panelPosition: panelPosition,
            autoPaste: autoPaste,
            language: language,
            cameraOverlay: cameraOverlay,
            normalizeContractions: normalizeContractions,
            filterDisfluencies: filterDisfluencies,
            standaloneDirtyKeys: standaloneDirtyKeys
        )
    }

    public func withStandaloneDirtyKeys(_ keys: [String]) -> SpeakRuntimeConfig {
        SpeakRuntimeConfig(
            skinOverride: skinOverride,
            validatedDisplayBiome: displayBiome,
            validatedDisplayColorScheme: displayColorScheme,
            validatedDisplayCustomPalette: displayCustomPalette,
            validatedSkinSlug: resolvedSkinSlug,
            validatedDisplayPalette: displayPalette,
            reduceMotion: reduceMotion,
            encrypt: encrypt,
            computeUnits: computeUnits,
            overlayTTLMs: overlayTTLMs,
            nativeMinimalOnly: nativeMinimalOnly,
            panelPosition: panelPosition,
            autoPaste: autoPaste,
            language: language,
            cameraOverlay: cameraOverlay,
            normalizeContractions: normalizeContractions,
            filterDisfluencies: filterDisfluencies,
            standaloneDirtyKeys: keys
        )
    }

    public func clearingStandaloneDirtyKeys() -> SpeakRuntimeConfig {
        withStandaloneDirtyKeys([])
    }

    /// Reconciles standalone dirty `speak.*` keys against `owod`'s explicit config:
    /// keys unset in `owod` are scheduled for `config.set` seeding; explicit `owod` values always win.
    public static func reconcileStandalone(
        localLKG: SpeakRuntimeConfig,
        remoteConfigResult: [String: JSONValue]
    ) -> StandaloneReconciliationPlan {
        let remoteExplicit = explicitSpeakKeys(inConfigResult: remoteConfigResult)
        var merged = parse(fromConfigResult: remoteConfigResult)
        var entriesToSeed: [SpeakConfigEntry] = []

        for key in localLKG.standaloneDirtyKeys where key.hasPrefix("speak.") {
            guard !remoteExplicit.contains(key), let localVal = localLKG.jsonValue(forSpeakKey: key) else {
                continue
            }
            entriesToSeed.append(SpeakConfigEntry(key: key, value: localVal))
            if let applied = try? merged.updatingSpeakSetting(key: key, value: localVal, markStandaloneDirty: false) {
                merged = applied
            }
        }
        return StandaloneReconciliationPlan(
            entriesToSeed: entriesToSeed,
            mergedConfig: merged.clearingStandaloneDirtyKeys()
        )
    }

    public static func defaultLKGURL(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        SpeakPathPolicy.resolveOWOHome(environment: environment)
            .appendingPathComponent("products", isDirectory: true)
            .appendingPathComponent("speak", isDirectory: true)
            .appendingPathComponent("lkg-config.json", isDirectory: false)
    }

    /// Atomically persists validated config snapshot (`0600`, refusing symlinks).
    public static func saveLKG(_ config: SpeakRuntimeConfig, to url: URL = defaultLKGURL()) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let data = try encoder.encode(config)
        try SpeakVault.atomicWrite0600(data: data, to: url, ensureSecureParent: true)
    }

    /// Loads verified LKG snapshot (`O_NOFOLLOW`, owner-only `0600`). Returns `nil` only on `ENOENT`.
    public static func loadLKG(from url: URL = defaultLKGURL()) throws -> SpeakRuntimeConfig? {
        let data: Data
        do {
            data = try SpeakVault.safeReadNoFollow(at: url, maxBytes: 64 * 1024, requirePrivateOwnerOnly: true)
        } catch OwoeVaultError.ioError(_, let code) where code == ENOENT {
            return nil
        }
        return try JSONDecoder().decode(SpeakRuntimeConfig.self, from: data)
    }

    private static func normalizeSkinOverride(_ raw: String?) -> String? {
        guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(),
              !trimmed.isEmpty,
              trimmed != "auto"
        else {
            return nil
        }
        switch trimmed {
        case "native-minimal", "pixel-biome": return trimmed
        default: return nil
        }
    }

    private static func resolveBiomeWithLegacyFallback(
        explicitBiome: String?,
        legacyPalette: String?,
        fallback: String,
        catalog: BiomeCatalog? = nil
    ) -> String {
        if let explicitBiome {
            let active = resolveCatalogForLookup(explicitBiome, explicit: catalog)
            return normalizeBiome(explicitBiome, catalog: active)
        }
        if let legacyPalette {
            let trimmed = legacyPalette.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            let active = resolveCatalogForLookup(trimmed, explicit: catalog)
            if active.isMinimal(trimmed) {
                return trimmed
            }
        }
        let active = resolveCatalogForLookup(fallback, explicit: catalog)
        return normalizeBiome(fallback, catalog: active)
    }

    private static func normalizeBiome(
        _ raw: String,
        catalog: BiomeCatalog = BiomeCatalog.load()
    ) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return catalog.contains(trimmed) ? trimmed : defaultDisplayBiome
    }

    private static func normalizePalette(
        _ raw: String,
        catalog: BiomeCatalog = BiomeCatalog.load()
    ) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if trimmed == BiomeCatalog.customColorSchemeID
            || catalog.colorScheme(for: trimmed) != nil
            || catalog.isMinimal(trimmed)
        {
            return trimmed
        }
        return defaultDisplayPalette
    }

    private static func normalizeComputeUnits(_ raw: String) -> String {
        if let mode = CoreMLANEASREngine.ComputeMode(rawValue: raw) {
            return mode.rawValue
        }
        return CoreMLANEASREngine.ComputeMode.cpuAndNeuralEngine.rawValue
    }

    private static func clampOverlayTTL(_ raw: UInt64) -> UInt64 {
        min(max(raw, minOverlayTTLMs), maxOverlayTTLMs)
    }

    private static func normalizePanelPosition(_ raw: String) -> String {
        raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() == "top" ? "top" : defaultPanelPosition
    }

    private static func normalizeLanguage(_ raw: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.utf8.count <= 32,
              !trimmed.utf8.contains(where: { $0 < 0x20 || $0 == 0x7F })
        else {
            return defaultLanguage
        }
        return trimmed
    }

    private static func normalizeDirtyKeys(_ raw: [String]) -> [String] {
        let allowed = Set(knownSpeakKeys.map(\.dotted))
        return Array(Set(raw.filter { allowed.contains($0) })).sorted()
    }
}
