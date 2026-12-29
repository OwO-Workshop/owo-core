import Foundation

/// Canonical stable `owo-ctl` v2 wire error codes matching `crates/owo-ctl/src/error.rs`.
public enum ErrorCode: String, Codable, Sendable, Equatable, Hashable {
    case invalidFrame = "INVALID_FRAME"
    case frameTooLarge = "FRAME_TOO_LARGE"
    case jsonDepthExceeded = "JSON_DEPTH_EXCEEDED"
    case invalidUtf8 = "INVALID_UTF8"
    case handshakeRequired = "HANDSHAKE_REQUIRED"
    case unsupportedVersion = "UNSUPPORTED_VERSION"
    case methodNotFound = "METHOD_NOT_FOUND"
    case invalidParams = "INVALID_PARAMS"
    case unauthorized = "UNAUTHORIZED"
    case ptyAncestryDenied = "PTY_ANCESTRY_DENIED"
    case policyDenied = "POLICY_DENIED"
    case approvalRequired = "APPROVAL_REQUIRED"
    case secretRejected = "SECRET_REJECTED"
    case rateLimited = "RATE_LIMITED"
    case tooManyInflight = "TOO_MANY_INFLIGHT"
    case slowConsumer = "SLOW_CONSUMER"
    case timeout = "TIMEOUT"
    case unavailable = "UNAVAILABLE"
    case conflict = "CONFLICT"
    case lockedByHuman = "LOCKED_BY_HUMAN"
    case cycleDetected = "CYCLE_DETECTED"
    case cancelled = "CANCELLED"
    case forbidden = "FORBIDDEN"
    case unsupportedTransport = "UNSUPPORTED_TRANSPORT"
    case internalError = "INTERNAL_ERROR"
}

/// Wire error payload returned in failed (`"ok": false`) `owo-ctl` responses.
public struct ErrorObject: Codable, Sendable, Equatable, Error {
    public let code: ErrorCode
    public let message: String
    public let retryable: Bool
    public let approvalId: String?
    public let data: [String: JSONValue]?

    enum CodingKeys: String, CodingKey {
        case code
        case message
        case retryable
        case approvalId = "approval_id"
        case data
    }

    public init(
        code: ErrorCode,
        message: String,
        retryable: Bool = false,
        approvalId: String? = nil,
        data: [String: JSONValue]? = nil
    ) {
        self.code = code
        self.message = message
        self.retryable = retryable
        self.approvalId = approvalId
        self.data = data
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.code = try container.decode(ErrorCode.self, forKey: .code)
        self.message = try container.decode(String.self, forKey: .message)
        self.retryable = try container.decodeIfPresent(Bool.self, forKey: .retryable) ?? false
        self.approvalId = try container.decodeIfPresent(String.self, forKey: .approvalId)
        self.data = try container.decodeIfPresent([String: JSONValue].self, forKey: .data)
    }

    public func validate() throws {
        let byteLen = message.utf8.count
        if byteLen == 0 || byteLen > 1024 {
            throw OwoCtlError.invalidParams("error.message length must be 1..=1024 bytes")
        }
        if let approvalId, !isValidApprovalId(approvalId) {
            throw OwoCtlError.invalidParams("invalid approval_id format: \(approvalId)")
        }
    }
}

/// Validates `^apr_[0-9a-f]{16,64}$`.
public func isValidApprovalId(_ value: String) -> Bool {
    guard value.hasPrefix("apr_") else { return false }
    let hex = value.dropFirst(4)
    guard hex.count >= 16 && hex.count <= 64 else { return false }
    return hex.utf8.allSatisfy { b in
        (b >= UInt8(ascii: "0") && b <= UInt8(ascii: "9"))
            || (b >= UInt8(ascii: "a") && b <= UInt8(ascii: "f"))
    }
}

/// Unified fail-closed error type for `OwoCtlSwift`.
public enum OwoCtlError: Error, Sendable, Equatable, CustomStringConvertible {
    case invalidFrame(String)
    case frameTooLarge(len: Int, max: Int)
    case jsonDepthExceeded(maxDepth: Int)
    case invalidUtf8(String)
    case handshakeRequired
    case unsupportedVersion(String)
    case invalidParams(String)
    case invalidPath(path: String, reason: String)
    case symlinkRefused(String)
    case insecurePermissions(path: String, mode: UInt32, uid: UInt32, expectedUid: UInt32, reason: String)
    case peerAuth(String)
    case peerUidMismatch(peerUid: UInt32, expectedUid: UInt32)
    case cycleDetected(String)
    case timeout(String)
    case remoteError(ErrorObject)
    case ioError(context: String, code: Int32, message: String)

    public var errorCode: ErrorCode {
        switch self {
        case .invalidFrame: return .invalidFrame
        case .frameTooLarge: return .frameTooLarge
        case .jsonDepthExceeded: return .jsonDepthExceeded
        case .invalidUtf8: return .invalidUtf8
        case .handshakeRequired: return .handshakeRequired
        case .unsupportedVersion: return .unsupportedVersion
        case .invalidParams, .invalidPath: return .invalidParams
        case .symlinkRefused, .insecurePermissions, .peerAuth, .peerUidMismatch: return .unauthorized
        case .cycleDetected: return .cycleDetected
        case .timeout: return .timeout
        case .remoteError(let obj): return obj.code
        case .ioError: return .unavailable
        }
    }

    public var description: String {
        switch self {
        case .invalidFrame(let msg): return "INVALID_FRAME: \(msg)"
        case .frameTooLarge(let len, let max): return "FRAME_TOO_LARGE: \(len) bytes exceeds max \(max)"
        case .jsonDepthExceeded(let maxDepth): return "JSON_DEPTH_EXCEEDED: exceeded depth \(maxDepth)"
        case .invalidUtf8(let msg): return "INVALID_UTF8: \(msg)"
        case .handshakeRequired: return "HANDSHAKE_REQUIRED: hello handshake must complete first"
        case .unsupportedVersion(let msg): return "UNSUPPORTED_VERSION: \(msg)"
        case .invalidParams(let msg): return "INVALID_PARAMS: \(msg)"
        case .invalidPath(let path, let reason): return "INVALID_PATH (\(path)): \(reason)"
        case .symlinkRefused(let path): return "SYMLINK_REFUSED: refused to follow symlink at \(path)"
        case .insecurePermissions(let path, let mode, let uid, let expectedUid, let reason):
            return "INSECURE_PERMISSIONS (\(path), mode=\(String(mode, radix: 8)), uid=\(uid), expected=\(expectedUid)): \(reason)"
        case .peerAuth(let msg): return "PEER_AUTH: \(msg)"
        case .peerUidMismatch(let peerUid, let expectedUid):
            return "PEER_UID_MISMATCH: peer uid \(peerUid) != expected \(expectedUid)"
        case .cycleDetected(let msg): return "CYCLE_DETECTED: \(msg)"
        case .timeout(let msg): return "TIMEOUT: \(msg)"
        case .remoteError(let obj): return "\(obj.code.rawValue): \(obj.message)"
        case .ioError(let context, let code, let message):
            return "IO_ERROR (\(context), errno=\(code)): \(message)"
        }
    }
}
