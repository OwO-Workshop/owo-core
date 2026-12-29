import CryptoKit
import Darwin
import Foundation

/// Default maximum retained entries in [`IdempotencyTable`].
public let DEFAULT_IDEMPOTENCY_CAPACITY = 1_024

/// Default monotonic TTL (`5 min`) for completed [`IdempotencyTable`] entries.
public let DEFAULT_IDEMPOTENCY_TTL_MS: UInt64 = 300_000

/// Canonical `StateTable` key suffix for live applied config revision telemetry (`<service_id>.applied_config`).
public let APPLIED_CONFIG_STATE_SUFFIX = "applied_config"

/// Maximum length of sanitized `config_apply_error` published in `StateTable` (`<= 4 KiB`).
public let MAX_CONFIG_APPLY_ERROR_BYTES = 512

/// Maximum length of a wire `idempotency_key` (`owo-ctl` v2 contract).
public let MAX_IDEMPOTENCY_KEY_LEN = 128

/// Returns monotonic uptime milliseconds (`CLOCK_UPTIME_RAW`), matching Rust `UptimeClock`.
public func monotonicUptimeMs() -> UInt64 {
    clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1_000_000
}

// MARK: - Canonical JSON & SHA-256 Argument Digests

public enum CanonicalJSON {
    /// Serializes `value` into deterministic compact UTF-8 JSON with object keys sorted by UTF-8 bytes.
    public static func encodeBytes(_ value: JSONValue) throws -> Data {
        var out: [UInt8] = []
        out.reserveCapacity(128)
        try appendCanonical(value, to: &out)
        return Data(out)
    }

    /// Computes the canonical 64-character lowercase SHA-256 hex digest of `arguments`,
    /// byte-for-byte identical to Rust `owo_ctl::canonical_args_digest`.
    public static func argsDigest(_ arguments: [String: JSONValue]) throws -> String {
        let bytes = try encodeBytes(.object(arguments))
        let digest = SHA256.hash(data: bytes)
        return digest.map { String(format: "%02x", $0) }.joined()
    }

    private static func appendCanonical(_ value: JSONValue, to out: inout [UInt8]) throws {
        switch value {
        case .null:
            out.append(contentsOf: [0x6E, 0x75, 0x6C, 0x6C])
        case .bool(true):
            out.append(contentsOf: [0x74, 0x72, 0x75, 0x65])
        case .bool(false):
            out.append(contentsOf: [0x66, 0x61, 0x6C, 0x73, 0x65])
        case .int(let v):
            JSONValue.appendInt64(v, to: &out)
        case .uint(let v):
            JSONValue.appendUInt64(v, to: &out)
        case .double(let v):
            guard v.isFinite else {
                throw OwoCtlError.invalidFrame("Non-finite floating point JSON number is disallowed")
            }
            out.append(contentsOf: String(v).utf8)
        case .string(let s):
            JSONValue.appendEscapedString(s, to: &out)
        case .array(let items):
            out.append(0x5B)
            for (idx, item) in items.enumerated() {
                if idx > 0 { out.append(0x2C) }
                try appendCanonical(item, to: &out)
            }
            out.append(0x5D)
        case .object(let dict):
            let sortedKeys = dict.keys.sorted { lhs, rhs in
                lhs.utf8.lexicographicallyPrecedes(rhs.utf8)
            }
            out.append(0x7B)
            for (idx, k) in sortedKeys.enumerated() {
                if idx > 0 { out.append(0x2C) }
                JSONValue.appendEscapedString(k, to: &out)
                out.append(0x3A)
                if let v = dict[k] {
                    try appendCanonical(v, to: &out)
                }
            }
            out.append(0x7D)
        }
    }
}

// MARK: - Caller Idempotency Key Generation & Validation

private final class AtomicSequenceBox: @unchecked Sendable {
    private let lock = NSLock()
    private var nextValue: UInt64 = 1

    func next() -> UInt64 {
        lock.withLock {
            let value = nextValue
            nextValue &+= 1
            return value
        }
    }
}

public enum OwoIdempotency {
    private static let sequence = AtomicSequenceBox()

