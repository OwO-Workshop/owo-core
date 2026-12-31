import Foundation

/// Injectable RPC seam for `owod.sock` control calls (`service.call`, `state.publish`).
public protocol OwoSpeakRPCTransport: Sendable {
    /// Sends a single `owo-ctl` request and returns the decoded JSON result object, throwing on transport or remote error.
    func sendRequest(method: String, params: [String: JSONValue]) throws -> [String: JSONValue]
}

/// Configuration for the Tier 3 `overlay` OLED lease (`CHARTER.md` §6, `ttl_ms <= 60_000`, `audio_policy: "mute"`).
public struct OverlayLeaseConfig: Sendable, Equatable {
    public let tier: UInt8
    public let layer: String
    public let owner: String
    public let ttlMs: UInt64
    public let audioPolicy: String
    public let renewAheadMs: UInt64

    public init(
        ttlMs: UInt64 = SpeakConstants.defaultOverlayTTLMs,
        owner: String = SpeakConstants.serviceID,
        renewAheadMs: UInt64 = 5_000
    ) throws {
        guard (1...SpeakConstants.maxOverlayTTLMs).contains(ttlMs) else {
            throw HardMuteError.invalidTTL(ttlMs)
        }
        guard isValidServiceId(owner) else {
            throw HardMuteError.invalidOwner(owner)
        }
        self.tier = 3
        self.layer = "overlay"
        self.owner = owner
        self.ttlMs = ttlMs
        self.audioPolicy = "mute"
        self.renewAheadMs = min(renewAheadMs, ttlMs / 2)
    }
}

/// Active Tier 3 `overlay` lease handle returned by `owo-hw-broker`.
public struct ActiveOverlayLease: Sendable, Equatable {
    public let leaseId: String
    public let tier: UInt8
    public let layer: String
    public let audioPolicy: String
    public let acquiredAtMs: UInt64
    public let ttlMs: UInt64
    public let expiresAtMs: UInt64

    public init(
        leaseId: String,
        tier: UInt8 = 3,
        layer: String = "overlay",
        audioPolicy: String = "mute",
        acquiredAtMs: UInt64,
        ttlMs: UInt64
    ) {
        self.leaseId = leaseId
        self.tier = tier
        self.layer = layer
        self.audioPolicy = audioPolicy
        self.acquiredAtMs = acquiredAtMs
        self.ttlMs = ttlMs
        let (sum, overflow) = acquiredAtMs.addingReportingOverflow(ttlMs)
        self.expiresAtMs = overflow ? UInt64.max : sum
    }

    public func isValidContract() -> Bool {
        !leaseId.isEmpty
            && tier == 3
            && layer == "overlay"
            && audioPolicy == "mute"
            && (1...SpeakConstants.maxOverlayTTLMs).contains(ttlMs)
    }
}

/// Errors from Tier 3 OLED overlay lease and fail-closed hard-mute enforcement.
public enum HardMuteError: Error, Sendable, Equatable, CustomStringConvertible {
    case invalidTTL(UInt64)
    case invalidOwner(String)
    case leaseAcquisitionFailed(String)
    case hardMuteEnforcementFailed(target: String, reason: String)

    public var description: String {
        switch self {
        case .invalidTTL(let ttl):
            return "Tier 3 overlay lease ttl_ms \(ttl) must be in 1..=\(SpeakConstants.maxOverlayTTLMs)"
        case .invalidOwner(let owner):
            return "Invalid Tier 3 overlay lease owner '\(owner)'"
        case .leaseAcquisitionFailed(let reason):
            return "Failed to acquire Tier 3 overlay lease on hw: \(reason)"
        case .hardMuteEnforcementFailed(let target, let reason):
            return "Fail-closed hard-mute failed on \(target): \(reason)"
        }
    }
}

/// Control-plane broker seam for `owo-hw-broker` (`service_id = "hw"`) and `OwO Mux` (`service_id = "mux"`).
public protocol HardwareOverlayBroker: Sendable {
    func acquireOverlayLease(
        config: OverlayLeaseConfig,
        title: String,
        activeTarget: String?,
        nowMs: UInt64,
        context: CallContext?
    ) throws -> ActiveOverlayLease

