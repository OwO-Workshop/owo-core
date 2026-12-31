import Foundation

/// Canonical `owo-ctl` protocol identifier negotiated during `hello`.
public let PROTOCOL_NAME = "owo-ctl"

/// Minimum allowed `max_frame_bytes` during `hello` negotiation.
public let MIN_NEGOTIATED_FRAME_BYTES: UInt32 = 4_096

/// Maximum `service.call` `call_stack` depth (Red-Team Invariant #1).
public let MAX_CALL_STACK_DEPTH = 8

/// macOS App Nap keepalive interval (`0` disables idle pings, `CHARTER.md` §10.6).
public let APP_NAP_PING_INTERVAL_MS: UInt64 = 0

/// Default handshake timeout in milliseconds.
public let HANDSHAKE_TIMEOUT_MS: UInt64 = 2_000

/// Canonical feature name advertising `bit 31` `inband` binary streams.
public let FEATURE_INBAND_STREAMS = "inband_streams"

/// Canonical feature name advertising idempotent `rpc.cancel`.
public let FEATURE_RPC_CANCEL = "rpc_cancel"

/// Canonical feature name opting into uniform kernel-verified caller metadata
/// (`caller_pid`, `caller_role`, `caller_service_id`) on forwarded `service.call` frames.
public let FEATURE_CALLER_IDENTITY = "caller_identity"

/// Canonical feature name advertising out-of-band `SCM_RIGHTS` FD handoff on `stream.open`.
public let FEATURE_SCM_RIGHTS = "scm_rights"

// MARK: - Boundary Validators

/// Validates `^[a-z0-9][a-z0-9-]{0,31}$` (bans `_` to prevent MCP namespace collisions).
public func isValidServiceId(_ value: String) -> Bool {
    let bytes = Array(value.utf8)
    guard !bytes.isEmpty && bytes.count <= 32 else { return false }
    guard isAsciiLower(bytes[0]) || isAsciiDigit(bytes[0]) else { return false }
    return bytes.dropFirst().allSatisfy { b in
        isAsciiLower(b) || isAsciiDigit(b) || b == UInt8(ascii: "-")
    }
}

/// Validates a retained `StateTable` key (`^[a-z0-9][a-z0-9_.-]{0,63}$`).
public func isValidStateKey(_ value: String) -> Bool {
    let bytes = Array(value.utf8)
    guard !bytes.isEmpty && bytes.count <= 64 else { return false }
    guard isAsciiLower(bytes[0]) || isAsciiDigit(bytes[0]) else { return false }
    return bytes.dropFirst().allSatisfy { b in
        isAsciiLower(b) || isAsciiDigit(b) || b == UInt8(ascii: "_")
            || b == UInt8(ascii: ".") || b == UInt8(ascii: "-")
    }
}

/// Validates `^[a-z][a-z0-9_-]*(\.[a-z][a-z0-9_]*)*$` with length `2..=64`.
public func isValidMethodName(_ value: String) -> Bool {
    let byteCount = value.utf8.count
    guard byteCount >= 2 && byteCount <= 64 else { return false }
    let parts = value.split(separator: ".", omittingEmptySubsequences: false)
    guard let first = parts.first else { return false }
    let firstBytes = Array(first.utf8)
    guard !firstBytes.isEmpty, isAsciiLower(firstBytes[0]) else { return false }
    guard firstBytes.dropFirst().allSatisfy({ b in
        isAsciiLower(b) || isAsciiDigit(b) || b == UInt8(ascii: "_") || b == UInt8(ascii: "-")
    }) else { return false }
    return parts.dropFirst().allSatisfy { isLowerIdent(String($0)) }
}

/// Validates `^[a-z0-9][a-z0-9-]{0,31}\.[a-z][a-z0-9_]{0,63}$`.
public func isValidCommandName(_ value: String) -> Bool {
    let parts = value.split(separator: ".", maxSplits: 2, omittingEmptySubsequences: false)
    guard parts.count == 2 else { return false }
    let svc = String(parts[0])
    let action = String(parts[1])
    return isValidServiceId(svc) && action.utf8.count <= 64 && isLowerIdent(action)
}

/// Validates an open-world event topic `^[a-z][a-z0-9-]{0,31}(\.[a-z][a-z0-9_]*){1,3}$`.
public func isValidEventTopic(_ value: String) -> Bool {
    let byteCount = value.utf8.count
    guard byteCount >= 1 && byteCount <= 64 else { return false }
    let parts = value.split(separator: ".", omittingEmptySubsequences: false)
    guard parts.count >= 2 && parts.count <= 4 else { return false }
    guard let first = parts.first, isEventNamespaceIdent(String(first)) else { return false }
    return parts.dropFirst().allSatisfy { isLowerIdent(String($0)) }
}

/// Validates a topic pattern (`<topic>` or `<namespace>.*`).
public func isValidTopicPattern(_ value: String) -> Bool {
    let byteCount = value.utf8.count
    guard byteCount >= 1 && byteCount <= 64 else { return false }
    if value.hasSuffix(".*") {
        return isEventNamespaceIdent(String(value.dropLast(2)))
    }
    return isValidEventTopic(value)
}

/// Validates `call_stack` against Red-Team Invariant #1 (depth < 8, no duplicates, no cycle).
/// Returns the next stack with `targetService` pushed.
public func validateCallStack(_ callStack: [String], targetService: String) throws -> [String] {
    guard isValidServiceId(targetService) else {
        throw OwoCtlError.invalidParams("invalid target service_id '\(targetService)'")
    }
    if callStack.count >= MAX_CALL_STACK_DEPTH {
        throw OwoCtlError.cycleDetected(
            "call_stack depth \(callStack.count) reached maximum \(MAX_CALL_STACK_DEPTH) calling '\(targetService)'"
        )
    }
    var seen = Set<String>()
    seen.reserveCapacity(callStack.count + 1)
    for entry in callStack {
        guard isValidServiceId(entry) else {
            throw OwoCtlError.invalidParams("invalid call_stack service_id '\(entry)'")
        }
        if !seen.insert(entry).inserted {
            throw OwoCtlError.cycleDetected("duplicate service_id '\(entry)' detected inside call_stack")
        }
    }
    if !seen.insert(targetService).inserted {
        throw OwoCtlError.cycleDetected("re-entrant call cycle detected targeting '\(targetService)'")
    }
    var next = callStack
    next.append(targetService)
    return next
}

/// Validates a strictly prefix-relative path (`ADR-0002`, matching `owo-component.schema.json#/$defs/safeRelPath`).
public func isSafeRelativePath(_ value: String) -> Bool {
    let bytes = Array(value.utf8)
    guard !bytes.isEmpty && bytes.count <= 256 else { return false }
    if bytes[0] == UInt8(ascii: "/") || bytes[bytes.count - 1] == UInt8(ascii: "/") {
        return false
    }
    let segments = value.split(separator: "/", omittingEmptySubsequences: false)
    for segment in segments {
        if segment.isEmpty || segment == "." || segment == ".." {
            return false
        }
        let ok = segment.utf8.allSatisfy { b in
            isAsciiLower(b) || isAsciiUpper(b) || isAsciiDigit(b)
                || b == UInt8(ascii: ".") || b == UInt8(ascii: "_") || b == UInt8(ascii: "-")
        }
        if !ok { return false }
    }
    return true
}

/// Validates a surface identifier (`^[a-z0-9][a-z0-9_-]{0,31}$`).
public func isValidSurfaceId(_ value: String) -> Bool {
    let bytes = Array(value.utf8)
    guard !bytes.isEmpty && bytes.count <= 32 else { return false }
    guard isAsciiLower(bytes[0]) || isAsciiDigit(bytes[0]) else { return false }
    return bytes.dropFirst().allSatisfy { b in
        isAsciiLower(b) || isAsciiDigit(b) || b == UInt8(ascii: "_") || b == UInt8(ascii: "-")
    }
}

/// Validates a lowercase 64-character hex SHA-256 digest.
public func isValidSHA256Hex(_ value: String) -> Bool {
    let bytes = Array(value.utf8)
    guard bytes.count == 64 else { return false }
    return bytes.allSatisfy { b in
        isAsciiDigit(b) || (b >= UInt8(ascii: "a") && b <= UInt8(ascii: "f"))
    }
}

/// Validates a non-empty printable UTF-8 field within `1...maxLen` bytes (rejecting ASCII control bytes).
public func validatePrintableField(_ value: String, field: String, maxLen: Int) throws {
    let bytes = Array(value.utf8)
    guard !bytes.isEmpty, bytes.count <= maxLen else {
        throw OwoCtlError.invalidParams("\(field) length must be 1..=\(maxLen) bytes")
    }
    if bytes.contains(where: { $0 < 0x20 || $0 == 0x7F }) {
        throw OwoCtlError.invalidParams("\(field) must not contain control bytes")
    }
}

/// Validates an optional concrete `host_id` (rejecting wildcard `"all"` and invalid service IDs).
public func validateOptionalConcreteHostId(_ hostId: String?) throws {
    guard let hostId else { return }
    guard hostId != "all", isValidServiceId(hostId) else {
        throw OwoCtlError.invalidParams("invalid concrete host_id '\(hostId)'")
    }
}