    /// Generates a unique printable-ASCII `idempotency_key` (`<= 128` bytes):
    /// `ik_<sanitized_prefix>_<pid>_<unix_ms_hex>_<seq_hex>`.
    public static func generateKey(prefix: String) -> String {
        var clean = String()
        clean.reserveCapacity(min(prefix.utf8.count, 32))
        for b in prefix.utf8 {
            if clean.utf8.count >= 32 { break }
            let isAlphaNum = (b >= 0x30 && b <= 0x39)
                || (b >= 0x41 && b <= 0x5A)
                || (b >= 0x61 && b <= 0x7A)
            if isAlphaNum || b == 0x2D || b == 0x5F {
                let lower = (b >= 0x41 && b <= 0x5A) ? (b &+ 32) : b
                clean.append(Character(UnicodeScalar(lower)))
            } else {
                clean.append("_")
            }
        }
        if clean.isEmpty {
            clean = "op"
        }
        let pid = max(Int32(Darwin.getpid()), 1)
        let tsMs = UInt64(max(0, Int64(Date().timeIntervalSince1970 * 1000.0)))
        let seq = sequence.next()
        let key = "ik_\(clean)_\(pid)_\(String(tsMs, radix: 16))_\(String(seq, radix: 16))"
        if key.utf8.count <= MAX_IDEMPOTENCY_KEY_LEN {
            return key
        }
        return String(key.prefix(MAX_IDEMPOTENCY_KEY_LEN))
    }

    /// Validates a wire `idempotency_key` (`1..=128` printable ASCII bytes, no control or non-ASCII bytes).
    public static func validateKey(_ key: String) throws {
        let utf8 = key.utf8
        if utf8.isEmpty || utf8.count > MAX_IDEMPOTENCY_KEY_LEN
            || utf8.contains(where: { $0 < 0x20 || $0 > 0x7E })
        {
            throw OwoCtlError.invalidParams(
                "invalid idempotency_key: expected 1..=128 printable ASCII bytes"
            )
        }
    }
}

// MARK: - Kernel-Stamped Caller Identity & Inbound Forwarded Service Call

/// Kernel-verified caller identity stamped by `owod` on every forwarded `service.call`.
public struct OwoCallerIdentity: Codable, Sendable, Equatable, Hashable {
    public let pid: Int32?
    public let serviceId: String?
    public let role: PeerRole?

    enum CodingKeys: String, CodingKey {
        case pid
        case serviceId = "service_id"
        case role
    }

    public init(pid: Int32? = nil, serviceId: String? = nil, role: PeerRole? = nil) {
        self.pid = pid
        self.serviceId = serviceId
        self.role = role
    }

    /// Returns a stable canonical string keying `(role, service_id)` across reconnects and
    /// cross-process same-UID CLI retries (omitting ephemeral OS PID, `F-08`).
    public func canonicalKey() -> String {
        let roleText: String
        switch role {
        case .client: roleText = "client"
        case .product: roleText = "product"
        case nil: roleText = "unknown"
        }
        let svc = serviceId ?? "-"
        return "\(roleText):\(svc)"
    }
}