    func renewOverlayLease(
        leaseId: String,
        config: OverlayLeaseConfig,
        nowMs: UInt64,
        context: CallContext?
    ) throws -> ActiveOverlayLease

    func releaseOverlayLease(leaseId: String, owner: String) throws
    func drawOverlay(leaseId: String, commands: [[String: JSONValue]]) throws

    func setMuxHardMute(muted: Bool, reason: String, context: CallContext?) throws
    func setHardwareHardMute(muted: Bool, reason: String, context: CallContext?) throws
    func publishAudioMuteState(muted: Bool, reason: String, leaseId: String?) throws
}

public extension HardwareOverlayBroker {
    func drawOverlay(leaseId: String, commands: [[String: JSONValue]]) throws {}
}

/// Pure `600x450` RGB565 OLED HUD renderer for `hw.draw` while OwO Speak holds a Tier 3 overlay lease.
public enum SpeakHardwareOledRenderer {
    public static let width: Int = 600
    public static let height: Int = 450

    public static func rgb565(r: UInt8, g: UInt8, b: UInt8) -> UInt16 {
        (UInt16(r & 0xF8) << 8) | (UInt16(g & 0xFC) << 3) | (UInt16(b) >> 3)
    }

    /// Maps `SpeakState` into a compact `DrawCmd` batch (`Clear`, `DrawRect`, `FillRect`, `DrawText`, `Present`).
    public static func render(state: SpeakState) -> [[String: JSONValue]] {
        let bg = rgb565(r: 14, g: 18, b: 28)
        let cardBg = rgb565(r: 24, g: 30, b: 44)
        let border = rgb565(r: 72, g: 92, b: 120)
        let textCol = rgb565(r: 238, g: 244, b: 252)
        let muteBg = rgb565(r: 180, g: 48, b: 64)

        let accent: UInt16
        let statusText: String
        let footerText: String
        let bands: [Float]

        switch state {
        case .idle:
            accent = rgb565(r: 126, g: 142, b: 168)
            statusText = "READY"
            footerText = "PRESS K1 TO DICTATE"
            bands = [Float](repeating: 0.14, count: 8)
        case .listening(let rmsBands, let elapsedMs, let activeTarget):
            accent = rgb565(r: 72, g: 214, b: 152)
            statusText = "LISTENING"
            let sec = String(format: "%.1fs", Double(elapsedMs) / 1000.0)
            if let target = activeTarget, !target.isEmpty {
                let clean = sanitizeASCII(target, maxLen: 22)
                footerText = clean.isEmpty ? "REC \(sec)" : "REC \(sec)  \(clean)"
            } else {
                footerText = "REC \(sec)"
            }
            bands = SpeakState.normalizedBands(rmsBands)
        case .transcribing:
            accent = rgb565(r: 96, g: 168, b: 248)
            statusText = "TRANSCRIBING"
            footerText = "LOCAL ON-DEVICE ASR..."
            bands = [0.35, 0.55, 0.72, 0.58, 0.38, 0.56, 0.74, 0.44]
        case .done(let charCount, let inserted):
            accent = rgb565(r: 102, g: 220, b: 136)
            statusText = (!inserted && charCount > 0) ? "COPIED" : "DONE"
            footerText = "\(charCount) CHARS"
            bands = [Float](repeating: 0.28, count: 8)
        case .error(let code, _):
            accent = rgb565(r: 232, g: 88, b: 96)
            statusText = "ERROR"
            footerText = sanitizeASCII(code.rawValue.uppercased(), maxLen: 28)
            bands = [Float](repeating: 0.12, count: 8)
        }

        var cmds: [[String: JSONValue]] = [
            ["op": .string("clear"), "color_rgb565": .int(Int64(bg))],
            ["op": .string("fill_rect"), "x": .int(20), "y": .int(20), "width": .int(560), "height": .int(410), "color_rgb565": .int(Int64(cardBg))],
            ["op": .string("draw_rect"), "x": .int(20), "y": .int(20), "width": .int(560), "height": .int(410), "color_rgb565": .int(Int64(border)), "stroke_px": .int(2)],
            ["op": .string("fill_rect"), "x": .int(40), "y": .int(42), "width": .int(22), "height": .int(22), "color_rgb565": .int(Int64(accent))],
            ["op": .string("draw_text"), "x": .int(74), "y": .int(42), "text": .string("OWO SPEAK"), "color_rgb565": .int(Int64(textCol)), "scale": .int(3)],
            ["op": .string("fill_rect"), "x": .int(462), "y": .int(38), "width": .int(98), "height": .int(32), "color_rgb565": .int(Int64(muteBg))],
            ["op": .string("draw_text"), "x": .int(478), "y": .int(46), "text": .string("MUTE"), "color_rgb565": .int(Int64(textCol)), "scale": .int(2)],
            ["op": .string("draw_text"), "x": .int(40), "y": .int(94), "text": .string(statusText), "color_rgb565": .int(Int64(accent)), "scale": .int(3)],
        ]

        // 8-bar live RMS waveform centered in the 600x450 canvas.
        let startX = 56
        let barW = 48
        let gap = 14
        let maxBarH = 176
        let centerY = 250
        for idx in 0..<8 {
            let level = Double(bands[idx])
            let barH = max(14, Int((Double(maxBarH) * max(0.12, level)).rounded()))
            let x = startX + idx * (barW + gap)
            let y = centerY - (barH / 2)
            cmds.append([
                "op": .string("fill_rect"),
                "x": .int(Int64(x)),
                "y": .int(Int64(y)),
                "width": .int(Int64(barW)),
                "height": .int(Int64(barH)),
                "color_rgb565": .int(Int64(accent)),
            ])
        }

        let safeFooter = footerText.isEmpty ? "OWO SPEAK" : footerText
        cmds.append([
            "op": .string("draw_text"),
            "x": .int(40),
            "y": .int(378),
            "text": .string(safeFooter),
            "color_rgb565": .int(Int64(textCol)),
            "scale": .int(2),
        ])
        cmds.append(["op": .string("present")])
        return cmds
    }