/// Validates a file/artifact path against empty values, length cap, NUL/control bytes,
/// trailing slash (including `"/"`), URL schemes, and `..` traversal segments.
/// Set `requireAbsolute: true` to enforce canonical Rust `validate_artifact_path` rules
/// (leading `/`, length `2..=maxBytes`).
public func validateSafeFilePath(
    _ path: String,
    maxBytes: Int = 1_024,
    requireAbsolute: Bool = false
) throws {
    let bytes = Array(path.utf8)
    let minBytes = requireAbsolute ? 2 : 1
    guard bytes.count >= minBytes, bytes.count <= maxBytes else {
        throw OwoCtlError.invalidPath(path: path, reason: "path length must be \(minBytes)..=\(maxBytes) bytes")
    }
    if requireAbsolute && !path.hasPrefix("/") {
        throw OwoCtlError.invalidPath(path: path, reason: "path must be absolute")
    }
    if bytes.contains(where: { $0 == 0 || $0 < 0x20 || $0 == 0x7F }) {
        throw OwoCtlError.invalidPath(path: path, reason: "path contains NUL or control bytes")
    }
    if path.hasSuffix("/") {
        throw OwoCtlError.invalidPath(path: path, reason: "trailing slash is disallowed")
    }
    let lower = path.lowercased()
    if lower.hasPrefix("http://") || lower.hasPrefix("https://") || lower.hasPrefix("file://") {
        throw OwoCtlError.invalidPath(path: path, reason: "URL schemes are forbidden")
    }
    for segment in path.split(separator: "/", omittingEmptySubsequences: false) where segment == ".." {
        throw OwoCtlError.invalidPath(path: path, reason: "disallowed '..' path traversal")
    }
}

/// Returns any forbidden `ADR-0002` machine/personal path token found in `text`, or `nil`.
public func findForbiddenAdr0002Token(in text: String) -> String? {
    // Built dynamically so source itself carries zero literal personal/machine paths.
    let tokens = [
        "/" + "Users/",
        "/" + "Volumes/",
        "/" + "opt/homebrew",
    ]
    for token in tokens where text.contains(token) {
        return token
    }
    return nil
}

private func isAsciiLower(_ b: UInt8) -> Bool { b >= UInt8(ascii: "a") && b <= UInt8(ascii: "z") }
private func isAsciiUpper(_ b: UInt8) -> Bool { b >= UInt8(ascii: "A") && b <= UInt8(ascii: "Z") }
private func isAsciiDigit(_ b: UInt8) -> Bool { b >= UInt8(ascii: "0") && b <= UInt8(ascii: "9") }

private func isLowerIdent(_ seg: String) -> Bool {
    let bytes = Array(seg.utf8)
    guard !bytes.isEmpty, isAsciiLower(bytes[0]) else { return false }
    return bytes.dropFirst().allSatisfy { b in
        isAsciiLower(b) || isAsciiDigit(b) || b == UInt8(ascii: "_")
    }
}

private func isEventNamespaceIdent(_ seg: String) -> Bool {
    let bytes = Array(seg.utf8)
    guard !bytes.isEmpty && bytes.count <= 32, isAsciiLower(bytes[0]) else { return false }
    return bytes.dropFirst().allSatisfy { b in
        isAsciiLower(b) || isAsciiDigit(b) || b == UInt8(ascii: "-")
    }
}

private func isValidSessionId(_ value: String) -> Bool {
    guard value.hasPrefix("ses_") else { return false }
    let hex = value.dropFirst(4)
    guard hex.count >= 16 && hex.count <= 64 else { return false }
    return hex.utf8.allSatisfy { b in
        isAsciiDigit(b) || (b >= UInt8(ascii: "a") && b <= UInt8(ascii: "f"))
    }
}

// MARK: - SemVer Protocol Version

public struct ProtocolVersion: Sendable, Equatable, Comparable, CustomStringConvertible {
    public let major: UInt16
    public let minor: UInt16
    public let patch: UInt16

    public static let v2_0_0 = ProtocolVersion(major: 2, minor: 0, patch: 0)

    public init(major: UInt16, minor: UInt16, patch: UInt16) {
        self.major = major
        self.minor = minor
        self.patch = patch
    }

    public init(parsing raw: String) throws {
        let parts = raw.split(separator: ".", omittingEmptySubsequences: false)
        guard parts.count == 3 else {
            throw OwoCtlError.invalidParams("invalid semver '\(raw)'")
        }
        func parsePart(_ s: Substring) throws -> UInt16 {
            guard !s.isEmpty, s.utf8.allSatisfy(isAsciiDigit) else {
                throw OwoCtlError.invalidParams("invalid semver component '\(s)' in '\(raw)'")
            }
            if s.count > 1 && s.first == "0" {
                throw OwoCtlError.invalidParams("leading zero disallowed in semver '\(raw)'")
            }
            guard let val = UInt16(s) else {
                throw OwoCtlError.invalidParams("semver component out of u16 range in '\(raw)'")
            }
            return val
        }
        self.major = try parsePart(parts[0])
        self.minor = try parsePart(parts[1])
        self.patch = try parsePart(parts[2])
    }

    public var description: String { "\(major).\(minor).\(patch)" }

    public static func < (lhs: ProtocolVersion, rhs: ProtocolVersion) -> Bool {
        if lhs.major != rhs.major { return lhs.major < rhs.major }
        if lhs.minor != rhs.minor { return lhs.minor < rhs.minor }
        return lhs.patch < rhs.patch
    }
}

extension ProtocolVersion: Codable {
    public init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self)
        self = try ProtocolVersion(parsing: raw)
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        try container.encode(description)
    }
}

// MARK: - Hello & Registration DTOs

public enum PeerRole: String, Codable, Sendable, Equatable {
    case product
    case client
}

public struct ClientIdentity: Codable, Sendable, Equatable {
    public let serviceId: String?
    public let version: String
    public let pid: UInt32
    public let instanceId: String

    enum CodingKeys: String, CodingKey {
        case serviceId = "service_id"
        case version
        case pid
        case instanceId = "instance_id"
    }

    public init(serviceId: String?, version: String, pid: UInt32, instanceId: String) {
        self.serviceId = serviceId
        self.version = version
        self.pid = pid
        self.instanceId = instanceId
    }
}

public struct HelloParams: Codable, Sendable, Equatable {
    public let protocolName: String
    public let protocolVersion: ProtocolVersion
    public let minProtocolVersion: ProtocolVersion
    public let specVersion: String?
    public let maxFrameBytes: UInt32
    public let role: PeerRole
    public let client: ClientIdentity
    public let capabilities: [String]
    public let features: [String]
    public let requiredFeatures: [String]

    enum CodingKeys: String, CodingKey {
        case protocolName = "protocol"
        case protocolVersion = "protocol_version"
        case minProtocolVersion = "min_protocol_version"
        case specVersion = "spec_version"
        case maxFrameBytes = "max_frame_bytes"
        case role
        case client
        case capabilities
        case features
        case requiredFeatures = "required_features"
    }

    public init(
        protocolName: String = PROTOCOL_NAME,
        protocolVersion: ProtocolVersion = .v2_0_0,
        minProtocolVersion: ProtocolVersion = .v2_0_0,
        specVersion: String? = nil,
        maxFrameBytes: UInt32 = UInt32(MAX_FRAME_BYTES),
        role: PeerRole,
        client: ClientIdentity,
        capabilities: [String] = [],
        features: [String] = [FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL, FEATURE_CALLER_IDENTITY],
        requiredFeatures: [String] = []
    ) {
        self.protocolName = protocolName
        self.protocolVersion = protocolVersion
        self.minProtocolVersion = minProtocolVersion
        self.specVersion = specVersion
        self.maxFrameBytes = maxFrameBytes
        self.role = role
        self.client = client
        self.capabilities = capabilities
        self.features = features
        self.requiredFeatures = requiredFeatures
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.protocolName = try c.decode(String.self, forKey: .protocolName)
        self.protocolVersion = try c.decode(ProtocolVersion.self, forKey: .protocolVersion)
        self.minProtocolVersion = try c.decode(ProtocolVersion.self, forKey: .minProtocolVersion)
        self.specVersion = try c.decodeIfPresent(String.self, forKey: .specVersion)
        self.maxFrameBytes = try c.decodeIfPresent(UInt32.self, forKey: .maxFrameBytes) ?? UInt32(MAX_FRAME_BYTES)
        self.role = try c.decode(PeerRole.self, forKey: .role)
        self.client = try c.decode(ClientIdentity.self, forKey: .client)
        self.capabilities = try c.decodeIfPresent([String].self, forKey: .capabilities) ?? []
        self.features = try c.decodeIfPresent([String].self, forKey: .features) ?? []
        self.requiredFeatures = try c.decodeIfPresent([String].self, forKey: .requiredFeatures) ?? []
    }