/// Typed inbound `service.call` payload forwarded by `owod` to the owning product daemon.
public struct ForwardedServiceCall: Codable, Sendable, Equatable {
    public let serviceId: String
    public let action: String
    public let arguments: [String: JSONValue]
    public let timeoutMs: UInt64?
    public let callStack: [String]
    public let deadlineUnixMs: UInt64?
    public let idempotencyKey: String?
    public let targetHost: String?
    public let approvalToken: String?
    public let callerPid: Int32?
    public let callerServiceId: String?
    public let callerRole: PeerRole?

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
        case callerPid = "caller_pid"
        case callerServiceId = "caller_service_id"
        case callerRole = "caller_role"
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
        approvalToken: String? = nil,
        callerPid: Int32? = nil,
        callerServiceId: String? = nil,
        callerRole: PeerRole? = nil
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
        self.callerPid = callerPid
        self.callerServiceId = callerServiceId
        self.callerRole = callerRole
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
        self.callerPid = try c.decodeIfPresent(Int32.self, forKey: .callerPid)
        self.callerServiceId = try c.decodeIfPresent(String.self, forKey: .callerServiceId)
        self.callerRole = try c.decodeIfPresent(PeerRole.self, forKey: .callerRole)
    }

    /// Parses and validates an inbound `service.call` parameter dictionary.
    public static func fromParamsMap(_ params: [String: JSONValue]) throws -> ForwardedServiceCall {
        if let argsVal = params["arguments"] {
            switch argsVal {
            case .null, .object:
                break
            default:
                throw OwoCtlError.invalidParams("service.call arguments must be a JSON object")
            }
        }
        var normalized = params
        if case .null = normalized["arguments"] {
            normalized["arguments"] = .object([:])
        }
        let parsed = try decodeFromJSONObject(ForwardedServiceCall.self, from: normalized)
        try parsed.validate()
        return parsed
    }

    public func validate() throws {
        guard isValidServiceId(serviceId) else {
            throw OwoCtlError.invalidParams("invalid service_id '\(serviceId)'")
        }
        let actionBytes = Array(action.utf8)
        let actionValid = !actionBytes.isEmpty
            && actionBytes.count <= 64
            && (actionBytes[0] >= 0x61 && actionBytes[0] <= 0x7A)
            && actionBytes.dropFirst().allSatisfy { b in
                (b >= 0x61 && b <= 0x7A) || (b >= 0x30 && b <= 0x39) || b == 0x5F
            }
        guard actionValid else {
            throw OwoCtlError.invalidParams("invalid service.call action '\(action)'")
        }
        if let key = idempotencyKey {
            try OwoIdempotency.validateKey(key)
        }
        if let token = approvalToken, !isValidApprovalId(token) {
            throw OwoCtlError.invalidParams("invalid approval_token '\(token)'")
        }
    }

    public func callerIdentity() -> OwoCallerIdentity {
        OwoCallerIdentity(pid: callerPid, serviceId: callerServiceId, role: callerRole)
    }
}

// MARK: - Bounded Monotonic-TTL Owner Idempotency Table

private struct IdempotencyCompositeKey: Hashable, Sendable {
    let callerKey: String
    let action: String
    let idempotencyKey: String
}

private enum IdempotencyEntryState: Sendable {
    case inFlight
    case completedOk([String: JSONValue])
    case completedErr(ErrorObject)
}

private struct IdempotencyEntry: Sendable {
    let argsDigest: String
    var insertedAtMs: UInt64
    var state: IdempotencyEntryState
}

public struct IdempotencyReservation: Sendable, Equatable {
    fileprivate let key: IdempotencyCompositeKey
    fileprivate let argsDigest: String
}

public enum IdempotencyDecision: Sendable, Equatable {
    case execute(IdempotencyReservation)
    case replayOk([String: JSONValue])
    case replayErr(ErrorObject)
    case inFlight(ErrorObject)
    case conflict(ErrorObject)
}

/// Thread-safe bounded, monotonic-TTL owner deduplication and reconciliation table.
public final class IdempotencyTable: @unchecked Sendable {
    private let lock = NSLock()
    private let capacity: Int
    private let ttlMs: UInt64
    private var entries: [IdempotencyCompositeKey: IdempotencyEntry] = [:]
    private var order: [IdempotencyCompositeKey] = []

    public init(
        capacity: Int = DEFAULT_IDEMPOTENCY_CAPACITY,
        ttlMs: UInt64 = DEFAULT_IDEMPOTENCY_TTL_MS
    ) {
        self.capacity = max(capacity, 1)
        self.ttlMs = ttlMs
    }

    public var count: Int {
        lock.withLock { entries.count }
    }

    public var isEmpty: Bool {
        lock.withLock { entries.isEmpty }
    }

    public func pruneExpired(nowMonoMs: UInt64) {
        lock.withLock {
            pruneExpiredLocked(nowMonoMs: nowMonoMs)
        }
    }

