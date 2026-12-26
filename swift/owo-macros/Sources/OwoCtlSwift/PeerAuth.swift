import Darwin
import Foundation
import Security

/// Darwin `SOL_LOCAL` socket option level for `AF_UNIX` peer credentials (`<sys/un.h>`).
public let DARWIN_SOL_LOCAL: Int32 = 0

/// Darwin `LOCAL_PEERPID` (`0x002`) socket option.
public let DARWIN_LOCAL_PEERPID: Int32 = 0x002

/// Darwin `LOCAL_PEERTOKEN` (`0x006`) socket option returning 32-byte `audit_token_t`.
public let DARWIN_LOCAL_PEERTOKEN: Int32 = 0x006

/// Indices inside Darwin `audit_token_t.val[8]` matching `crates/owo-ctl/src/peer.rs`.
public let AUDIT_TOKEN_EUID_INDEX = 1
public let AUDIT_TOKEN_EGID_INDEX = 2
public let AUDIT_TOKEN_PID_INDEX = 5
public let AUDIT_TOKEN_PIDVERSION_INDEX = 7

/// Offline `SecCodeCheckValidity` flag (`kSecCSNoNetworkAccess = 1 << 29`).
private let SEC_CS_NO_NETWORK_ACCESS: UInt32 = 1 << 29
/// `kSecCodeSignatureAdhoc` (`0x0002`) bit inside `kSecCodeInfoFlags`.
private let SEC_CODE_SIGNATURE_ADHOC: UInt32 = 0x0002
private let SIGNING_CACHE_TTL_SECONDS: TimeInterval = 30.0
private let SIGNING_CACHE_MAX_ENTRIES = 64

/// 32-byte Darwin Mach `audit_token_t` (`unsigned int val[8]`).
public struct AuditToken: Sendable, Equatable, Hashable {
    public let words: [UInt32]

    /// Sentinel invalid Mach `audit_token_t` (`[UInt32.max; 8]`) that MUST always be rejected.
    public static let invalidSentinel = AuditToken(unchecked: Array(repeating: UInt32.max, count: 8))

    /// All-zero sentinel that MUST always be rejected.
    public static let zero = AuditToken(unchecked: Array(repeating: 0, count: 8))

    public init(words: [UInt32]) throws {
        guard words.count == 8 else {
            throw OwoCtlError.peerAuth("audit_token_t requires exactly 8 UInt32 words, got \(words.count)")
        }
        self.words = words
    }

    private init(unchecked words: [UInt32]) {
        self.words = words
    }

    public var isAllZero: Bool { words.allSatisfy { $0 == 0 } }
    public var isInvalidSentinel: Bool { self == Self.invalidSentinel }

    public var euid: UInt32 { words[AUDIT_TOKEN_EUID_INDEX] }
    public var egid: UInt32 { words[AUDIT_TOKEN_EGID_INDEX] }
    public var pid: Int32 { Int32(bitPattern: words[AUDIT_TOKEN_PID_INDEX]) }
    public var pidversion: Int32 { Int32(bitPattern: words[AUDIT_TOKEN_PIDVERSION_INDEX]) }

    /// Native-endian 32-byte representation suitable for `kSecGuestAttributeAudit`.
    public var rawData: Data {
        var bytes = Data(capacity: 8 * MemoryLayout<UInt32>.size)
        for word in words {
            var native = word
            withUnsafeBytes(of: &native) { bytes.append(contentsOf: $0) }
        }
        return bytes
    }
}

/// Code-signing identity attributes inspected offline via macOS `Security.framework`,
/// mirroring `crates/owo-ctl/src/peer.rs::PeerCodeSigningIdentity`.
public struct PeerCodeSigningIdentity: Sendable, Equatable, Codable {
    public let signingIdentifier: String?
    public let teamIdentifier: String?
    public let isAdhoc: Bool
    public let isValid: Bool

    public init(
        signingIdentifier: String?,
        teamIdentifier: String?,
        isAdhoc: Bool,
        isValid: Bool
    ) {
        self.signingIdentifier = signingIdentifier
        self.teamIdentifier = teamIdentifier
        self.isAdhoc = isAdhoc
        self.isValid = isValid
    }

    private enum CodingKeys: String, CodingKey {
        case signingIdentifier = "signing_identifier"
        case teamIdentifier = "team_identifier"
        case isAdhoc = "is_adhoc"
        case isValid = "is_valid"
    }
}