    public func validate() throws {
        if protocolName != PROTOCOL_NAME {
            throw OwoCtlError.invalidParams("hello.protocol must be '\(PROTOCOL_NAME)'")
        }
        if minProtocolVersion > protocolVersion {
            throw OwoCtlError.invalidParams("min_protocol_version must be <= protocol_version")
        }
        if maxFrameBytes < MIN_NEGOTIATED_FRAME_BYTES || Int(maxFrameBytes) > MAX_FRAME_BYTES {
            throw OwoCtlError.invalidParams("max_frame_bytes \(maxFrameBytes) out of bounds")
        }
        if let sid = client.serviceId, !isValidServiceId(sid) {
            throw OwoCtlError.invalidParams("invalid client.service_id '\(sid)'")
        }
        if client.pid == 0 {
            throw OwoCtlError.invalidParams("client.pid must be >= 1")
        }
        if client.version.isEmpty || client.version.utf8.count > 64 {
            throw OwoCtlError.invalidParams("client.version length must be 1..=64")
        }
        if client.instanceId.isEmpty || client.instanceId.utf8.count > 128 {
            throw OwoCtlError.invalidParams("client.instance_id length must be 1..=128")
        }
    }
}

public struct HelloSnapshot: Codable, Sendable, Equatable {
    public let themePreset: String
    public let configRev: UInt64

    enum CodingKeys: String, CodingKey {
        case themePreset = "theme_preset"
        case configRev = "config_rev"
    }

    public init(themePreset: String = "owo_brass", configRev: UInt64 = 0) {
        self.themePreset = themePreset
        self.configRev = configRev
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.themePreset = try c.decodeIfPresent(String.self, forKey: .themePreset) ?? "owo_brass"
        self.configRev = try c.decodeIfPresent(UInt64.self, forKey: .configRev) ?? 0
    }
}

public struct HelloResult: Codable, Sendable, Equatable {
    public let protocolName: String
    public let negotiatedProtocolVersion: ProtocolVersion
    public let serverProtocolVersion: ProtocolVersion
    public let serverMinProtocolVersion: ProtocolVersion
    public let daemonVersion: String
    public let sessionId: String
    public let maxFrameBytes: UInt32
    public let pingIntervalMs: UInt64
    public let idleTimeoutMs: UInt64
    public let capabilities: [String]
    public let snapshot: HelloSnapshot
    public let features: [String]
    public let clientId: String?
    public let hubEpoch: UInt64?

    enum CodingKeys: String, CodingKey {
        case protocolName = "protocol"
        case negotiatedProtocolVersion = "negotiated_protocol_version"
        case serverProtocolVersion = "server_protocol_version"
        case serverMinProtocolVersion = "server_min_protocol_version"
        case daemonVersion = "daemon_version"
        case sessionId = "session_id"
        case maxFrameBytes = "max_frame_bytes"
        case pingIntervalMs = "ping_interval_ms"
        case idleTimeoutMs = "idle_timeout_ms"
        case capabilities
        case snapshot
        case features
        case clientId = "client_id"
        case hubEpoch = "hub_epoch"
    }

    public init(
        protocolName: String = PROTOCOL_NAME,
        negotiatedProtocolVersion: ProtocolVersion = .v2_0_0,
        serverProtocolVersion: ProtocolVersion = .v2_0_0,
        serverMinProtocolVersion: ProtocolVersion = .v2_0_0,
        daemonVersion: String,
        sessionId: String,
        maxFrameBytes: UInt32 = UInt32(MAX_FRAME_BYTES),
        pingIntervalMs: UInt64 = APP_NAP_PING_INTERVAL_MS,
        idleTimeoutMs: UInt64 = 45_000,
        capabilities: [String] = [],
        snapshot: HelloSnapshot = HelloSnapshot(),
        features: [String] = [],
        clientId: String? = nil,
        hubEpoch: UInt64? = 1
    ) {
        self.protocolName = protocolName
        self.negotiatedProtocolVersion = negotiatedProtocolVersion
        self.serverProtocolVersion = serverProtocolVersion
        self.serverMinProtocolVersion = serverMinProtocolVersion
        self.daemonVersion = daemonVersion
        self.sessionId = sessionId
        self.maxFrameBytes = maxFrameBytes
        self.pingIntervalMs = pingIntervalMs
        self.idleTimeoutMs = idleTimeoutMs
        self.capabilities = capabilities
        self.snapshot = snapshot
        self.features = features
        self.clientId = clientId
        self.hubEpoch = hubEpoch
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.protocolName = try c.decode(String.self, forKey: .protocolName)
        self.negotiatedProtocolVersion = try c.decode(ProtocolVersion.self, forKey: .negotiatedProtocolVersion)
        self.serverProtocolVersion = try c.decode(ProtocolVersion.self, forKey: .serverProtocolVersion)
        self.serverMinProtocolVersion = try c.decode(ProtocolVersion.self, forKey: .serverMinProtocolVersion)
        self.daemonVersion = try c.decode(String.self, forKey: .daemonVersion)
        self.sessionId = try c.decode(String.self, forKey: .sessionId)
        self.maxFrameBytes = try c.decode(UInt32.self, forKey: .maxFrameBytes)
        self.pingIntervalMs = try c.decode(UInt64.self, forKey: .pingIntervalMs)
        self.idleTimeoutMs = try c.decode(UInt64.self, forKey: .idleTimeoutMs)
        self.capabilities = try c.decode([String].self, forKey: .capabilities)
        self.snapshot = try c.decode(HelloSnapshot.self, forKey: .snapshot)
        self.features = try c.decodeIfPresent([String].self, forKey: .features) ?? []
        self.clientId = try c.decodeIfPresent(String.self, forKey: .clientId)
        self.hubEpoch = try c.decodeIfPresent(UInt64.self, forKey: .hubEpoch)
    }

    public func validate() throws {
        if protocolName != PROTOCOL_NAME {
            throw OwoCtlError.invalidParams("helloResult.protocol must be '\(PROTOCOL_NAME)'")
        }
        if serverMinProtocolVersion > serverProtocolVersion {
            throw OwoCtlError.invalidParams("server_min_protocol_version > server_protocol_version")
        }
        if negotiatedProtocolVersion.major != serverProtocolVersion.major
            || negotiatedProtocolVersion < serverMinProtocolVersion
            || negotiatedProtocolVersion > serverProtocolVersion
        {
            throw OwoCtlError.unsupportedVersion("negotiated version \(negotiatedProtocolVersion) outside server range")
        }
        if !isValidSessionId(sessionId) {
            throw OwoCtlError.invalidParams("invalid session_id '\(sessionId)'")
        }
        if maxFrameBytes < MIN_NEGOTIATED_FRAME_BYTES || Int(maxFrameBytes) > MAX_FRAME_BYTES {
            throw OwoCtlError.invalidParams("helloResult.max_frame_bytes \(maxFrameBytes) out of bounds")
        }
        if pingIntervalMs != 0 && (pingIntervalMs < 1_000 || pingIntervalMs > 60_000) {
            throw OwoCtlError.invalidParams("ping_interval_ms \(pingIntervalMs) must be 0 or 1000..=60000")
        }
        if idleTimeoutMs < 3_000 || idleTimeoutMs > 300_000 {
            throw OwoCtlError.invalidParams("idle_timeout_ms \(idleTimeoutMs) outside 3000..=300000")
        }
        if hubEpoch == 0 {
            throw OwoCtlError.invalidParams("hub_epoch must be >= 1")
        }
    }
}

// MARK: - AbilityManifest & StateTable DTOs

/// Open risk tier matching `crates/owo-ctl/src/model.rs` (preserves unknown future tiers).
public enum RiskTier: Sendable, Equatable, Hashable {
    case readOnly
    case write
    case privileged
    case physical
    case unknown(String)

    public var wireString: String {
        switch self {
        case .readOnly: return "read_only"
        case .write: return "write"
        case .privileged: return "privileged"
        case .physical: return "physical"
        case .unknown(let raw): return raw
        }
    }
}

extension RiskTier: Codable {
    public init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self)
        switch raw {
        case "read_only": self = .readOnly
        case "write": self = .write
        case "privileged": self = .privileged
        case "physical": self = .physical
        default:
            if raw.isEmpty || raw.utf8.count > 64 || raw.utf8.contains(where: { $0 < 0x20 || $0 == 0x7F }) {
                throw OwoCtlError.invalidParams("invalid risk_tier '\(raw)'")
            }
            self = .unknown(raw)
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(wireString)
    }
}

public enum SummaryState: String, Codable, Sendable, Equatable {
    case idle
    case thinking
    case working
    case happy
    case alert
    case sleeping
}

public struct CommandSpec: Codable, Sendable, Equatable {
    public let name: String
    public let description: String
    public let inputSchema: [String: JSONValue]
    public let outputSchema: [String: JSONValue]
    public let riskTier: RiskTier
    public let requiresApproval: Bool
    public let idempotent: Bool

    enum CodingKeys: String, CodingKey {
        case name
        case description
        case inputSchema = "input_schema"
        case outputSchema = "output_schema"
        case riskTier = "risk_tier"
        case requiresApproval = "requires_approval"
        case idempotent
    }

