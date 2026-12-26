import Foundation

/// Opt-in shadow-recording capture gated on `activeTarget == "shadow:<slug>"` and a configured destination dir.
public enum ShadowCapture {
    public struct Meta: Encodable, Sendable {
        public let record_id: String, created_at_ms: UInt64, duration_ms: UInt64
        public let sample_rate_hz: Int, sample_count: Int, language: String
        public let snippet_expanded_text: String?, asr_error: String?
    }
    public static func shouldSkipDelivery(for record: SpeakRecord) -> Bool { record.activeTarget?.hasPrefix("shadow:") == true }
    public static func validSlug(from activeTarget: String?) -> String? {
        guard let target = activeTarget, target.hasPrefix("shadow:") else { return nil }
        let slug = String(target.dropFirst(7)), bytes = Array(slug.utf8)
        let ok = !bytes.isEmpty && bytes.count <= 96 && bytes.allSatisfy {
            ($0 >= 0x61 && $0 <= 0x7A) || ($0 >= 0x41 && $0 <= 0x5A) || ($0 >= 0x30 && $0 <= 0x39) || $0 == 0x2D || $0 == 0x5F
        }
        return ok ? slug : nil
    }
    public static func resolveRootDir(environment: [String: String] = ProcessInfo.processInfo.environment) -> URL? {
        if let raw = environment["OWO_SPEAK_SHADOW_DIR"]?.trimmingCharacters(in: .whitespacesAndNewlines), raw.hasPrefix("/") {
            return URL(fileURLWithPath: raw, isDirectory: true)
        }
        let ptr = SpeakPathPolicy.resolveOWOHome(environment: environment).appendingPathComponent("products/speak/.shadow-dir")
        guard let data = try? SpeakVault.safeReadNoFollow(at: ptr, maxBytes: 4096, requirePrivateOwnerOnly: true),
              let raw = String(data: data, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines),
              raw.hasPrefix("/") else { return nil }
        return URL(fileURLWithPath: raw, isDirectory: true)
    }
    public static func writeBestEffort(
        activeTarget: String?, recordID: String, createdAtMs: UInt64, durationMs: UInt64,
        sampleRateHz: Int, samples: [Float], language: String, rawText: String?, expandedText: String?, asrError: String?,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) {
        guard let slug = validSlug(from: activeTarget), let root = resolveRootDir(environment: environment) else { return }
        let dir = root.appendingPathComponent(slug, isDirectory: true), rate = max(8_000, sampleRateHz)
        do {
            try SpeakVault.atomicWrite0600(data: WavFixtureLoader.encodePCM16(samples: samples, sampleRateHz: rate), to: dir.appendingPathComponent("audio.wav"))
            if let rawText { try SpeakVault.atomicWrite0600(data: Data(rawText.utf8), to: dir.appendingPathComponent("speak_raw.txt")) }
            let enc = JSONEncoder(); enc.outputFormatting = [.prettyPrinted, .sortedKeys]
            let meta = Meta(record_id: recordID, created_at_ms: createdAtMs, duration_ms: durationMs, sample_rate_hz: rate, sample_count: samples.count, language: language, snippet_expanded_text: expandedText, asr_error: asrError)
            try SpeakVault.atomicWrite0600(data: try enc.encode(meta), to: dir.appendingPathComponent("speak_meta.json"))
        } catch {
            FileHandle.standardError.write(Data("[owo-speak] WARNING: shadow capture failed (\(slug)): \(error)\n".utf8))
        }
    }
}