    private static func sanitizeASCII(_ input: String, maxLen: Int) -> String {
        let filtered = input.unicodeScalars.filter { $0.value >= 32 && $0.value <= 126 }
        return String(String.UnicodeScalarView(filtered).prefix(maxLen))
    }
}

/// Live `owod` implementation routing Tier 3 overlay leases and cross-surface hard-mute strictly through `owod.sock`.
///
/// When `owod` reports `service 'hw'` is unavailable / not registered, logs a warning and falls back to
/// `StandaloneHardwareOverlayBroker` for the local lease while STILL publishing `speak.audio_mute` to `owod` StateTable.
/// Explicit denials from an online `owo-hw-broker` (`CONFLICT`, `POLICY_DENIED`, `FORBIDDEN`, etc.) remain fail-closed.
public final class OwoCtlHardwareOverlayBroker: HardwareOverlayBroker, @unchecked Sendable {
    /// Explicit per-call `owod` RPC timeout for `hw.*` actions, kept strictly below outbound socket `SO_RCVTIMEO`.
    public static let hardwareRPCTimeoutMs: UInt64 = 3_000

    private let lock = NSLock()
    private let transport: any OwoSpeakRPCTransport
    private let stateTransport: any OwoSpeakRPCTransport
    private let fallbackBroker = StandaloneHardwareOverlayBroker()
    private let onFallbackWarning: (@Sendable (String) -> Void)?
    private var fallbackLeaseIDs: Set<String> = []

    public init(
        transport: any OwoSpeakRPCTransport,
        stateTransport: (any OwoSpeakRPCTransport)? = nil,
        onFallbackWarning: (@Sendable (String) -> Void)? = nil
    ) {
        self.transport = transport
        self.stateTransport = stateTransport ?? transport
        self.onFallbackWarning = onFallbackWarning
    }

    /// Returns `true` when `error` indicates a transient `owod.sock` disconnect during an active recording
    /// (never explicit `CONFLICT`/`POLICY_DENIED`/`FORBIDDEN` denials from an online broker).
    public static func isTransientTransportDisconnect(_ error: Error) -> Bool {
        switch error {
        case OwoCtlError.ioError(_, let code, _):
            return code == EPIPE || code == ECONNRESET || code == EBADF || code == ENOTCONN
                || code == ENOENT || code == ECONNREFUSED
        case OwoCtlError.invalidFrame(let msg):
            return msg.contains("unexpected EOF")
        default:
            return false
        }
    }