    public init(
        name: String,
        description: String,
        inputSchema: [String: JSONValue],
        outputSchema: [String: JSONValue],
        riskTier: RiskTier,
        requiresApproval: Bool = false,
        idempotent: Bool = false
    ) {
        self.name = name
        self.description = description
        self.inputSchema = inputSchema
        self.outputSchema = outputSchema
        self.riskTier = riskTier
        self.requiresApproval = requiresApproval
        self.idempotent = idempotent
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.name = try c.decode(String.self, forKey: .name)
        self.description = try c.decode(String.self, forKey: .description)
        self.inputSchema = try c.decode([String: JSONValue].self, forKey: .inputSchema)
        self.outputSchema = try c.decode([String: JSONValue].self, forKey: .outputSchema)
        self.riskTier = try c.decode(RiskTier.self, forKey: .riskTier)
        self.requiresApproval = try c.decode(Bool.self, forKey: .requiresApproval)
        self.idempotent = try c.decodeIfPresent(Bool.self, forKey: .idempotent) ?? false
    }
}

public struct EventSpec: Codable, Sendable, Equatable {
    public let topic: String
    public let description: String

    public init(topic: String, description: String) {
        self.topic = topic
        self.description = description
    }
}

public struct SurfaceSpec: Codable, Sendable, Equatable {
    public let surface: String
    public let title: String
    public let description: String
    public let supportsCapture: Bool
    public let supportsInject: Bool

    enum CodingKeys: String, CodingKey {
        case surface
        case title
        case description
        case supportsCapture = "supports_capture"
        case supportsInject = "supports_inject"
    }

    public init(
        surface: String,
        title: String,
        description: String,
        supportsCapture: Bool = false,
        supportsInject: Bool = false
    ) {
        self.surface = surface
        self.title = title
        self.description = description
        self.supportsCapture = supportsCapture
        self.supportsInject = supportsInject
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.surface = try c.decode(String.self, forKey: .surface)
        self.title = try c.decode(String.self, forKey: .title)
        self.description = try c.decode(String.self, forKey: .description)
        self.supportsCapture = try c.decodeIfPresent(Bool.self, forKey: .supportsCapture) ?? false
        self.supportsInject = try c.decodeIfPresent(Bool.self, forKey: .supportsInject) ?? false
    }
}

/// `StateTable` trigger condition activating a declarative `macro_layers[]` entry.
public struct MacroLayerTrigger: Codable, Sendable, Equatable {
    public let serviceId: String
    public let key: String
    public let summaryState: SummaryState?
    public let equals: JSONValue?

    enum CodingKeys: String, CodingKey {
        case serviceId = "service_id"
        case key
        case summaryState = "summary_state"
        case equals
    }

    public init(
        serviceId: String,
        key: String,
        summaryState: SummaryState? = nil,
        equals: JSONValue? = nil
    ) {
        self.serviceId = serviceId
        self.key = key
        self.summaryState = summaryState
        self.equals = equals
    }
}

/// Declarative `OwO Macros` context layer advertised inside `AbilityManifest` v2.
public struct MacroLayerSpec: Codable, Sendable, Equatable {
    public let layerId: String
    public let whenState: MacroLayerTrigger
    public let ttlMs: UInt64?
    public let priority: UInt8?

    enum CodingKeys: String, CodingKey {
        case layerId = "layer_id"
        case whenState = "when_state"
        case ttlMs = "ttl_ms"
        case priority
    }

    public init(
        layerId: String,
        whenState: MacroLayerTrigger,
        ttlMs: UInt64? = nil,
        priority: UInt8? = nil
    ) {
        self.layerId = layerId
        self.whenState = whenState
        self.ttlMs = ttlMs
        self.priority = priority
    }

    public func validate() throws {
        guard isValidStateKey(layerId) else {
            throw OwoCtlError.invalidParams("invalid macro layer_id '\(layerId)'")
        }
        guard isValidServiceId(whenState.serviceId) else {
            throw OwoCtlError.invalidParams("macro layer '\(layerId)' has invalid when_state.service_id '\(whenState.serviceId)'")
        }
        guard isValidStateKey(whenState.key) else {
            throw OwoCtlError.invalidParams("macro layer '\(layerId)' has invalid when_state.key '\(whenState.key)'")
        }
        if let ttlMs, ttlMs == 0 || ttlMs > 3_600_000 {
            throw OwoCtlError.invalidParams("macro layer '\(layerId)' ttl_ms \(ttlMs) outside 1..=3600000")
        }
    }
}

public struct AbilityManifest: Codable, Sendable, Equatable {
    public let commands: [CommandSpec]
    public let events: [EventSpec]
    public let surfaces: [SurfaceSpec]
    public let macroLayers: [MacroLayerSpec]

    enum CodingKeys: String, CodingKey {
        case commands
        case events
        case surfaces
        case macroLayers = "macro_layers"
    }

    public init(
        commands: [CommandSpec] = [],
        events: [EventSpec] = [],
        surfaces: [SurfaceSpec] = [],
        macroLayers: [MacroLayerSpec] = []
    ) {
        self.commands = commands
        self.events = events
        self.surfaces = surfaces
        self.macroLayers = macroLayers
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.commands = try c.decodeIfPresent([CommandSpec].self, forKey: .commands) ?? []
        self.events = try c.decodeIfPresent([EventSpec].self, forKey: .events) ?? []
        self.surfaces = try c.decodeIfPresent([SurfaceSpec].self, forKey: .surfaces) ?? []
        self.macroLayers = try c.decodeIfPresent([MacroLayerSpec].self, forKey: .macroLayers) ?? []
    }

    public func validate() throws {
        if commands.count > 256 {
            throw OwoCtlError.invalidParams("abilities.commands exceeds maxItems 256")
        }
        if events.count > 128 {
            throw OwoCtlError.invalidParams("abilities.events exceeds maxItems 128")
        }
        if surfaces.count > 64 {
            throw OwoCtlError.invalidParams("abilities.surfaces exceeds maxItems 64")
        }
        if macroLayers.count > 32 {
            throw OwoCtlError.invalidParams("abilities.macro_layers exceeds maxItems 32")
        }
        for cmd in commands {
            guard isValidCommandName(cmd.name) else {
                throw OwoCtlError.invalidParams("invalid command name '\(cmd.name)'")
            }
            if cmd.description.isEmpty || cmd.description.count > 512 {
                throw OwoCtlError.invalidParams("command '\(cmd.name)' description length outside 1..=512")
            }
        }
        for ev in events {
            guard isValidEventTopic(ev.topic) else {
                throw OwoCtlError.invalidParams("invalid event topic '\(ev.topic)'")
            }
            if ev.description.isEmpty || ev.description.count > 256 {
                throw OwoCtlError.invalidParams("event '\(ev.topic)' description length outside 1..=256")
            }
        }
        for layer in macroLayers {
            try layer.validate()
        }
    }
}

public struct RegisterParams: Codable, Sendable, Equatable {
    public let serviceId: String
    public let version: String
    public let pid: UInt32
    public let hostId: String?
    public let capabilities: [String]
    public let abilities: AbilityManifest

    enum CodingKeys: String, CodingKey {
        case serviceId = "service_id"
        case version
        case pid
        case hostId = "host_id"
        case capabilities
        case abilities
    }

    public init(
        serviceId: String,
        version: String,
        pid: UInt32,
        hostId: String? = "local",
        capabilities: [String],
        abilities: AbilityManifest
    ) {
        self.serviceId = serviceId
        self.version = version
        self.pid = pid
        self.hostId = hostId
        self.capabilities = capabilities
        self.abilities = abilities
    }

    public func validate() throws {
        guard isValidServiceId(serviceId) else {
            throw OwoCtlError.invalidParams("invalid service_id '\(serviceId)'")
        }
        if pid == 0 {
            throw OwoCtlError.invalidParams("register.pid must be >= 1")
        }
        try abilities.validate()
    }
}

public struct RegisterResult: Codable, Sendable, Equatable {
    public let registered: Bool
    public let serviceId: String
    public let registryRev: UInt64

    enum CodingKeys: String, CodingKey {
        case registered
        case serviceId = "service_id"
        case registryRev = "registry_rev"
    }

    public init(registered: Bool, serviceId: String, registryRev: UInt64) {
        self.registered = registered
        self.serviceId = serviceId
        self.registryRev = registryRev
    }
}

/// Request params for `service.discover` (alias `abilities.get`).
public struct ServiceDiscoverParams: Codable, Sendable, Equatable {
    public let serviceId: String?
    public let includeOffline: Bool

    enum CodingKeys: String, CodingKey {
        case serviceId = "service_id"
        case includeOffline = "include_offline"
    }

    public init(serviceId: String? = nil, includeOffline: Bool = false) {
        self.serviceId = serviceId
        self.includeOffline = includeOffline
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.serviceId = try c.decodeIfPresent(String.self, forKey: .serviceId)
        self.includeOffline = try c.decodeIfPresent(Bool.self, forKey: .includeOffline) ?? false
    }

    public func validate() throws {
        if let serviceId, !isValidServiceId(serviceId) {
            throw OwoCtlError.invalidParams("invalid service_id '\(serviceId)'")
        }
    }
}