    public func begin(
        caller: OwoCallerIdentity,
        action: String,
        idempotencyKey: String,
        arguments: [String: JSONValue],
        nowMonoMs: UInt64
    ) -> IdempotencyDecision {
        let digest: String
        do {
            digest = try CanonicalJSON.argsDigest(arguments)
        } catch {
            return .conflict(ErrorObject(
                code: .invalidParams,
                message: "failed to canonicalize service.call arguments: \(error)"
            ))
        }

        return lock.withLock {
            pruneExpiredLocked(nowMonoMs: nowMonoMs)
            let key = IdempotencyCompositeKey(
                callerKey: caller.canonicalKey(),
                action: action,
                idempotencyKey: idempotencyKey
            )

            if let existing = entries[key] {
                if existing.argsDigest != digest {
                    return .conflict(ErrorObject(
                        code: .conflict,
                        message: "idempotency_key '\(idempotencyKey)' was already used for '\(action)' with different arguments",
                        retryable: false,
                        data: [
                            "reason": .string("idempotency_args_mismatch"),
                            "idempotency_key": .string(idempotencyKey),
                        ]
                    ))
                }
                switch existing.state {
                case .inFlight:
                    return .inFlight(ErrorObject(
                        code: .conflict,
                        message: "operation '\(action)' with idempotency_key '\(idempotencyKey)' is already in flight",
                        retryable: true,
                        data: ["reason": .string("idempotency_in_flight")]
                    ))
                case .completedOk(let res):
                    return .replayOk(res)
                case .completedErr(let err):
                    return .replayErr(err)
                }
            }

            evictOneIfFullLocked()
            entries[key] = IdempotencyEntry(
                argsDigest: digest,
                insertedAtMs: nowMonoMs,
                state: .inFlight
            )
            order.append(key)
            return .execute(IdempotencyReservation(key: key, argsDigest: digest))
        }
    }

    public func completeOk(
        _ reservation: IdempotencyReservation,
        result: [String: JSONValue],
        nowMonoMs: UInt64
    ) {
        lock.withLock {
            if var existing = entries[reservation.key] {
                existing.insertedAtMs = nowMonoMs
                existing.state = .completedOk(result)
                entries[reservation.key] = existing
            } else {
                evictOneIfFullLocked()
                entries[reservation.key] = IdempotencyEntry(
                    argsDigest: reservation.argsDigest,
                    insertedAtMs: nowMonoMs,
                    state: .completedOk(result)
                )
                order.append(reservation.key)
            }
        }
    }

    public func completeErr(
        _ reservation: IdempotencyReservation,
        error: ErrorObject,
        nowMonoMs: UInt64
    ) {
        if error.retryable
            || error.code == .approvalRequired
            || error.code == .timeout
            || error.code == .unavailable
        {
            abort(reservation)
            return
        }
        lock.withLock {
            if var existing = entries[reservation.key] {
                existing.insertedAtMs = nowMonoMs
                existing.state = .completedErr(error)
                entries[reservation.key] = existing
            }
        }
    }

    public func abort(_ reservation: IdempotencyReservation) {
        lock.withLock {
            if entries.removeValue(forKey: reservation.key) != nil {
                order.removeAll { $0 == reservation.key }
            }
        }
    }

    /// Runs `handler` with full idempotency deduplication when `call.idempotencyKey` is present.
    /// Does NOT hold the table lock while `handler` executes so nested host RPCs cannot deadlock.
    public func runCall(
        _ call: ForwardedServiceCall,
        nowMonoMs: UInt64 = monotonicUptimeMs(),
        handler: (ForwardedServiceCall) -> Result<[String: JSONValue], ErrorObject>
    ) -> Result<[String: JSONValue], ErrorObject> {
        guard let key = call.idempotencyKey else {
            return handler(call)
        }
        switch begin(
            caller: call.callerIdentity(),
            action: call.action,
            idempotencyKey: key,
            arguments: call.arguments,
            nowMonoMs: nowMonoMs
        ) {
        case .replayOk(let res):
            return .success(res)
        case .replayErr(let err), .inFlight(let err), .conflict(let err):
            return .failure(err)
        case .execute(let reservation):
            let outcome = handler(call)
            switch outcome {
            case .success(let res):
                completeOk(reservation, result: res, nowMonoMs: nowMonoMs)
                return .success(res)
            case .failure(let err):
                completeErr(reservation, error: err, nowMonoMs: nowMonoMs)
                return .failure(err)
            }
        }
    }