    /// Returns `true` strictly when `owod` reports that service `'hw'` is offline or unregistered
    /// (never when an online `owo-hw-broker` explicitly denies or rejects a lease).
    public static func isHardwareServiceUnavailable(_ error: Error) -> Bool {
        guard case OwoCtlError.remoteError(let obj) = error, obj.code == .unavailable else {
            return false
        }
        if let reason = obj.data?["reason"]?.stringValue?.lowercased() {
            return reason == "offline"
                || reason == "service_offline"
                || reason == "unknown_component"
                || reason == "not_launchable"
        }
        let lower = obj.message.lowercased()
        return lower.contains("service 'hw' is unavailable")
            || lower.contains("service 'hw' became unavailable")
            || lower.contains("service 'hw' is not registered")
    }

    public func acquireOverlayLease(
        config: OverlayLeaseConfig,
        title: String,
        activeTarget: String?,
        nowMs: UInt64,
        context: CallContext? = nil
    ) throws -> ActiveOverlayLease {
        let args: [String: JSONValue] = [
            "tier": .int(Int64(config.tier)),
            "owner_id": .string(config.owner),
            "owner_pid": .int(Int64(ProcessInfo.processInfo.processIdentifier)),
            "pidversion": .int(0),
            "ttl_ms": .uint(config.ttlMs),
            "audio_policy": .string(config.audioPolicy),
        ]
        let call = ServiceCallParams(
            serviceId: "hw",
            action: "lease_acquire",
            arguments: args,
            timeoutMs: Self.hardwareRPCTimeoutMs,
            callStack: context?.callStack ?? [],
            deadlineUnixMs: context?.deadlineUnixMs
        ).withAutoIdempotencyKey(prefix: "speak-hw")
        let result: [String: JSONValue]
        do {
            result = try transport.sendRequest(method: "service.call", params: try encodeToJSONObject(call))
        } catch {
            if Self.isHardwareServiceUnavailable(error) {
                onFallbackWarning?(
                    "Warning: owo-hw-broker is unavailable (\(error)); falling back to local standalone overlay lease while keeping owod StateTable mute active."
                )
                let localLease = try fallbackBroker.acquireOverlayLease(
                    config: config,
                    title: title,
                    activeTarget: activeTarget,
                    nowMs: nowMs,
                    context: context
                )
                lock.withLock { _ = fallbackLeaseIDs.insert(localLease.leaseId) }
                return localLease
            }
            throw HardMuteError.leaseAcquisitionFailed(String(describing: error))
        }
        return try parseVerifiedLeaseReply(result, expectedLeaseId: nil, config: config, nowMs: nowMs)
    }

    public func renewOverlayLease(
        leaseId: String,
        config: OverlayLeaseConfig,
        nowMs: UInt64,
        context: CallContext? = nil
    ) throws -> ActiveOverlayLease {
        if lock.withLock({ fallbackLeaseIDs.contains(leaseId) }) {
            return try fallbackBroker.renewOverlayLease(
                leaseId: leaseId,
                config: config,
                nowMs: nowMs,
                context: context
            )
        }
        // `owo-hw-broker` renews an existing lease in-place via `hw.lease_acquire` for matching (owner_pid, pidversion, owner_id).
        let call = ServiceCallParams(
            serviceId: "hw",
            action: "lease_acquire",
            arguments: [
                "tier": .int(Int64(config.tier)),
                "owner_id": .string(config.owner),
                "owner_pid": .int(Int64(ProcessInfo.processInfo.processIdentifier)),
                "pidversion": .int(0),
                "ttl_ms": .uint(config.ttlMs),
                "audio_policy": .string(config.audioPolicy),
            ],
            timeoutMs: Self.hardwareRPCTimeoutMs,
            callStack: context?.callStack ?? [],
            deadlineUnixMs: context?.deadlineUnixMs
        ).withAutoIdempotencyKey(prefix: "speak-hw")
        let result: [String: JSONValue]
        do {
            result = try transport.sendRequest(method: "service.call", params: try encodeToJSONObject(call))
        } catch {
            if Self.isTransientTransportDisconnect(error) || Self.isHardwareServiceUnavailable(error) {
                onFallbackWarning?(
                    "Warning: owod/hw disconnected during active recording (\(error)); degrading lease renewal to local standalone lease to preserve audio."
                )
                lock.withLock { _ = fallbackLeaseIDs.insert(leaseId) }
                return try fallbackBroker.renewOverlayLease(
                    leaseId: leaseId,
                    config: config,
                    nowMs: nowMs,
                    context: context
                )
            }
            throw HardMuteError.leaseAcquisitionFailed("renew failed: \(error)")
        }
        // Allow adopting a newly minted valid Tier 3 lease_id if `owod`/`hw` restarted mid-recording.
        return try parseVerifiedLeaseReply(result, expectedLeaseId: nil, config: config, nowMs: nowMs)
    }

