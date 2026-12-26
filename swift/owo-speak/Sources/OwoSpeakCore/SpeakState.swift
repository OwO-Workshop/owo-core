import Darwin
import Foundation

/// Studio Window tabs selectable via `speak.panel_open`.
public enum SpeakPanelTab: String, Sendable, Equatable, Codable, CaseIterable {
    case dictations
    case meetings
    case snippets
    case settings
}

/// Typed error codes emitted by `OwO Speak` state transitions and RPC handlers.
public enum SpeakErrorCode: String, Sendable, Equatable, Codable {
    case hardMuteUnavailable = "hard_mute_unavailable"
    case overlayLeaseInvalid = "overlay_lease_invalid"
    case audioCaptureFailed = "audio_capture_failed"
    case asrFailed = "asr_failed"
    case vaultFailed = "vault_failed"
    case permissionDenied = "permission_denied"

    /// Concise human-readable label rendered on the native-minimal pill.
    public var userFacingShortLabel: String {
        switch self {
        case .hardMuteUnavailable: return "Audio busy"
        case .overlayLeaseInvalid: return "Session reset"
        case .audioCaptureFailed: return "Mic unavailable"
        case .asrFailed: return "Speech failed"
        case .vaultFailed: return "Save failed"
        case .permissionDenied: return "Permission needed"
        }
    }

    /// Compact uppercase label rendered on the pixel-biome pill.
    public var userFacingFunLabel: String {
        switch self {
        case .hardMuteUnavailable: return "AUDIO BUSY"
        case .overlayLeaseInvalid: return "RESET"
        case .audioCaptureFailed: return "NO MIC"
        case .asrFailed: return "ASR ERR"
        case .vaultFailed: return "SAVE ERR"
        case .permissionDenied: return "ALLOW MIC"
        }
    }
}

/// Skin-agnostic state machine emitted to `SpeakSkin` renderers (`v2-master.md` §3.2).
public enum SpeakState: Sendable, Equatable {
    case idle
    case listening(rmsBands: [Float], elapsedMs: UInt64, activeTarget: String?)
    case transcribing(progressHint: Float?)
    case done(charCount: Int, inserted: Bool)
    case error(code: SpeakErrorCode, plainMessage: String)

    /// Clamps and normalizes RMS band slices to 8 display bars in `[0.0, 1.0]`.
    /// Downsamples wider spectra (e.g. 32-band `rms.f32x32.v1`) by taking per-bucket peak energy.
    public static func normalizedBands(_ input: [Float]) -> [Float] {
        var out = [Float](repeating: 0.0, count: 8)
        guard !input.isEmpty else { return out }
        if input.count > 8 {
            for barIdx in 0..<8 {
                let start = (barIdx * input.count) / 8
                let end = max(start + 1, ((barIdx + 1) * input.count) / 8)
                var peak: Float = 0.0
                for idx in start..<min(end, input.count) {
                    let v = input[idx]
                    let clamped = v.isFinite ? min(max(v, 0.0), 1.0) : 0.0
                    if clamped > peak { peak = clamped }
                }
                out[barIdx] = peak
            }
            return out
        }
        for idx in 0..<min(8, input.count) {
            let v = input[idx]
            out[idx] = v.isFinite ? min(max(v, 0.0), 1.0) : 0.0
        }
        return out
    }

    /// Clamps and normalizes RMS band slices to exactly 32 bands (`rms.f32x32.v1`) in `[0.0, 1.0]`.
    public static func normalizedBands32(_ input: [Float]) -> [Float] {
        var out = [Float](repeating: 0.0, count: OwoCtlConstants.rmsShmBandCount)
        for idx in 0..<min(OwoCtlConstants.rmsShmBandCount, input.count) {
            let v = input[idx]
            out[idx] = v.isFinite ? min(max(v, 0.0), 1.0) : 0.0
        }
        return out
    }