/// Verified kernel credentials bound to an `AF_UNIX` connection.
public struct VerifiedPeer: Sendable, Equatable {
    public let euid: UInt32
    public let egid: UInt32
    public let pid: Int32
    public let pidversion: Int32
    public let auditToken: AuditToken
    public let codeSigning: PeerCodeSigningIdentity?

    public init(
        euid: UInt32,
        egid: UInt32,
        pid: Int32,
        pidversion: Int32,
        auditToken: AuditToken,
        codeSigning: PeerCodeSigningIdentity? = nil
    ) {
        self.euid = euid
        self.egid = egid
        self.pid = pid
        self.pidversion = pidversion
        self.auditToken = auditToken
        self.codeSigning = codeSigning
    }
}

/// Policy knobs controlling kernel and `Security.framework` peer authentication checks.
public struct PeerAuthPolicy: Sendable, Equatable {
    public let allowLaunchdActivation: Bool
    public let verifyCodeSigning: Bool
    public let requiredTeamId: String?

    public init(
        allowLaunchdActivation: Bool = true,
        verifyCodeSigning: Bool = false,
        requiredTeamId: String? = nil
    ) {
        self.allowLaunchdActivation = allowLaunchdActivation
        self.verifyCodeSigning = verifyCodeSigning
        self.requiredTeamId = requiredTeamId
    }

    /// Default client policy: permissive in `DEBUG`; enforces offline `Security.framework`
    /// verification in release builds (`#if !DEBUG`), inferring Team ID from self Developer ID
    /// signature and failing closed on mismatch or missing Team ID.
    public static var clientDefault: PeerAuthPolicy {
        #if DEBUG
        return PeerAuthPolicy(
            allowLaunchdActivation: true,
            verifyCodeSigning: false,
            requiredTeamId: nil
        )
        #else
        return PeerAuthPolicy(
            allowLaunchdActivation: true,
            verifyCodeSigning: true,
            requiredTeamId: nil
        )
        #endif
    }

    /// Default strict server policy (never accepts `launchd` UID 0).
    public static var serverDefault: PeerAuthPolicy {
        #if DEBUG
        return PeerAuthPolicy(
            allowLaunchdActivation: false,
            verifyCodeSigning: false,
            requiredTeamId: nil
        )
        #else
        return PeerAuthPolicy(
            allowLaunchdActivation: false,
            verifyCodeSigning: true,
            requiredTeamId: nil
        )
        #endif
    }
}

/// Verified outcome of a macOS `launchd` socket-activation peer policy check.
public enum LaunchdActivationOutcome: Sendable, Equatable {
    case directSameUid
    case coldLaunchd
    case warmHandoff
}

/// Returns `true` iff `(peerUid, peerPid)` identifies macOS `launchd` (UID 0, PID 1).
public func isLaunchdSocketActivationPeer(peerUid: UInt32, peerPid: Int32) -> Bool {
    peerUid == 0 && peerPid == 1
}

/// Validates a 32-byte `AuditToken` against all-zero / `INVALID_AUDIT_TOKEN` sentinels
/// and cross-checks its decoded `euid`, optional `egid`, and optional `pid`.
public func validateAuditTokenFields(
    _ token: AuditToken,
    expectedEuid: UInt32,
    expectedEgid: UInt32? = nil,
    expectedPid: Int32? = nil
) throws {
    if token.isAllZero {
        throw OwoCtlError.peerAuth("rejected all-zero LOCAL_PEERTOKEN audit token")
    }
    if token.isInvalidSentinel {
        throw OwoCtlError.peerAuth("rejected INVALID_AUDIT_TOKEN ([UInt32.max; 8])")
    }
    if token.euid != expectedEuid {
        throw OwoCtlError.peerUidMismatch(peerUid: token.euid, expectedUid: expectedEuid)
    }
    if let egid = expectedEgid, token.egid != egid {
        throw OwoCtlError.peerAuth(
            "LOCAL_PEERTOKEN egid \(token.egid) does not match getpeereid egid \(egid)"
        )
    }
    let tokenPidRaw = token.words[AUDIT_TOKEN_PID_INDEX]
    if tokenPidRaw == 0 || tokenPidRaw > UInt32(Int32.max) {
        throw OwoCtlError.peerAuth("LOCAL_PEERTOKEN contains invalid pid \(tokenPidRaw)")
    }
    if let expectedPid {
        if expectedPid <= 0 || tokenPidRaw != UInt32(expectedPid) {
            throw OwoCtlError.peerAuth(
                "LOCAL_PEERTOKEN pid \(tokenPidRaw) does not match LOCAL_PEERPID \(expectedPid)"
            )
        }
    }
}