    private func parseVerifiedLeaseReply(
        _ result: [String: JSONValue],
        expectedLeaseId: String?,
        config: OverlayLeaseConfig,
        nowMs: UInt64
    ) throws -> ActiveOverlayLease {
        let leaseId: String
        if let returned = result["lease_id"]?.stringValue, !returned.isEmpty {
            if let expectedLeaseId, returned != expectedLeaseId {
                throw HardMuteError.leaseAcquisitionFailed("mismatched renewed lease_id '\(returned)'")
            }
            leaseId = returned
        } else if let expectedLeaseId {
            leaseId = expectedLeaseId
        } else {
            throw HardMuteError.leaseAcquisitionFailed("broker reply missing non-empty lease_id")
        }

        // Fail closed on negative or out-of-range ttl_ms (never trap with unchecked UInt64(Int64)).
        let grantedTTL: UInt64
        if let rawTTL = result["ttl_ms"] {
            guard let unsigned = rawTTL.uintValue, (1...SpeakConstants.maxOverlayTTLMs).contains(unsigned) else {
                throw HardMuteError.leaseAcquisitionFailed("broker returned invalid ttl_ms '\(rawTTL)'")
            }
            grantedTTL = unsigned
        } else {
            grantedTTL = config.ttlMs
        }

        let grantedTier: UInt8
        if let rawTier = result["tier"] {
            guard let t = rawTier.uintValue, t == 3 else {
                throw HardMuteError.leaseAcquisitionFailed("broker returned non-Tier-3 lease")
            }
            grantedTier = 3
        } else {
            grantedTier = config.tier
        }

        if let audioMuted = result["audio_muted"]?.boolValue, !audioMuted {
            throw HardMuteError.leaseAcquisitionFailed("broker did not confirm audio_muted=true for Tier 3 lease")
        }

        let grantedLayer = result["tier_name"]?.stringValue ?? result["layer"]?.stringValue ?? config.layer
        let grantedPolicy = result["audio_policy"]?.stringValue ?? config.audioPolicy
        let lease = ActiveOverlayLease(
            leaseId: leaseId,
            tier: grantedTier,
            layer: grantedLayer,
            audioPolicy: grantedPolicy,
            acquiredAtMs: nowMs,
            ttlMs: grantedTTL
        )
        guard lease.isValidContract() else {
            throw HardMuteError.leaseAcquisitionFailed("broker violated Tier 3 overlay / mute / ttl<=60000 contract")
        }
        return lease
    }

    public func releaseOverlayLease(leaseId: String, owner: String) throws {
        if lock.withLock({ fallbackLeaseIDs.remove(leaseId) != nil }) {
            try fallbackBroker.releaseOverlayLease(leaseId: leaseId, owner: owner)
            return
        }
        let call = ServiceCallParams(
            serviceId: "hw",
            action: "lease_release",
            arguments: [
                "lease_id": .string(leaseId),
                "owner_id": .string(owner),
            ],
            timeoutMs: Self.hardwareRPCTimeoutMs
        ).withAutoIdempotencyKey(prefix: "speak-hw")
        _ = try transport.sendRequest(method: "service.call", params: try encodeToJSONObject(call))
    }

    public func drawOverlay(leaseId: String, commands: [[String: JSONValue]]) throws {
        if lock.withLock({ fallbackLeaseIDs.contains(leaseId) }) {
            return
        }
        let call = ServiceCallParams(
            serviceId: "hw",
            action: "draw",
            arguments: [
                "lease_id": .string(leaseId),
                "commands": .array(commands.map { .object($0) }),
            ],
            timeoutMs: Self.hardwareRPCTimeoutMs
        ).withAutoIdempotencyKey(prefix: "speak-hw")
        _ = try transport.sendRequest(method: "service.call", params: try encodeToJSONObject(call))
    }