    public var kindName: String {
        switch self {
        case .idle: return "idle"
        case .listening: return "listening"
        case .transcribing: return "transcribing"
        case .done: return "done"
        case .error: return "error"
        }
    }

    /// Maps `SpeakState` onto `owod` `StateTable` `summary_state`.
    public var summaryState: String {
        switch self {
        case .idle: return "idle"
        case .listening: return "working"
        case .transcribing: return "thinking"
        case .done: return "happy"
        case .error: return "alert"
        }
    }

    public var isListening: Bool {
        if case .listening = self { return true }
        return false
    }

    public func toStatePayload(
        skin: String,
        activeMeetingId: String?,
        dictationCount: Int? = nil,
        meetingCount: Int? = nil,
        snippetCount: Int? = nil
    ) -> [String: JSONValue] {
        var payload: [String: JSONValue] = [
            "state": .string(kindName),
            "skin": .string(skin),
        ]
        if let activeMeetingId {
            payload["active_meeting_id"] = .string(activeMeetingId)
        }
        if let dictationCount {
            payload["dictation_count"] = .int(Int64(dictationCount))
        }
        if let meetingCount {
            payload["meeting_count"] = .int(Int64(meetingCount))
        }
        if let snippetCount {
            payload["snippet_count"] = .int(Int64(snippetCount))
        }
        switch self {
        case .idle:
            break
        case .listening(_, let elapsedMs, let activeTarget):
            // Live 32-band RMS streams exclusively over the `rms.f32x32.v1` shm slot (never JSON StateTable).
            payload["rms_stream_format"] = .string(OwoCtlConstants.rmsShmFormat)
            payload["elapsed_ms"] = JSONValue.fromUInt64(elapsedMs)
            if let activeTarget {
                payload["active_target"] = .string(activeTarget)
            }
        case .transcribing(let progressHint):
            if let progressHint {
                payload["progress_hint"] = .double(Double(progressHint))
            }
        case .done(let charCount, let inserted):
            payload["char_count"] = .int(Int64(charCount))
            payload["inserted"] = .bool(inserted)
        case .error(let code, let plainMessage):
            payload["error_code"] = .string(code.rawValue)
            payload["plain_message"] = .string(plainMessage)
        }
        return payload
    }
}

/// Injectable monotonic clock seam (`CHARTER.md` §9 & §10.5 `CLOCK_UPTIME_RAW`).
public protocol SpeakClock: Sendable {
    func nowMs() -> UInt64
}

/// Wall-clock Unix epoch milliseconds (`>= 1_000_000_000_000`) for persisted record timestamps.
/// Keep monotonic `SpeakClock` strictly for elapsed durations and Tier 3 lease TTLs.
public enum SpeakWallClock {
    public static func nowUnixMs() -> UInt64 {
        let seconds = Date().timeIntervalSince1970
        guard seconds.isFinite, seconds > 0 else { return 0 }
        return UInt64(seconds * 1_000.0)
    }
}

/// Real monotonic clock backed by Darwin `CLOCK_UPTIME_RAW` (sleep/wake resilient).
public struct SystemUptimeClock: SpeakClock {
    public init() {}

    public func nowMs() -> UInt64 {
        let ns = Darwin.clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
        return ns / 1_000_000
    }
}

/// Deterministic manual clock for unit tests and `speak.inject` `advance_ms`.
public final class ManualSpeakClock: SpeakClock, @unchecked Sendable {
    private let lock = NSLock()
    private var currentMs: UInt64

    public init(initialMs: UInt64 = 1_000) {
        self.currentMs = initialMs
    }

    public func nowMs() -> UInt64 {
        lock.withLock { currentMs }
    }

    @discardableResult
    public func advance(byMs delta: UInt64) -> UInt64 {
        lock.withLock {
            let (next, overflow) = currentMs.addingReportingOverflow(delta)
            currentMs = overflow ? UInt64.max : next
            return currentMs
        }
    }
}