/// Pure fail-closed `Security.framework` code-signing & Team-ID policy evaluation,
/// mirroring `crates/owo-ctl/src/peer.rs::validate_peer_code_signing`.
public func validatePeerCodeSigning(
    selfIdentity: PeerCodeSigningIdentity,
    peerIdentity: PeerCodeSigningIdentity,
    requiredTeamId: String? = nil
) throws {
    guard selfIdentity.isValid else {
        throw OwoCtlError.peerAuth("current process code signature is invalid")
    }
    guard peerIdentity.isValid else {
        throw OwoCtlError.peerAuth("rejected peer with invalid or untrusted code signature")
    }
    guard let signingId = peerIdentity.signingIdentifier, !signingId.isEmpty else {
        throw OwoCtlError.peerAuth("rejected unsigned peer without kSecCodeInfoIdentifier")
    }

    let explicitTeam = requiredTeamId.flatMap { $0.isEmpty ? nil : $0 }
    let selfTeam: String? = if !selfIdentity.isAdhoc {
        selfIdentity.teamIdentifier.flatMap { $0.isEmpty ? nil : $0 }
    } else {
        nil
    }
    let expectedTeam = explicitTeam ?? selfTeam

    if let team = expectedTeam {
        if peerIdentity.isAdhoc {
            throw OwoCtlError.peerAuth(
                "rejected ad-hoc peer against Developer ID build (expected team \(team))"
            )
        }
        let peerTeam = peerIdentity.teamIdentifier.flatMap { $0.isEmpty ? nil : $0 }
        guard peerTeam == team else {
            throw OwoCtlError.peerAuth(
                "rejected peer team identifier \(String(describing: peerTeam)) (expected \(team))"
            )
        }
    } else if !selfIdentity.isAdhoc {
        throw OwoCtlError.peerAuth(
            "current signed process lacks a Developer ID team identifier (fail-closed)"
        )
    }
}

/// Pure validation helper matching `crates/owo-ctl/src/peer.rs::validate_launchd_activation_peer`.
public func validateLaunchdActivationPeer(
    peerUid: UInt32,
    peerGid: UInt32,
    peerPid: Int32,
    expectedUid: UInt32,
    auditToken: AuditToken,
    allowLaunchdActivation: Bool
) throws -> LaunchdActivationOutcome {
    if peerUid == expectedUid {
        try validateAuditTokenFields(
            auditToken,
            expectedEuid: expectedUid,
            expectedEgid: peerGid,
            expectedPid: peerPid
        )
        return .directSameUid
    }
    if allowLaunchdActivation && peerUid == 0 {
        if isLaunchdSocketActivationPeer(peerUid: peerUid, peerPid: peerPid) {
            try validateAuditTokenFields(
                auditToken,
                expectedEuid: 0,
                expectedEgid: peerGid,
                expectedPid: peerPid
            )
            return .coldLaunchd
        } else if peerPid > 1 {
            try validateAuditTokenFields(
                auditToken,
                expectedEuid: expectedUid,
                expectedEgid: nil,
                expectedPid: peerPid
            )
            return .warmHandoff
        }
    }
    throw OwoCtlError.peerUidMismatch(peerUid: peerUid, expectedUid: expectedUid)
}

private final class PeerSigningCache: @unchecked Sendable {
    private let lock = NSLock()
    private var selfIdentity: PeerCodeSigningIdentity?
    private var entries: [AuditToken: (timestamp: TimeInterval, identity: PeerCodeSigningIdentity)] = [:]

    func lookupSelf() -> PeerCodeSigningIdentity? {
        lock.lock()
        defer { lock.unlock() }
        return selfIdentity
    }

    func storeSelf(_ identity: PeerCodeSigningIdentity) {
        guard identity.isValid else { return }
        lock.lock()
        selfIdentity = identity
        lock.unlock()
    }

    func lookup(_ token: AuditToken, now: TimeInterval) -> PeerCodeSigningIdentity? {
        lock.lock()
        defer { lock.unlock() }
        if let entry = entries[token], now - entry.timestamp <= SIGNING_CACHE_TTL_SECONDS {
            return entry.identity
        }
        entries = entries.filter { now - $0.value.timestamp <= SIGNING_CACHE_TTL_SECONDS }
        return nil
    }