    private func pruneExpiredLocked(nowMonoMs: UInt64) {
        if ttlMs == 0 {
            entries = entries.filter { _, entry in
                if case .inFlight = entry.state { return true }
                return false
            }
            order.removeAll { entries[$0] == nil }
            return
        }
        entries = entries.filter { _, entry in
            if case .inFlight = entry.state { return true }
            let age = nowMonoMs >= entry.insertedAtMs ? (nowMonoMs - entry.insertedAtMs) : 0
            return age < ttlMs
        }
        order.removeAll { entries[$0] == nil }
    }

    private func evictOneIfFullLocked() {
        guard entries.count >= capacity else { return }
        if let idx = order.firstIndex(where: { key in
            guard let entry = entries[key] else { return true }
            if case .inFlight = entry.state { return false }
            return true
        }) {
            let victim = order.remove(at: idx)
            entries.removeValue(forKey: victim)
        }
        // Never evict active `.inFlight` reservations (`F-13`).
    }
}

// MARK: - Live `applied_config_rev` StateTable Publication Tracker

/// Returns the canonical `StateTable` key for a product's applied config revision
/// (`"<service_id>.applied_config"`).
public func appliedConfigStateKey(serviceId: String) -> String {
    "\(serviceId).\(APPLIED_CONFIG_STATE_SUFFIX)"
}

/// Tracks a product's last successfully applied `config_rev` separately from failed reload attempts
/// so saved `config_rev` vs live running behavior drift is observable in `StateTable`.
public struct ConfigApplyTracker: Sendable, Equatable {
    public private(set) var appliedConfigRev: UInt64?
    public private(set) var failedConfigRev: UInt64?
    public private(set) var configApplyError: String?

    public init() {
        self.appliedConfigRev = nil
        self.failedConfigRev = nil
        self.configApplyError = nil
    }

    @discardableResult
    public mutating func recordApplied(rev: UInt64) -> [String: JSONValue] {
        if let prev = appliedConfigRev {
            appliedConfigRev = max(prev, rev)
        } else {
            appliedConfigRev = rev
        }
        failedConfigRev = nil
        configApplyError = nil
        return payloadMap()
    }

    /// Advances `appliedConfigRev` for an unrelated config change ONLY when no
    /// `configApplyError` is active (`H5` / `Ponytail #8`), returning `true` if updated.
    @discardableResult
    public mutating func recordUnrelatedRevIfClean(rev: UInt64) -> Bool {
        guard configApplyError == nil else { return false }
        if let prev = appliedConfigRev {
            appliedConfigRev = max(prev, rev)
        } else {
            appliedConfigRev = rev
        }
        return true
    }

    @discardableResult
    public mutating func recordApplyError(
        attemptedRev: UInt64?,
        errorMessage: String
    ) -> [String: JSONValue] {
        failedConfigRev = attemptedRev
        configApplyError = Self.sanitizeSingleLineError(errorMessage, maxBytes: MAX_CONFIG_APPLY_ERROR_BYTES)
        return payloadMap()
    }

    public func payloadMap() -> [String: JSONValue] {
        var payload: [String: JSONValue] = [:]
        if let rev = appliedConfigRev {
            payload["applied_config_rev"] = .uint(rev)
        } else {
            payload["applied_config_rev"] = .null
        }
        if let err = configApplyError {
            payload["config_apply_error"] = .string(err)
        }
        if let failedRev = failedConfigRev {
            payload["failed_config_rev"] = .uint(failedRev)
        }
        return payload
    }

    public func statePublishParams(
        serviceId: String,
        hostId: String? = nil
    ) throws -> StatePublishParams {
        let params = StatePublishParams(
            serviceId: serviceId,
            key: appliedConfigStateKey(serviceId: serviceId),
            summaryState: nil,
            payload: payloadMap(),
            hostId: hostId
        )
        try params.validate()
        return params
    }