    public func setMuxHardMute(muted: Bool, reason: String, context: CallContext? = nil) throws {
        // Mux observes `speak.status` / `speak.audio_mute` via owod StateTable; no separate `mux.audio_cmd` RPC exists.
        _ = (muted, reason, context)
    }

    public func setHardwareHardMute(muted: Bool, reason: String, context: CallContext? = nil) throws {
        // Tier 3 `hw.lease_acquire` with `audio_policy: "mute"` enforces hardware audio mute atomically in `owo-hw-broker`.
        _ = (muted, reason, context)
    }

    public func publishAudioMuteState(muted: Bool, reason: String, leaseId: String?) throws {
        var payload: [String: JSONValue] = [
            "muted": .bool(muted),
            "listening": .bool(muted),
            "state": .string(muted ? "listening" : "idle"),
            "audio_policy": .string(muted ? "mute" : "allow"),
            "reason": .string(reason),
        ]
        if let leaseId {
            payload["overlay_lease_id"] = .string(leaseId)
        }
        let state = StatePublishParams(
            serviceId: SpeakConstants.serviceID,
            key: "speak.audio_mute",
            summaryState: muted ? .working : .idle,
            payload: payload,
            hostId: "local"
        )
        try state.validate()
        try validateOptionalConcreteHostId(state.hostId)
        // Fail closed when connected so `HardMuteCoordinator.enterListening` rolls back lease + mute on StateTable failure.
        _ = try stateTransport.sendRequest(method: "state.publish", params: try encodeToJSONObject(state))
    }
}

/// Local-only standalone `HardwareOverlayBroker` used when `owod.sock` is unavailable (`ENOENT`/`ECONNREFUSED`).
///
/// Grants bounded local Tier 3 overlay leases and tracks local mute state without requiring `owod` or hardware I/O.
public final class StandaloneHardwareOverlayBroker: HardwareOverlayBroker, @unchecked Sendable {
    private let lock = NSLock()
    private var nextSeq: UInt64 = 1
    private var activeLeaseID: String?
    private var isMuted = false

    public init() {}

    public func acquireOverlayLease(
        config: OverlayLeaseConfig,
        title: String,
        activeTarget: String?,
        nowMs: UInt64,
        context: CallContext? = nil
    ) throws -> ActiveOverlayLease {
        _ = (title, activeTarget, context)
        let leaseID: String = lock.withLock {
            let seq = nextSeq
            nextSeq &+= 1
            let id = "standalone-\(nowMs)-\(seq)"
            activeLeaseID = id
            return id
        }
        return ActiveOverlayLease(
            leaseId: leaseID,
            tier: config.tier,
            layer: config.layer,
            audioPolicy: config.audioPolicy,
            acquiredAtMs: nowMs,
            ttlMs: config.ttlMs
        )
    }

    public func renewOverlayLease(
        leaseId: String,
        config: OverlayLeaseConfig,
        nowMs: UInt64,
        context: CallContext? = nil
    ) throws -> ActiveOverlayLease {
        _ = context
        return ActiveOverlayLease(
            leaseId: leaseId,
            tier: config.tier,
            layer: config.layer,
            audioPolicy: config.audioPolicy,
            acquiredAtMs: nowMs,
            ttlMs: config.ttlMs
        )
    }

    public func releaseOverlayLease(leaseId: String, owner: String) throws {
        _ = owner
        lock.withLock {
            if activeLeaseID == leaseId {
                activeLeaseID = nil
            }
        }
    }

    public func setMuxHardMute(muted: Bool, reason: String, context: CallContext? = nil) throws {
        _ = (reason, context)
        lock.withLock { isMuted = muted }
    }

    public func setHardwareHardMute(muted: Bool, reason: String, context: CallContext? = nil) throws {
        _ = (muted, reason, context)
    }

    public func publishAudioMuteState(muted: Bool, reason: String, leaseId: String?) throws {
        _ = (muted, reason, leaseId)
    }
}