    func store(_ token: AuditToken, identity: PeerCodeSigningIdentity, now: TimeInterval) {
        lock.lock()
        defer { lock.unlock() }
        if entries.count >= SIGNING_CACHE_MAX_ENTRIES {
            entries.removeAll(keepingCapacity: true)
        }
        entries[token] = (now, identity)
    }
}

/// Queries Darwin kernel peer credentials (`getpeereid` + `LOCAL_PEERPID` + `LOCAL_PEERTOKEN`)
/// and optional offline `Security.framework` code-signing / Team-ID validation.
public enum PeerAuthenticator {
    private static let signingCache = PeerSigningCache()

    /// Inspects the current process's offline code-signing identity via `SecCodeCopySelf`.
    /// Valid self identities are cached for the lifetime of the process to avoid repeated
    /// `Security.framework` XPC checks on every connection.
    public static func querySelfCodeSigning() throws -> PeerCodeSigningIdentity {
        if let cached = signingCache.lookupSelf() {
            return cached
        }
        var selfCode: SecCode?
        let status = SecCodeCopySelf(SecCSFlags(), &selfCode)
        guard status == errSecSuccess, let code = selfCode else {
            throw OwoCtlError.peerAuth("SecCodeCopySelf failed with OSStatus \(status)")
        }
        let identity = try inspectSecCode(code)
        signingCache.storeSelf(identity)
        return identity
    }

    /// Inspects a connected peer's offline code-signing identity via `SecCodeCopyGuestWithAttributes`
    /// keyed by its 32-byte Darwin `audit_token_t`.
    public static func queryPeerCodeSigning(auditToken: AuditToken) throws -> PeerCodeSigningIdentity {
        let now = ProcessInfo.processInfo.systemUptime
        if let cached = signingCache.lookup(auditToken, now: now) {
            return cached
        }

        let attributes: [CFString: Any] = [kSecGuestAttributeAudit: auditToken.rawData]
        var guestCode: SecCode?
        let status = SecCodeCopyGuestWithAttributes(
            nil,
            attributes as CFDictionary,
            SecCSFlags(),
            &guestCode
        )
        guard status == errSecSuccess, let guest = guestCode else {
            throw OwoCtlError.peerAuth(
                "SecCodeCopyGuestWithAttributes failed with OSStatus \(status)"
            )
        }
        let identity = try inspectSecCode(guest)
        signingCache.store(auditToken, identity: identity, now: now)
        return identity
    }

    private static func inspectSecCode(_ code: SecCode) throws -> PeerCodeSigningIdentity {
        let validStatus = SecCodeCheckValidity(
            code,
            SecCSFlags(rawValue: SEC_CS_NO_NETWORK_ACCESS),
            nil
        )
        let isValid = (validStatus == errSecSuccess)

        var staticCode: SecStaticCode?
        let staticStatus = SecCodeCopyStaticCode(code, SecCSFlags(), &staticCode)
        guard staticStatus == errSecSuccess, let resolvedStatic = staticCode else {
            throw OwoCtlError.peerAuth("SecCodeCopyStaticCode failed with OSStatus \(staticStatus)")
        }

        var infoDict: CFDictionary?
        let infoStatus = SecCodeCopySigningInformation(
            resolvedStatic,
            SecCSFlags(rawValue: kSecCSSigningInformation),
            &infoDict
        )
        guard infoStatus == errSecSuccess, let dict = infoDict as? [String: Any] else {
            throw OwoCtlError.peerAuth(
                "SecCodeCopySigningInformation failed with OSStatus \(infoStatus)"
            )
        }

        let signingIdentifier = dict[kSecCodeInfoIdentifier as String] as? String
        let teamIdentifier = dict[kSecCodeInfoTeamIdentifier as String] as? String
        let flags = (dict[kSecCodeInfoFlags as String] as? NSNumber)?.uint32Value ?? 0
        let isAdhoc = (flags & SEC_CODE_SIGNATURE_ADHOC) != 0

        return PeerCodeSigningIdentity(
            signingIdentifier: signingIdentifier,
            teamIdentifier: teamIdentifier,
            isAdhoc: isAdhoc,
            isValid: isValid
        )
    }

    /// Strict server-side verification (`peer_euid == geteuid()`; never accepts `launchd` UID 0).
    public static func verifyServerPeer(
        fd: Int32,
        policy: PeerAuthPolicy = .serverDefault
    ) throws -> VerifiedPeer {
        let serverPolicy = PeerAuthPolicy(
            allowLaunchdActivation: false,
            verifyCodeSigning: policy.verifyCodeSigning,
            requiredTeamId: policy.requiredTeamId
        )
        return try verifyPeerInternal(fd: fd, policy: serverPolicy)
    }