/// Single product record returned inside `service.discover` responses.
public struct ProductAbilitiesRecord: Codable, Sendable, Equatable {
    public let serviceId: String
    public let version: String
    public let online: Bool
    public let pid: UInt32?
    public let capabilities: [String]
    public let abilities: AbilityManifest

    enum CodingKeys: String, CodingKey {
        case serviceId = "service_id"
        case version
        case online
        case pid
        case capabilities
        case abilities
    }

    public init(
        serviceId: String,
        version: String,
        online: Bool = true,
        pid: UInt32? = nil,
        capabilities: [String] = [],
        abilities: AbilityManifest = AbilityManifest()
    ) {
        self.serviceId = serviceId
        self.version = version
        self.online = online
        self.pid = pid
        self.capabilities = capabilities
        self.abilities = abilities
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.serviceId = try c.decode(String.self, forKey: .serviceId)
        self.version = try c.decode(String.self, forKey: .version)
        self.online = try c.decode(Bool.self, forKey: .online)
        self.pid = try c.decodeIfPresent(UInt32.self, forKey: .pid)
        self.capabilities = try c.decodeIfPresent([String].self, forKey: .capabilities) ?? []
        self.abilities = try c.decodeIfPresent(AbilityManifest.self, forKey: .abilities) ?? AbilityManifest()
    }

    public func validate() throws {
        guard isValidServiceId(serviceId) else {
            throw OwoCtlError.invalidParams("invalid service_id '\(serviceId)'")
        }
        if version.isEmpty || version.count > 64 {
            throw OwoCtlError.invalidParams("product '\(serviceId)' version length outside 1..=64")
        }
        if pid == 0 {
            throw OwoCtlError.invalidParams("product '\(serviceId)' pid must be >= 1")
        }
        if capabilities.count > 64 {
            throw OwoCtlError.invalidParams("product '\(serviceId)' capabilities exceeds maxItems 64")
        }
        try abilities.validate()
    }
}

/// Response result for `service.discover`.
public struct ServiceDiscoverResult: Codable, Sendable, Equatable {
    public let products: [ProductAbilitiesRecord]

    public init(products: [ProductAbilitiesRecord] = []) {
        self.products = products
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.products = try c.decodeIfPresent([ProductAbilitiesRecord].self, forKey: .products) ?? []
    }

    public func validate() throws {
        if products.count > 64 {
            throw OwoCtlError.invalidParams("service.discover products exceeds maxItems 64")
        }
        for product in products {
            try product.validate()
        }
    }
}

// MARK: - Service Call, Logging, State & Event DTOs

public struct ServiceCallParams: Codable, Sendable, Equatable {
    public let serviceId: String
    public let action: String
    public let arguments: [String: JSONValue]
    public let timeoutMs: UInt64?
    public let callStack: [String]
    public let deadlineUnixMs: UInt64?
    public let idempotencyKey: String?
    public let targetHost: String?
    public let approvalToken: String?

    enum CodingKeys: String, CodingKey {
        case serviceId = "service_id"
        case action
        case arguments
        case timeoutMs = "timeout_ms"
        case callStack = "call_stack"
        case deadlineUnixMs = "deadline_unix_ms"
        case idempotencyKey = "idempotency_key"
        case targetHost = "target_host"
        case approvalToken = "approval_token"
    }

    public init(
        serviceId: String,
        action: String,
        arguments: [String: JSONValue] = [:],
        timeoutMs: UInt64? = nil,
        callStack: [String] = [],
        deadlineUnixMs: UInt64? = nil,
        idempotencyKey: String? = nil,
        targetHost: String? = nil,
        approvalToken: String? = nil
    ) {
        self.serviceId = serviceId
        self.action = action
        self.arguments = arguments
        self.timeoutMs = timeoutMs
        self.callStack = callStack
        self.deadlineUnixMs = deadlineUnixMs
        self.idempotencyKey = idempotencyKey
        self.targetHost = targetHost
        self.approvalToken = approvalToken
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.serviceId = try c.decode(String.self, forKey: .serviceId)
        self.action = try c.decode(String.self, forKey: .action)
        self.arguments = try c.decodeIfPresent([String: JSONValue].self, forKey: .arguments) ?? [:]
        self.timeoutMs = try c.decodeIfPresent(UInt64.self, forKey: .timeoutMs)
        self.callStack = try c.decodeIfPresent([String].self, forKey: .callStack) ?? []
        self.deadlineUnixMs = try c.decodeIfPresent(UInt64.self, forKey: .deadlineUnixMs)
        self.idempotencyKey = try c.decodeIfPresent(String.self, forKey: .idempotencyKey)
        self.targetHost = try c.decodeIfPresent(String.self, forKey: .targetHost)
        self.approvalToken = try c.decodeIfPresent(String.self, forKey: .approvalToken)
    }

    /// Returns a copy carrying an auto-generated `idempotency_key` if one is not already set.
    public func withAutoIdempotencyKey(prefix: String) -> ServiceCallParams {
        if idempotencyKey != nil {
            return self
        }
        return ServiceCallParams(
            serviceId: serviceId,
            action: action,
            arguments: arguments,
            timeoutMs: timeoutMs,
            callStack: callStack,
            deadlineUnixMs: deadlineUnixMs,
            idempotencyKey: OwoIdempotency.generateKey(prefix: prefix),
            targetHost: targetHost,
            approvalToken: approvalToken
        )
    }

    public func validate() throws {
        guard isValidServiceId(serviceId) else {
            throw OwoCtlError.invalidParams("invalid service_id '\(serviceId)'")
        }
        guard action.utf8.count <= 64 && isLowerIdent(action) else {
            throw OwoCtlError.invalidParams("invalid service.call action '\(action)'")
        }
        if let ms = timeoutMs, ms < 100 || ms > 30_000 {
            throw OwoCtlError.invalidParams("timeout_ms \(ms) outside 100..=30000")
        }
        _ = try validateCallStack(callStack, targetService: serviceId)
        if deadlineUnixMs == 0 {
            throw OwoCtlError.invalidParams("deadline_unix_ms must be >= 1")
        }
        if let key = idempotencyKey {
            try OwoIdempotency.validateKey(key)
        }
        if let token = approvalToken, !isValidApprovalId(token) {
            throw OwoCtlError.invalidParams("invalid approval_token '\(token)'")
        }
    }
}

public enum LogLevel: String, Codable, Sendable, Equatable {
    case trace
    case debug
    case info
    case warn
    case error
    case off
}

public enum LogKind: String, Codable, Sendable, Equatable {
    case ptyIn = "pty_in"
    case ptyOut = "pty_out"
    case state
    case rpc
    case event
    case error
}

/// Input payload accepted by non-blocking `notify` `log.emit` matching `crates/owod/src/log_store.rs`.
public struct LogEmitParams: Codable, Sendable, Equatable {
    public let tsMs: UInt64?
    public let tsMonoNs: UInt64?
    public let level: LogLevel
    public let service: String
    public let sessionId: String?
    public let opId: String?
    public let kind: LogKind
    public let message: String
    public let payload: JSONValue

    enum CodingKeys: String, CodingKey {
        case tsMs = "ts_ms"
        case tsMonoNs = "ts_mono_ns"
        case level
        case service
        case sessionId = "session_id"
        case opId = "op_id"
        case kind
        case message
        case payload
    }

    public init(
        tsMs: UInt64? = nil,
        tsMonoNs: UInt64? = nil,
        level: LogLevel = .info,
        service: String,
        sessionId: String? = nil,
        opId: String? = nil,
        kind: LogKind = .event,
        message: String,
        payload: JSONValue = .object([:])
    ) {
        self.tsMs = tsMs
        self.tsMonoNs = tsMonoNs
        self.level = level
        self.service = service
        self.sessionId = sessionId
        self.opId = opId
        self.kind = kind
        self.message = message
        self.payload = payload
    }

    public func validate() throws {
        let svcLen = service.utf8.count
        if svcLen == 0 || svcLen > 64 {
            throw OwoCtlError.invalidParams("log.emit service length must be 1..=64")
        }
    }
}

/// Persisted/streamed record delivered on `log.subscribe`.
public struct LogRecord: Codable, Sendable, Equatable {
    public let seq: UInt64
    public let tsMs: UInt64
    public let tsMonoNs: UInt64
    public let level: LogLevel
    public let service: String
    public let sessionId: String?
    public let opId: String?
    public let kind: LogKind
    public let message: String
    public let payload: JSONValue

    enum CodingKeys: String, CodingKey {
        case seq
        case tsMs = "ts_ms"
        case tsMonoNs = "ts_mono_ns"
        case level
        case service
        case sessionId = "session_id"
        case opId = "op_id"
        case kind
        case message
        case payload
    }

    public init(
        seq: UInt64,
        tsMs: UInt64,
        tsMonoNs: UInt64,
        level: LogLevel,
        service: String,
        sessionId: String? = nil,
        opId: String? = nil,
        kind: LogKind,
        message: String,
        payload: JSONValue
    ) {
        self.seq = seq
        self.tsMs = tsMs
        self.tsMonoNs = tsMonoNs
        self.level = level
        self.service = service
        self.sessionId = sessionId
        self.opId = opId
        self.kind = kind
        self.message = message
        self.payload = payload
    }
}