    private static func sanitizeSingleLineError(_ raw: String, maxBytes: Int) -> String {
        var result = String()
        var byteCount = 0
        let scalars = Array(raw.unicodeScalars)
        var i = 0
        while i < scalars.count {
            let s = scalars[i]
            // Strip ANSI CSI (`ESC [ ... final`) and OSC (`ESC ] ... BEL/ST`) escape sequences.
            if s.value == 0x1B, i + 1 < scalars.count {
                let next = scalars[i + 1].value
                if next == 0x5B { // CSI '['
                    i += 2
                    while i < scalars.count && !(0x40...0x7E).contains(scalars[i].value) {
                        i += 1
                    }
                    if i < scalars.count { i += 1 }
                    continue
                } else if next == 0x5D { // OSC ']'
                    i += 2
                    while i < scalars.count {
                        if scalars[i].value == 0x07 {
                            i += 1
                            break
                        }
                        if scalars[i].value == 0x1B, i + 1 < scalars.count, scalars[i + 1].value == 0x5C {
                            i += 2
                            break
                        }
                        i += 1
                    }
                    continue
                }
            }
            let mapped: UnicodeScalar = (s.value < 0x20 || s.value == 0x7F) ? " " : s
            let scalarLen = mapped.utf8.count
            if byteCount + scalarLen > maxBytes { break }
            result.unicodeScalars.append(mapped)
            byteCount += scalarLen
            i += 1
        }
        let trimmed = result.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? "config apply failed" : trimmed
    }
}

// MARK: - Hardened Pillar 5 Local Approval Store (`BR-04`)

/// Hardened (`0700` dir, `0600` file, `O_NOFOLLOW`, `dirfd`+`openat`+`renameat`) local owner
/// Pillar 5 approval store matching `owo_ctl::approve_pending_record`.
public enum OwoApprovalStore {
    private static let maxRecordBytes = 16 * 1024

    /// Derives `<hub_root>/approvals` from a connected `owod.sock` path (`<home>/global/run/owod.sock`
    /// -> `<home>/global/approvals`; isolated temp hub `<dir>/owod.sock` -> `<dir>/approvals`).
    public static func approvalsDir(forSocketPath socketPath: String?) -> URL {
        if let socketPath, !socketPath.isEmpty {
            let sockURL = URL(fileURLWithPath: socketPath, isDirectory: false)
            let parent = sockURL.deletingLastPathComponent()
            if parent.lastPathComponent == "run" {
                return parent.deletingLastPathComponent().appendingPathComponent("approvals", isDirectory: true)
            }
            return parent.appendingPathComponent("approvals", isDirectory: true)
        }
        let env = ProcessInfo.processInfo.environment
        if let owoHome = env["OWO_HOME"], !owoHome.isEmpty {
            return URL(fileURLWithPath: owoHome, isDirectory: true)
                .appendingPathComponent("global/approvals", isDirectory: true)
        }
        return FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent(".owo/global/approvals", isDirectory: true)
    }