    /// Client-side verification on a pre-verified `0600` user-owned socket, supporting cold
    /// `launchd` (`uid == 0, pid == 1`) and warm handoff (`uid == 0, pid > 1`, `token.euid == geteuid()`).
    public static func verifyClientPeer(
        fd: Int32,
        policy: PeerAuthPolicy = .clientDefault
    ) throws -> VerifiedPeer {
        try verifyPeerInternal(fd: fd, policy: policy)
    }

    private static func verifyPeerInternal(
        fd: Int32,
        policy: PeerAuthPolicy
    ) throws -> VerifiedPeer {
        var peerUid: uid_t = 0
        var peerGid: gid_t = 0
        if Darwin.getpeereid(fd, &peerUid, &peerGid) != 0 {
            throw peerSyscallError(context: "getpeereid()", code: errno)
        }

        let expectedUid = Darwin.geteuid()

        var peerPid: pid_t = 0
        var pidLen = socklen_t(MemoryLayout<pid_t>.size)
        let pidRc = withUnsafeMutablePointer(to: &peerPid) { ptr in
            Darwin.getsockopt(fd, DARWIN_SOL_LOCAL, DARWIN_LOCAL_PEERPID, ptr, &pidLen)
        }
        if pidRc != 0 {
            throw peerSyscallError(context: "LOCAL_PEERPID", code: errno)
        }
        if Int(pidLen) != MemoryLayout<pid_t>.size || peerPid <= 0 {
            throw OwoCtlError.peerAuth("LOCAL_PEERPID returned invalid pid \(peerPid)")
        }

        var rawToken = Array<UInt32>(repeating: 0, count: 8)
        var tokenLen = socklen_t(8 * MemoryLayout<UInt32>.size)
        let tokenRc = rawToken.withUnsafeMutableBytes { buf in
            Darwin.getsockopt(
                fd,
                DARWIN_SOL_LOCAL,
                DARWIN_LOCAL_PEERTOKEN,
                buf.baseAddress,
                &tokenLen
            )
        }
        if tokenRc != 0 {
            throw peerSyscallError(context: "mandatory LOCAL_PEERTOKEN", code: errno)
        }
        if Int(tokenLen) != 8 * MemoryLayout<UInt32>.size {
            throw OwoCtlError.peerAuth(
                "mandatory LOCAL_PEERTOKEN returned unexpected length \(tokenLen)"
            )
        }

        let auditToken = try AuditToken(words: rawToken)
        let outcome = try validateLaunchdActivationPeer(
            peerUid: peerUid,
            peerGid: peerGid,
            peerPid: peerPid,
            expectedUid: expectedUid,
            auditToken: auditToken,
            allowLaunchdActivation: policy.allowLaunchdActivation
        )

        let codeSigning: PeerCodeSigningIdentity?
        switch outcome {
        case .coldLaunchd:
            // Cold launchd (PID 1) holds the pre-verified 0600 socket until `owod` accepts;
            // OwoCtlClient enforces post-handshake re-verification including code signing.
            codeSigning = nil
        case .directSameUid, .warmHandoff:
            if policy.verifyCodeSigning {
                let selfIdentity = try querySelfCodeSigning()
                let peerIdentity = try queryPeerCodeSigning(auditToken: auditToken)
                try validatePeerCodeSigning(
                    selfIdentity: selfIdentity,
                    peerIdentity: peerIdentity,
                    requiredTeamId: policy.requiredTeamId
                )
                codeSigning = peerIdentity
            } else {
                codeSigning = nil
            }
        }

        switch outcome {
        case .directSameUid, .coldLaunchd:
            return VerifiedPeer(
                euid: peerUid,
                egid: peerGid,
                pid: peerPid,
                pidversion: auditToken.pidversion,
                auditToken: auditToken,
                codeSigning: codeSigning
            )
        case .warmHandoff:
            return VerifiedPeer(
                euid: expectedUid,
                egid: auditToken.egid,
                pid: peerPid,
                pidversion: auditToken.pidversion,
                auditToken: auditToken,
                codeSigning: codeSigning
            )
        }
    }

    private static func peerSyscallError(context: String, code: Int32) -> OwoCtlError {
        let message = String(cString: Darwin.strerror(code))
        if code == ENOTCONN || code == ECONNRESET || code == EPIPE {
            return .ioError(context: context, code: code, message: message)
        }
        return .peerAuth("\(context) failed (errno=\(code)): \(message)")
    }
}