public struct StateEntry: Codable, Sendable, Equatable {
    public let serviceId: String
    public let key: String
    public let summaryState: SummaryState?
    public let payload: [String: JSONValue]
    public let updatedAtUnixMs: UInt64
    public let hostId: String?

    enum CodingKeys: String, CodingKey {
        case serviceId = "service_id"
        case key
        case summaryState = "summary_state"
        case payload
        case updatedAtUnixMs = "updated_at_unix_ms"
        case hostId = "host_id"
    }

    public init(
        serviceId: String,
        key: String,
        summaryState: SummaryState? = nil,
        payload: [String: JSONValue] = [:],
        updatedAtUnixMs: UInt64,
        hostId: String? = nil
    ) {
        self.serviceId = serviceId
        self.key = key
        self.summaryState = summaryState
        self.payload = payload
        self.updatedAtUnixMs = updatedAtUnixMs
        self.hostId = hostId
    }
}

public struct StateWatchParams: Codable, Sendable, Equatable {
    public let serviceId: String?
    public let key: String?
    public let hostId: String?
    public let hubEpoch: UInt64?
    public let sinceSeq: UInt64?

    enum CodingKeys: String, CodingKey {
        case serviceId = "service_id"
        case key
        case hostId = "host_id"
        case hubEpoch = "hub_epoch"
        case sinceSeq = "since_seq"
    }

    public init(
        serviceId: String? = nil,
        key: String? = nil,
        hostId: String? = nil,
        hubEpoch: UInt64? = nil,
        sinceSeq: UInt64? = nil
    ) {
        self.serviceId = serviceId
        self.key = key
        self.hostId = hostId
        self.hubEpoch = hubEpoch
        self.sinceSeq = sinceSeq
    }
}

public struct StateWatchResult: Codable, Sendable, Equatable {
    public let subscribed: Bool
    public let snapshot: [StateEntry]
    public let hubEpoch: UInt64?
    public let seq: UInt64?

    enum CodingKeys: String, CodingKey {
        case subscribed
        case snapshot
        case hubEpoch = "hub_epoch"
        case seq
    }

    public init(subscribed: Bool, snapshot: [StateEntry], hubEpoch: UInt64? = nil, seq: UInt64? = nil) {
        self.subscribed = subscribed
        self.snapshot = snapshot
        self.hubEpoch = hubEpoch
        self.seq = seq
    }
}

public struct StateDeltaParams: Codable, Sendable, Equatable {
    public let serviceId: String
    public let key: String
    public let removed: Bool
    public let summaryState: SummaryState?
    public let payload: [String: JSONValue]?
    public let updatedAtUnixMs: UInt64
    public let hostId: String?
    public let hubEpoch: UInt64?
    public let seq: UInt64?
    public let originClientId: String?

    enum CodingKeys: String, CodingKey {
        case serviceId = "service_id"
        case key
        case removed
        case summaryState = "summary_state"
        case payload
        case updatedAtUnixMs = "updated_at_unix_ms"
        case hostId = "host_id"
        case hubEpoch = "hub_epoch"
        case seq
        case originClientId = "origin_client_id"
    }

    public init(
        serviceId: String,
        key: String,
        removed: Bool,
        summaryState: SummaryState? = nil,
        payload: [String: JSONValue]? = nil,
        updatedAtUnixMs: UInt64,
        hostId: String? = nil,
        hubEpoch: UInt64? = nil,
        seq: UInt64? = nil,
        originClientId: String? = nil
    ) {
        self.serviceId = serviceId
        self.key = key
        self.removed = removed
        self.summaryState = summaryState
        self.payload = payload
        self.updatedAtUnixMs = updatedAtUnixMs
        self.hostId = hostId
        self.hubEpoch = hubEpoch
        self.seq = seq
        self.originClientId = originClientId
    }
}

public struct EventEmitParams: Codable, Sendable, Equatable {
    public let topic: String
    public let sourceService: String
    public let payload: [String: JSONValue]
    public let hubEpoch: UInt64?
    public let seq: UInt64?

    enum CodingKeys: String, CodingKey {
        case topic
        case sourceService = "source_service"
        case payload
        case hubEpoch = "hub_epoch"
        case seq
    }

    public init(
        topic: String,
        sourceService: String,
        payload: [String: JSONValue],
        hubEpoch: UInt64? = nil,
        seq: UInt64? = nil
    ) {
        self.topic = topic
        self.sourceService = sourceService
        self.payload = payload
        self.hubEpoch = hubEpoch
        self.seq = seq
    }
}

public struct EventSubscribeParams: Codable, Sendable, Equatable {
    public let topics: [String]
    public let hubEpoch: UInt64?
    public let sinceSeq: UInt64?

    enum CodingKeys: String, CodingKey {
        case topics
        case hubEpoch = "hub_epoch"
        case sinceSeq = "since_seq"
    }

    public init(topics: [String], hubEpoch: UInt64? = nil, sinceSeq: UInt64? = nil) {
        self.topics = topics
        self.hubEpoch = hubEpoch
        self.sinceSeq = sinceSeq
    }

    public func validate() throws {
        if topics.isEmpty || topics.count > 32 {
            throw OwoCtlError.invalidParams("topics length must be 1..=32")
        }
        var seen = Set<String>()
        for topic in topics {
            guard isValidTopicPattern(topic) else {
                throw OwoCtlError.invalidParams("invalid topic pattern '\(topic)'")
            }
            if !seen.insert(topic).inserted {
                throw OwoCtlError.invalidParams("duplicate topic pattern '\(topic)'")
            }
        }
    }
}

public struct EventSubscribeResult: Codable, Sendable, Equatable {
    public let subscribed: [String]
    public let hubEpoch: UInt64?
    public let seq: UInt64?

    enum CodingKeys: String, CodingKey {
        case subscribed
        case hubEpoch = "hub_epoch"
        case seq
    }

    public init(subscribed: [String], hubEpoch: UInt64? = nil, seq: UInt64? = nil) {
        self.subscribed = subscribed
        self.hubEpoch = hubEpoch
        self.seq = seq
    }
}

// MARK: - In-Process Headless Inject Contract (`CHARTER.md` §9, `OwO-Workshop/owo-core#2`)

/// Complete 15-variant strictly in-process GUI/audio/hardware/clock input event matching `crates/owo-ctl/src/model.rs`.
public enum InjectEvent: Sendable, Equatable {
    /// Synthetic key-down transition with optional modifier names (`<= 8`).
    case keyDown(key: String, modifiers: [String])
    /// Synthetic key-up transition with optional modifier names (`<= 8`).
    case keyUp(key: String, modifiers: [String])
    /// Synthetic key tap repeated `count` (`1...16`) times.
    case keyTap(key: String, modifiers: [String], count: UInt8)
    /// Synthetic key hold lasting `durationMs` (`1...60_000`) milliseconds.
    case keyHold(key: String, modifiers: [String], durationMs: UInt64)
    /// Synthetic UTF-8 text input (`1...4_096` bytes, no NUL).
    case text(String)
    /// Synthetic pointer click at `(x, y)` (optionally resolving `targetId`, `count` in `1...16`, optional `meta` modifier).
    case pointerClick(x: Double, y: Double, button: String?, count: UInt8, targetId: String?, meta: Bool = false)
    /// Synthetic pointer button press at `(x, y)` (optionally resolving `targetId`).
    case pointerDown(x: Double, y: Double, button: String?, targetId: String?)
    /// Synthetic pointer move to finite coordinates `(x, y)`.
    case pointerMove(x: Double, y: Double)
    /// Synthetic pointer button release at `(x, y)`.
    case pointerUp(x: Double, y: Double, button: String?)
    /// Synthetic pointer hold at `(x, y)` for `durationMs` (`1...60_000`) milliseconds.
    case pointerHold(x: Double, y: Double, durationMs: UInt64, button: String?, targetId: String?)
    /// Synthetic scroll wheel delta `(dx, dy)` at `(x, y)`.
    case scroll(x: Double, y: Double, dx: Double, dy: Double)
    /// Synthetic file drop of `1...64` validated absolute file paths at `(x, y)`.
    case dropFiles(x: Double, y: Double, paths: [String], targetId: String?)
    /// Synthetic audio fixture path (validated absolute path, no URL schemes or `..`).
    case audioFixture(path: String)
    /// Synthetic hardware key state transition for `keyId` (valid state key).
    case hardwareKey(keyId: String, pressed: Bool)
    /// Deterministic virtual clock advance of `ms` (`1...3_600_000`) milliseconds.
    case advanceMs(ms: UInt64)