    /// Transitions a `pending` Pillar 5 approval record `<approvalsDir>/<approvalId>.json` to
    /// `approved` using `O_DIRECTORY | O_NOFOLLOW` `dirfd`, `openat`, and atomic `renameat`.
    public static func approvePendingRecord(
        approvalsDir: URL,
        approvalId: String
    ) throws {
        guard isValidApprovalId(approvalId) else {
            throw OwoCtlError.invalidParams("invalid approval_id '\(approvalId)'")
        }
        let dirFd = Darwin.open(
            approvalsDir.path,
            O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC
        )
        guard dirFd >= 0 else {
            throw OwoCtlError.ioError(
                context: "open approvals dir",
                code: errno,
                message: String(cString: strerror(errno))
            )
        }
        defer { Darwin.close(dirFd) }

        var dirStat = stat()
        guard Darwin.fstat(dirFd, &dirStat) == 0 else {
            throw OwoCtlError.ioError(
                context: "fstat approvals dir",
                code: errno,
                message: String(cString: strerror(errno))
            )
        }
        let uid = Darwin.geteuid()
        guard dirStat.st_uid == uid, (dirStat.st_mode & 0o077) == 0 else {
            throw OwoCtlError.peerAuth("approvals directory must be owned by current UID with mode 0700")
        }

        let filename = "\(approvalId).json"
        let fileFd = Darwin.openat(dirFd, filename, O_RDONLY | O_NOFOLLOW | O_CLOEXEC)
        guard fileFd >= 0 else {
            throw OwoCtlError.ioError(
                context: "openat approval record",
                code: errno,
                message: String(cString: strerror(errno))
            )
        }
        defer { Darwin.close(fileFd) }

        var fileStat = stat()
        guard Darwin.fstat(fileFd, &fileStat) == 0 else {
            throw OwoCtlError.ioError(
                context: "fstat approval record",
                code: errno,
                message: String(cString: strerror(errno))
            )
        }
        guard (fileStat.st_mode & S_IFMT) == S_IFREG,
              fileStat.st_uid == uid,
              (fileStat.st_mode & 0o077) == 0,
              fileStat.st_size <= maxRecordBytes
        else {
            throw OwoCtlError.peerAuth("approval record failed regular-file / 0600 / size checks")
        }

        var rawData = Data()
        var buf = [UInt8](repeating: 0, count: 4096)
        while true {
            let n = Darwin.read(fileFd, &buf, buf.count)
            if n < 0 {
                throw OwoCtlError.ioError(
                    context: "read approval record",
                    code: errno,
                    message: String(cString: strerror(errno))
                )
            }
            if n == 0 { break }
            if rawData.count + n > maxRecordBytes {
                throw OwoCtlError.invalidFrame("approval record exceeded 16 KiB limit")
            }
            rawData.append(buf, count: n)
        }

        var record = try JSONDecoder().decode([String: JSONValue].self, from: rawData)
        guard record["status"]?.stringValue == "pending" else {
            throw OwoCtlError.invalidParams("approval record '\(approvalId)' is not pending")
        }
        record["status"] = .string("approved")

        let encoded = try JSONEncoder().encode(record)
        let tmpName = ".\(approvalId).\(Darwin.getpid()).\(UUID().uuidString.prefix(8)).tmp"
        let tmpFd = Darwin.openat(
            dirFd,
            tmpName,
            O_CREAT | O_EXCL | O_WRONLY | O_NOFOLLOW | O_CLOEXEC,
            0o600
        )
        guard tmpFd >= 0 else {
            throw OwoCtlError.ioError(
                context: "openat approval tmp",
                code: errno,
                message: String(cString: strerror(errno))
            )
        }
        var writeOk = false
        defer {
            Darwin.close(tmpFd)
            if !writeOk {
                _ = Darwin.unlinkat(dirFd, tmpName, 0)
            }
        }
        try encoded.withUnsafeBytes { rawBuf in
            guard let base = rawBuf.baseAddress else { return }
            var written = 0
            while written < encoded.count {
                let n = Darwin.write(tmpFd, base.advanced(by: written), encoded.count - written)
                if n <= 0 {
                    throw OwoCtlError.ioError(
                        context: "write approval tmp",
                        code: errno,
                        message: String(cString: strerror(errno))
                    )
                }
                written += n
            }
        }
        _ = Darwin.fsync(tmpFd)
        guard Darwin.renameat(dirFd, tmpName, dirFd, filename) == 0 else {
            throw OwoCtlError.ioError(
                context: "renameat approval record",
                code: errno,
                message: String(cString: strerror(errno))
            )
        }
        writeOk = true
    }

    private static func isValidApprovalId(_ value: String) -> Bool {
        guard value.hasPrefix("apr_") else { return false }
        let suffix = value.dropFirst(4)
        guard (16...64).contains(suffix.count) else { return false }
        return suffix.utf8.allSatisfy { b in
            (0x30...0x39).contains(b) || (0x61...0x66).contains(b)
        }
    }
}