/// Thread-safe broker wrapper that switches seamlessly between live `OwoCtlHardwareOverlayBroker`
/// and local `StandaloneHardwareOverlayBroker` across `owod` disconnects and `ReconnectMachine` reconnects.
public final class DynamicHardwareOverlayBroker: HardwareOverlayBroker, @unchecked Sendable {
    private let lock = NSLock()
    private let standalone = StandaloneHardwareOverlayBroker()
    private var live: OwoCtlHardwareOverlayBroker?
    private var standaloneLeaseIDs: Set<String> = []

    public init(live: OwoCtlHardwareOverlayBroker? = nil) {
        self.live = live
    }

    public func setLiveBroker(_ broker: OwoCtlHardwareOverlayBroker?) {
        lock.withLock { live = broker }
    }

    private func current() -> (broker: any HardwareOverlayBroker, isStandalone: Bool) {
        lock.withLock {
            if let live { return (live, false) }
            return (standalone, true)
        }
    }

    public func acquireOverlayLease(
        config: OverlayLeaseConfig,
        title: String,
        activeTarget: String?,
        nowMs: UInt64,
        context: CallContext? = nil
    ) throws -> ActiveOverlayLease {
        let target = current()
        let lease = try target.broker.acquireOverlayLease(
            config: config,
            title: title,
            activeTarget: activeTarget,
            nowMs: nowMs,
            context: context
        )
        if target.isStandalone {
            lock.withLock { _ = standaloneLeaseIDs.insert(lease.leaseId) }
        }
        return lease
    }

    public func renewOverlayLease(
        leaseId: String,
        config: OverlayLeaseConfig,
        nowMs: UInt64,
        context: CallContext? = nil
    ) throws -> ActiveOverlayLease {
        if lock.withLock({ standaloneLeaseIDs.contains(leaseId) }) {
            return try standalone.renewOverlayLease(leaseId: leaseId, config: config, nowMs: nowMs, context: context)
        }
        return try current().broker.renewOverlayLease(leaseId: leaseId, config: config, nowMs: nowMs, context: context)
    }

    public func releaseOverlayLease(leaseId: String, owner: String) throws {
        if lock.withLock({ standaloneLeaseIDs.remove(leaseId) != nil }) {
            try standalone.releaseOverlayLease(leaseId: leaseId, owner: owner)
            return
        }
        try current().broker.releaseOverlayLease(leaseId: leaseId, owner: owner)
    }

    public func drawOverlay(leaseId: String, commands: [[String: JSONValue]]) throws {
        if lock.withLock({ standaloneLeaseIDs.contains(leaseId) }) {
            return
        }
        try current().broker.drawOverlay(leaseId: leaseId, commands: commands)
    }

    public func setMuxHardMute(muted: Bool, reason: String, context: CallContext? = nil) throws {
        try current().broker.setMuxHardMute(muted: muted, reason: reason, context: context)
    }

    public func setHardwareHardMute(muted: Bool, reason: String, context: CallContext? = nil) throws {
        try current().broker.setHardwareHardMute(muted: muted, reason: reason, context: context)
    }

    public func publishAudioMuteState(muted: Bool, reason: String, leaseId: String?) throws {
        try current().broker.publishAudioMuteState(muted: muted, reason: reason, leaseId: leaseId)
    }
}

/// Fail-closed Tier 3 OLED overlay & cross-surface hard-mute coordinator.
public final class HardMuteCoordinator: @unchecked Sendable {
    public struct Snapshot: Sendable, Equatable {
        public let isMuted: Bool
        public let activeLease: ActiveOverlayLease?
    }

    private let lock = NSLock()
    private let broker: any HardwareOverlayBroker
    private let clock: any SpeakClock
    private var config: OverlayLeaseConfig
    private var activeLease: ActiveOverlayLease?
    private var muxMuted = false
    private var hwMuted = false

    public init(
        broker: any HardwareOverlayBroker,
        clock: any SpeakClock,
        config: OverlayLeaseConfig
    ) {
        self.broker = broker
        self.clock = clock
        self.config = config
    }

    deinit {
        exitListening(reason: "coordinator.deinit")
    }

    public var currentLeaseConfig: OverlayLeaseConfig {
        lock.withLock { config }
    }

    public func updateLeaseConfig(_ newConfig: OverlayLeaseConfig) {
        lock.withLock { config = newConfig }
    }

    public var snapshot: Snapshot {
        lock.withLock {
            Snapshot(isMuted: muxMuted && hwMuted && activeLease != nil, activeLease: activeLease)
        }
    }