    /// Validates event bounds, printable fields, finite coordinates, and safe fixture paths.
    public func validate() throws {
        switch self {
        case .keyDown(let key, let mods), .keyUp(let key, let mods):
            try validateKeyInput(key: key, modifiers: mods)
        case .keyTap(let key, let mods, let count):
            if count == 0 || count > 16 {
                throw OwoCtlError.invalidParams("key_tap count must be 1..=16")
            }
            try validateKeyInput(key: key, modifiers: mods)
        case .keyHold(let key, let mods, let durationMs):
            if durationMs == 0 || durationMs > 60_000 {
                throw OwoCtlError.invalidParams("key_hold duration_ms must be 1..=60000")
            }
            try validateKeyInput(key: key, modifiers: mods)
        case .text(let value):
            guard !value.isEmpty, value.utf8.count <= 4_096 else {
                throw OwoCtlError.invalidParams("inject text length must be 1..=4096 bytes")
            }
            if value.utf8.contains(0) {
                throw OwoCtlError.invalidParams("inject text must not contain NUL bytes")
            }
        case .pointerClick(let x, let y, let button, let count, let targetId, _):
            try validateCoords(x: x, y: y)
            try validateButton(button)
            try validateTargetId(targetId)
            guard (1...16).contains(count) else {
                throw OwoCtlError.invalidParams("pointer_click count must be 1..=16")
            }
        case .pointerDown(let x, let y, let button, let targetId):
            try validateCoords(x: x, y: y)
            try validateButton(button)
            try validateTargetId(targetId)
        case .pointerMove(let x, let y):
            try validateCoords(x: x, y: y)
        case .pointerUp(let x, let y, let button):
            try validateCoords(x: x, y: y)
            try validateButton(button)
        case .pointerHold(let x, let y, let durationMs, let button, let targetId):
            try validateCoords(x: x, y: y)
            try validateButton(button)
            try validateTargetId(targetId)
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
            try validateTargetId(targetId)
            guard (1...64).contains(paths.count) else {
                throw OwoCtlError.invalidParams("drop_files paths must be 1..=64")
            }
            for p in paths {
                try validateSafeFilePath(p, requireAbsolute: true)
            }
        case .audioFixture(let path):
            try validateSafeFilePath(path, requireAbsolute: true)
        case .hardwareKey(let keyId, _):
            guard isValidStateKey(keyId) else {
                throw OwoCtlError.invalidParams("invalid hardware key_id '\(keyId)'")
            }
        case .advanceMs(let ms):
            if ms == 0 || ms > 3_600_000 {
                throw OwoCtlError.invalidParams("advance_ms must be 1..=3600000")
            }
        }
    }

    private func validateKeyInput(key: String, modifiers: [String]) throws {
        try validatePrintableField(key, field: "inject.key", maxLen: 64)
        if modifiers.count > 8 {
            throw OwoCtlError.invalidParams("inject modifiers exceeds 8")
        }
        for mod in modifiers {
            try validatePrintableField(mod, field: "inject.modifier", maxLen: 32)
        }
    }

    private func validateCoords(x: Double, y: Double) throws {
        guard x.isFinite, y.isFinite else {
            throw OwoCtlError.invalidParams("pointer coordinates must be finite")
        }
    }

    private func validateButton(_ button: String?) throws {
        guard let button else { return }
        guard button == "left" || button == "right" || button == "middle" else {
            throw OwoCtlError.invalidParams("unsupported pointer button '\(button)'")
        }
    }

    private func validateTargetId(_ targetId: String?) throws {
        if let targetId {
            try validatePrintableField(targetId, field: "target_id", maxLen: 128)
        }
    }
}

extension InjectEvent: Codable {
    private enum CodingKeys: String, CodingKey {
        case kind
        case key
        case modifiers
        case count
        case durationMs = "duration_ms"
        case text
        case x
        case y
        case dx
        case dy
        case button
        case paths
        case targetId = "target_id"
        case meta
        case path
        case keyId = "key_id"
        case pressed
        case ms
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
                x: try c.decode(Double.self, forKey: .x),
                y: try c.decode(Double.self, forKey: .y),
                button: try c.decodeIfPresent(String.self, forKey: .button),
                count: try c.decodeIfPresent(UInt8.self, forKey: .count) ?? 1,
                targetId: try c.decodeIfPresent(String.self, forKey: .targetId),
                meta: try c.decodeIfPresent(Bool.self, forKey: .meta) ?? false
            )
        case "pointer_down":
            self = .pointerDown(
                x: try c.decode(Double.self, forKey: .x),
                y: try c.decode(Double.self, forKey: .y),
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
                x: try c.decode(Double.self, forKey: .x),
                y: try c.decode(Double.self, forKey: .y),
                button: try c.decodeIfPresent(String.self, forKey: .button)
            )
        case "pointer_hold":
            self = .pointerHold(
                x: try c.decode(Double.self, forKey: .x),
                y: try c.decode(Double.self, forKey: .y),
                durationMs: try c.decode(UInt64.self, forKey: .durationMs),
                button: try c.decodeIfPresent(String.self, forKey: .button),
                targetId: try c.decodeIfPresent(String.self, forKey: .targetId)
            )
        case "scroll":
            self = .scroll(
                x: try c.decode(Double.self, forKey: .x),
                y: try c.decode(Double.self, forKey: .y),
                dx: try c.decode(Double.self, forKey: .dx),
                dy: try c.decode(Double.self, forKey: .dy)
            )
        case "drop_files":
            self = .dropFiles(
                x: try c.decode(Double.self, forKey: .x),
                y: try c.decode(Double.self, forKey: .y),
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
            self = .advanceMs(ms: try c.decode(UInt64.self, forKey: .ms))
        default:
            throw OwoCtlError.invalidParams("unsupported inject event kind '\(kind)'")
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
        case .pointerClick(let x, let y, let button, let count, let targetId, let meta):
            try c.encode("pointer_click", forKey: .kind)
            try c.encode(x, forKey: .x)
            try c.encode(y, forKey: .y)
            try c.encodeIfPresent(button, forKey: .button)
            try c.encode(count, forKey: .count)
            try c.encodeIfPresent(targetId, forKey: .targetId)
            if meta { try c.encode(meta, forKey: .meta) }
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
}

/// Batchable request wrapper for `<surface>.inject` (`CHARTER.md` §9).
public struct InjectBatchParams: Codable, Sendable, Equatable {
    public let surface: String?
    public let events: [InjectEvent]

    public init(surface: String? = "macros", events: [InjectEvent]) {
        self.surface = surface
        self.events = events
    }

    /// Validates optional surface ID (and optional exact match against `expectedSurface`) plus `1...256` events.
    public func validate(expectedSurface: String? = nil) throws {
        if let surface {
            guard isValidSurfaceId(surface) else {
                throw OwoCtlError.invalidParams("invalid surface id '\(surface)'")
            }
            if let expectedSurface, surface != expectedSurface {
                throw OwoCtlError.invalidParams("surface '\(surface)' does not match '\(expectedSurface)'")
            }
        }
        if events.isEmpty || events.count > 256 {
            throw OwoCtlError.invalidParams("inject events length must be 1..=256")
        }
        for ev in events {
            try ev.validate()
        }
    }
}

// MARK: - Component Manifest (`owo-component.json` v2)

public struct ComponentLaunchSpec: Codable, Sendable, Equatable {
    public let binRel: String?
    public let executableRel: String?
    public let bundleName: String?
    public let label: String?
    public let args: [String]?
    public let keepAlive: Bool?
    public let runAtLoad: Bool?
    public let onDemand: Bool?

    enum CodingKeys: String, CodingKey {
        case binRel = "bin_rel"
        case executableRel = "executable_rel"
        case bundleName = "bundle_name"
        case label
        case args
        case keepAlive = "keep_alive"
        case runAtLoad = "run_at_load"
        case onDemand = "on_demand"
    }
}

public struct ComponentManifest: Codable, Sendable, Equatable {
    public let schemaVersion: Int
    public let serviceId: String
    public let version: String
    public let name: String?
    public let description: String?
    public let transport: String?
    public let launch: ComponentLaunchSpec
    public let iconRel: String?
    public let hostId: String?

    enum CodingKeys: String, CodingKey {
        case schemaVersion = "schema_version"
        case serviceId = "service_id"
        case version
        case name
        case description
        case transport
        case launch
        case iconRel = "icon_rel"
        case hostId = "host_id"
    }

    /// Loads and fail-closed validates an `owo-component.json` v2 manifest from raw JSON data.
    public static func loadAndValidate(data: Data) throws -> ComponentManifest {
        guard let rawText = String(data: data, encoding: .utf8) else {
            throw OwoCtlError.invalidUtf8("owo-component.json is not valid UTF-8")
        }
        if let forbidden = findForbiddenAdr0002Token(in: rawText) {
            throw OwoCtlError.invalidParams("owo-component.json violates ADR-0002 (contains '\(forbidden)')")
        }
        let rawObj = try JSONDecoder().decode([String: JSONValue].self, from: data)
        if rawObj["direct_socket_path"] != nil || rawObj["unix_path"] != nil {
            throw OwoCtlError.invalidParams("owo-component.json forbids legacy direct_socket_path/unix_path")
        }
        let manifest: ComponentManifest
        do {
            manifest = try JSONDecoder().decode(ComponentManifest.self, from: data)
        } catch {
            throw OwoCtlError.invalidParams("failed to parse owo-component.json: \(error)")
        }
        try manifest.validate()
        return manifest
    }

    public func validate() throws {
        if schemaVersion != 2 {
            throw OwoCtlError.invalidParams("owo-component.json schema_version must be 2, got \(schemaVersion)")
        }
        guard isValidServiceId(serviceId) else {
            throw OwoCtlError.invalidParams("invalid service_id '\(serviceId)'")
        }
        _ = try ProtocolVersion(parsing: version)
        if let transport, transport != "unix" && transport != "owod" {
            throw OwoCtlError.invalidParams("invalid transport '\(transport)'")
        }
        if launch.binRel == nil && launch.executableRel == nil && launch.bundleName == nil {
            throw OwoCtlError.invalidParams("launch must specify bin_rel, executable_rel, or bundle_name")
        }
        if let binRel = launch.binRel, !isSafeRelativePath(binRel) {
            throw OwoCtlError.invalidParams("launch.bin_rel '\(binRel)' must be strictly prefix-relative")
        }
        if let execRel = launch.executableRel, !isSafeRelativePath(execRel) {
            throw OwoCtlError.invalidParams("launch.executable_rel '\(execRel)' must be strictly prefix-relative")
        }
        if let bundleName = launch.bundleName {
            let validBundle = bundleName.hasSuffix(".app")
                && !bundleName.contains("/")
                && !bundleName.contains("..")
                && bundleName.utf8.count <= 68
                && bundleName.utf8.first.map({ isAsciiLower($0) || isAsciiUpper($0) || isAsciiDigit($0) }) == true
            if !validBundle {
                throw OwoCtlError.invalidParams("launch.bundle_name '\(bundleName)' is invalid")
            }
        }
        if let label = launch.label {
            let bytes = Array(label.utf8)
            let validLabel = bytes.count >= 2 && bytes.count <= 64
                && (isAsciiLower(bytes[0]) || isAsciiDigit(bytes[0]))
                && bytes.dropFirst().allSatisfy { isAsciiLower($0) || isAsciiDigit($0) || $0 == UInt8(ascii: ".") || $0 == UInt8(ascii: "-") }
            if !validLabel {
                throw OwoCtlError.invalidParams("launch.label '\(label)' is invalid")
            }
        }
        if let iconRel {
            let hasIconExt = iconRel.hasSuffix(".svg") || iconRel.hasSuffix(".png")
            if !isSafeRelativePath(iconRel) || !hasIconExt {
                throw OwoCtlError.invalidParams("icon_rel '\(iconRel)' must be a prefix-relative .svg or .png path")
            }
        }
        if let args = launch.args {
            for arg in args {
                if arg.contains("..") {
                    throw OwoCtlError.invalidParams("launch.args entry '\(arg)' contains disallowed '..'")
                }
                if arg.lowercased().contains("http://") || arg.lowercased().contains("https://") {
                    throw OwoCtlError.invalidParams("launch.args entry '\(arg)' contains disallowed URL")
                }
            }
        }
    }
}

// MARK: - Config & State Publish DTOs (`config.get`, `config.set`, `state.publish`)

/// Maximum serialized UTF-8 byte size for `state.publish` payload (`crates/owo-ctl/src/model.rs`).
public let MAX_STATE_PAYLOAD_BYTES = 4_096

/// Validates a dotted `owod` config key (`^[a-z0-9][a-z0-9_.-]{0,127}$`, no trailing `.` or `..`).
public func isValidConfigKey(_ value: String) -> Bool {
    let bytes = Array(value.utf8)
    guard !bytes.isEmpty && bytes.count <= 128 else { return false }
    guard !value.hasSuffix("."), !value.contains("..") else { return false }
    guard isAsciiLower(bytes[0]) || isAsciiDigit(bytes[0]) else { return false }
    return bytes.dropFirst().allSatisfy { b in
        isAsciiLower(b) || isAsciiDigit(b) || b == UInt8(ascii: "_")
            || b == UInt8(ascii: ".") || b == UInt8(ascii: "-")
    }
}

/// Request params for `config.get`.
public struct ConfigGetParams: Codable, Sendable, Equatable {
    public let file: String?
    public let key: String?

    public init(file: String? = nil, key: String? = nil) {
        self.file = file
        self.key = key
    }

    public func validate() throws {
        if let key, !isValidConfigKey(key) {
            throw OwoCtlError.invalidParams("invalid config key '\(key)'")
        }
        if let file, file.isEmpty || file.utf8.count > 64 {
            throw OwoCtlError.invalidParams("invalid config file '\(file)'")
        }
    }
}

/// Single key/value mutation entry inside an atomic v2 `config.set` batch.
public struct ConfigSetEntry: Codable, Sendable, Equatable {
    public let key: String
    public let value: JSONValue

    public init(key: String, value: JSONValue) {
        self.key = key
        self.value = value
    }

    public func validate() throws {
        guard isValidConfigKey(key) else {
            throw OwoCtlError.invalidParams("invalid config key '\(key)'")
        }
    }
}

/// Request params for atomic v2 multi-key `config.set`.
public struct ConfigSetParams: Codable, Sendable, Equatable {
    public let entries: [ConfigSetEntry]
    public let clientId: String?
    public let expectedRev: UInt64?
    public let batchId: String?
    public let dryRun: Bool
    public let approvalToken: String?

    enum CodingKeys: String, CodingKey {
        case entries
        case clientId = "client_id"
        case expectedRev = "expected_rev"
        case batchId = "batch_id"
        case dryRun = "dry_run"
        case approvalToken = "approval_token"
    }

    public init(
        entries: [ConfigSetEntry],
        clientId: String? = nil,
        expectedRev: UInt64? = nil,
        batchId: String? = nil,
        dryRun: Bool = false,
        approvalToken: String? = nil
    ) {
        self.entries = entries
        self.clientId = clientId
        self.expectedRev = expectedRev
        self.batchId = batchId
        self.dryRun = dryRun
        self.approvalToken = approvalToken
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.entries = try c.decodeIfPresent([ConfigSetEntry].self, forKey: .entries) ?? []
        self.clientId = try c.decodeIfPresent(String.self, forKey: .clientId)
        self.expectedRev = try c.decodeIfPresent(UInt64.self, forKey: .expectedRev)
        self.batchId = try c.decodeIfPresent(String.self, forKey: .batchId)
        self.dryRun = try c.decodeIfPresent(Bool.self, forKey: .dryRun) ?? false
        self.approvalToken = try c.decodeIfPresent(String.self, forKey: .approvalToken)
    }

    public func validate() throws {
        if entries.isEmpty || entries.count > 128 {
            throw OwoCtlError.invalidParams("config.set entries length must be 1..=128")
        }
        if let clientId {
            try validatePrintableField(clientId, field: "client_id", maxLen: 128)
        }
        if let batchId {
            let bytes = Array(batchId.utf8)
            let validFirst = bytes.first.map { isAsciiLower($0) || isAsciiDigit($0) } ?? false
            let validRest = bytes.dropFirst().allSatisfy { b in
                isAsciiLower(b) || isAsciiDigit(b) || b == UInt8(ascii: "_") || b == UInt8(ascii: "-")
            }
            guard !bytes.isEmpty, bytes.count <= 64, validFirst, validRest else {
                throw OwoCtlError.invalidParams("invalid batch_id '\(batchId)'")
            }
        }
        if let token = approvalToken, !isValidApprovalId(token) {
            throw OwoCtlError.invalidParams("invalid approval_token '\(token)'")
        }
        var seen = Set<String>()
        seen.reserveCapacity(entries.count)
        for entry in entries {
            try entry.validate()
            if !seen.insert(entry.key).inserted {
                throw OwoCtlError.invalidParams("duplicate config.set entry key '\(entry.key)'")
            }
        }
    }
}

/// Request params for `state.publish` (`state.schema.json#/$defs/statePublishParams`).
public struct StatePublishParams: Codable, Sendable, Equatable {
    public let serviceId: String
    public let key: String
    public let summaryState: SummaryState?
    public let payload: [String: JSONValue]
    public let hostId: String?

    enum CodingKeys: String, CodingKey {
        case serviceId = "service_id"
        case key
        case summaryState = "summary_state"
        case payload
        case hostId = "host_id"
    }

    public init(
        serviceId: String,
        key: String,
        summaryState: SummaryState? = nil,
        payload: [String: JSONValue] = [:],
        hostId: String? = nil
    ) {
        self.serviceId = serviceId
        self.key = key
        self.summaryState = summaryState
        self.payload = payload
        self.hostId = hostId
    }

    public func validate() throws {
        guard isValidServiceId(serviceId) else {
            throw OwoCtlError.invalidParams("invalid service_id '\(serviceId)'")
        }
        guard isValidStateKey(key) else {
            throw OwoCtlError.invalidParams("invalid state key '\(key)'")
        }
        let encoded = try JSONValue.object(payload).encodeUTF8()
        if encoded.count > MAX_STATE_PAYLOAD_BYTES {
            throw OwoCtlError.frameTooLarge(len: encoded.count, max: MAX_STATE_PAYLOAD_BYTES)
        }
    }
}