    @discardableResult
    public func enterListening(
        title: String = "OwO Speak Listening",
        activeTarget: String?,
        context: CallContext? = nil
    ) throws -> ActiveOverlayLease {
        lock.lock()
        defer { lock.unlock() }

        let now = clock.nowMs()
        if let existing = activeLease, muxMuted, hwMuted, now < existing.expiresAtMs {
            return existing
        }
        if activeLease != nil {
            rollbackLocked(reason: "speak.listening.expired_reacquire")
        }

        let lease: ActiveOverlayLease
        do {
            lease = try broker.acquireOverlayLease(
                config: config,
                title: title,
                activeTarget: activeTarget,
                nowMs: now,
                context: context
            )
            guard lease.isValidContract() else {
                try? broker.releaseOverlayLease(leaseId: lease.leaseId, owner: config.owner)
                throw HardMuteError.leaseAcquisitionFailed("broker violated Tier 3 overlay / Mute / ttl<=60000 contract")
            }
            activeLease = lease
        } catch {
            rollbackLocked(reason: "speak.listening.lease_rollback")
            throw error
        }

        do {
            try broker.setHardwareHardMute(muted: true, reason: "speak.listening", context: context)
            hwMuted = true
        } catch {
            rollbackLocked(reason: "speak.listening.hw_mute_rollback")
            throw error
        }

        do {
            try broker.setMuxHardMute(muted: true, reason: "speak.listening", context: context)
            muxMuted = true
        } catch {
            rollbackLocked(reason: "speak.listening.mux_mute_rollback")
            throw error
        }

        do {
            try broker.publishAudioMuteState(muted: true, reason: "speak.listening", leaseId: lease.leaseId)
        } catch {
            rollbackLocked(reason: "speak.listening.state_publish_rollback")
            throw HardMuteError.hardMuteEnforcementFailed(target: "state_table", reason: String(describing: error))
        }

        return lease
    }

    /// Renews the active Tier 3 overlay lease if within `renewAheadMs` of expiration (overflow-safe).
    /// Fails closed and rolls back hard-mute if renewal fails or violates the Tier 3 contract.
    @discardableResult
    public func renewIfNeeded(context: CallContext? = nil) throws -> ActiveOverlayLease? {
        lock.lock()
        defer { lock.unlock() }
        guard let lease = activeLease else { return nil }
        let now = clock.nowMs()
        let needsRenew = now >= lease.expiresAtMs || (lease.expiresAtMs - now) <= config.renewAheadMs
        guard needsRenew else { return lease }

        do {
            let renewed = try broker.renewOverlayLease(
                leaseId: lease.leaseId,
                config: config,
                nowMs: now,
                context: context
            )
            guard renewed.isValidContract() else {
                throw HardMuteError.leaseAcquisitionFailed("renewed lease violated Tier 3 contract")
            }
            activeLease = renewed
            return renewed
        } catch {
            rollbackLocked(reason: "speak.listening.renew_failed")
            throw error
        }
    }

    /// Renders `state` onto the active Tier 3 `600x450` OLED overlay if a lease is currently held.
    public func drawOverlay(for state: SpeakState) {
        let leaseId: String? = lock.withLock { activeLease?.leaseId }
        guard let leaseId else { return }
        let cmds = SpeakHardwareOledRenderer.render(state: state)
        try? broker.drawOverlay(leaseId: leaseId, commands: cmds)
    }

    public func exitListening(reason: String) {
        lock.lock()
        defer { lock.unlock() }
        rollbackLocked(reason: reason)
    }

    private func rollbackLocked(reason: String) {
        let hadAny = (activeLease != nil) || muxMuted || hwMuted
        if muxMuted {
            try? broker.setMuxHardMute(muted: false, reason: reason, context: nil)
            muxMuted = false
        }
        if hwMuted {
            try? broker.setHardwareHardMute(muted: false, reason: reason, context: nil)
            hwMuted = false
        }
        if let lease = activeLease {
            try? broker.releaseOverlayLease(leaseId: lease.leaseId, owner: config.owner)
            activeLease = nil
        }
        if hadAny {
            try? broker.publishAudioMuteState(muted: false, reason: reason, leaseId: nil)
        }
    }
}
