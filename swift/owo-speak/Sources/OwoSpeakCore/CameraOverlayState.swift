import Foundation

/// Compact, strictly validated virtual camera overlay state (`<= 512 B` UTF-8 JSON).
///
/// Designed for zero-network state transfer between `OwO Speak` and a CMIO virtual camera
/// compositor/extension. Fails closed on oversized (`> 512 B`), malformed, or unknown-enum
/// JSON payloads and forces `"native-minimal"` when `NATIVE_MINIMAL_ONLY` is enforced.
public struct CameraOverlayState: Sendable, Equatable, Hashable, Codable {
    public static let maxEncodedBytes = 512
    public static let supportedSkins: Set<String> = ["native-minimal", "pixel-biome"]
    public static let supportedBiomes: Set<String> = SpeakRuntimeConfig.supportedBiomes
    public static let supportedPalettes: Set<String> = SpeakRuntimeConfig.supportedPalettes

    public static var isCompileTimeNativeMinimalOnly: Bool {
        #if NATIVE_MINIMAL_ONLY
        return true
        #else
        return false
        #endif
    }

    public let enabled: Bool
    public let recording: Bool
    public let meeting: Bool
    public let skin: String
    public let biome: String
    public let palette: String
    public let elapsedSec: UInt32
    public let reduceMotion: Bool

    enum CodingKeys: String, CodingKey {
        case enabled
        case recording
        case meeting
        case skin
        case biome
        case palette
        case elapsedSec = "elapsed_sec"
        case reduceMotion = "reduce_motion"
    }

    public init(
        enabled: Bool = false,
        recording: Bool = false,
        meeting: Bool = false,
        skin: String = "native-minimal",
        biome: String = SpeakRuntimeConfig.defaultDisplayBiome,
        palette: String = SpeakRuntimeConfig.defaultDisplayPalette,
        elapsedSec: UInt32 = 0,
        reduceMotion: Bool = false,
        nativeMinimalOnly: Bool = false
    ) {
        self.enabled = enabled
        self.recording = recording
        self.meeting = meeting
        let shouldClamp = (Self.isCompileTimeNativeMinimalOnly || nativeMinimalOnly) && Self.supportedSkins.contains(skin)
        self.skin = shouldClamp ? "native-minimal" : skin
        self.biome = biome
        self.palette = palette
        self.elapsedSec = elapsedSec
        self.reduceMotion = reduceMotion
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let enabled = try c.decode(Bool.self, forKey: .enabled)
        let recording = try c.decode(Bool.self, forKey: .recording)
        let meeting = try c.decode(Bool.self, forKey: .meeting)
        let rawSkin = try c.decode(String.self, forKey: .skin)
        let rawBiome = try c.decode(String.self, forKey: .biome)
        let rawPalette = try c.decode(String.self, forKey: .palette)
        let elapsedSec = try c.decode(UInt32.self, forKey: .elapsedSec)
        let reduceMotion = try c.decode(Bool.self, forKey: .reduceMotion)

        try Self.validateEnums(skin: rawSkin, biome: rawBiome, palette: rawPalette)

        self.enabled = enabled
        self.recording = recording
        self.meeting = meeting
        self.skin = Self.isCompileTimeNativeMinimalOnly ? "native-minimal" : rawSkin
        self.biome = rawBiome
        self.palette = rawPalette
        self.elapsedSec = elapsedSec
        self.reduceMotion = reduceMotion
    }

    public func encode(to encoder: Encoder) throws {
        try validate()
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(enabled, forKey: .enabled)
        try c.encode(recording, forKey: .recording)
        try c.encode(meeting, forKey: .meeting)
        let effectiveSkin = Self.isCompileTimeNativeMinimalOnly ? "native-minimal" : skin
        try c.encode(effectiveSkin, forKey: .skin)
        try c.encode(biome, forKey: .biome)
        try c.encode(palette, forKey: .palette)
        try c.encode(elapsedSec, forKey: .elapsedSec)
        try c.encode(reduceMotion, forKey: .reduceMotion)
    }

    /// Returns a copy clamping `skin` to `"native-minimal"` when `NATIVE_MINIMAL_ONLY` is enforced.
    public func clamped(nativeMinimalOnly: Bool = false) -> CameraOverlayState {
        guard Self.isCompileTimeNativeMinimalOnly || nativeMinimalOnly else {
            return self
        }
        return CameraOverlayState(
            enabled: enabled,
            recording: recording,
            meeting: meeting,
            skin: Self.supportedSkins.contains(skin) ? "native-minimal" : skin,
            biome: biome,
            palette: palette,
            elapsedSec: elapsedSec,
            reduceMotion: reduceMotion,
            nativeMinimalOnly: true
        )
    }

    /// Validates allowlisted `skin`, `biome`, and `palette` values.
    public func validate() throws {
        try Self.validateEnums(skin: skin, biome: biome, palette: palette)
    }

    private static func validateEnums(skin: String, biome: String, palette: String) throws {
        guard supportedSkins.contains(skin) else {
            throw OwoCtlError.invalidParams("unsupported camera overlay skin '\(skin)'")
        }
        guard SpeakRuntimeConfig.isSupportedBiome(biome) else {
            throw OwoCtlError.invalidParams("unsupported camera overlay biome '\(biome)'")
        }
        guard palette == BiomeCatalog.customColorSchemeID
            || SpeakRuntimeConfig.isMinimalBiome(palette)
        else {
            throw OwoCtlError.invalidParams("unsupported camera overlay palette '\(palette)'")
        }
    }

    /// Encodes to compact sorted UTF-8 JSON and guarantees `<= 512 B`.
    public func encodeValidated() throws -> Data {
        try validate()
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        let data = try encoder.encode(self)
        guard data.count <= Self.maxEncodedBytes else {
            throw OwoCtlError.frameTooLarge(len: data.count, max: Self.maxEncodedBytes)
        }
        return data
    }

    /// Fail-closed decoder enforcing `1...512 B` UTF-8 JSON, exact known keys, and allowlisted enums.
    public static func decodeValidated(
        from data: Data,
        nativeMinimalOnly: Bool = false
    ) throws -> CameraOverlayState {
        guard !data.isEmpty else {
            throw OwoCtlError.invalidParams("camera overlay state JSON is empty")
        }
        guard data.count <= maxEncodedBytes else {
            throw OwoCtlError.frameTooLarge(len: data.count, max: maxEncodedBytes)
        }
        let rawValue: JSONValue
        do {
            rawValue = try JSONDecoder().decode(JSONValue.self, from: data)
        } catch {
            throw OwoCtlError.invalidParams("malformed camera overlay state JSON: \(error)")
        }
        guard case .object(let map) = rawValue else {
            throw OwoCtlError.invalidParams("camera overlay state JSON must be an object")
        }
        let allowedKeys: Set<String> = [
            "enabled", "recording", "meeting", "skin", "biome", "palette", "elapsed_sec", "reduce_motion",
        ]
        for key in map.keys where !allowedKeys.contains(key) {
            throw OwoCtlError.invalidParams("unknown camera overlay state key '\(key)'")
        }
        let decoded: CameraOverlayState
        do {
            decoded = try JSONDecoder().decode(CameraOverlayState.self, from: data)
        } catch let ctlErr as OwoCtlError {
            throw ctlErr
        } catch {
            throw OwoCtlError.invalidParams("invalid camera overlay state fields: \(error)")
        }
        return decoded.clamped(nativeMinimalOnly: nativeMinimalOnly)
    }

    /// Builds a validated `CameraOverlayState` from live controller state and appearance configuration.
    public static func from(
        speakState: SpeakState,
        activeMeeting: MeetingSession?,
        enabled: Bool,
        skin: String,
        biome: String,
        palette: String,
        reduceMotion: Bool,
        nativeMinimalOnly: Bool = false
    ) -> CameraOverlayState {
        let recording = speakState.isListening
        let meeting = recording && (activeMeeting != nil)
        let elapsedSec: UInt32
        if case .listening(_, let elapsedMs, _) = speakState {
            elapsedSec = UInt32(min(UInt64(UInt32.max), elapsedMs / 1_000))
        } else {
            elapsedSec = 0
        }
        let safeSkin = supportedSkins.contains(skin) ? skin : "native-minimal"
        let safeBiome = SpeakRuntimeConfig.isSupportedBiome(biome) ? biome : SpeakRuntimeConfig.defaultDisplayBiome
        let safePalette = SpeakRuntimeConfig.isMinimalBiome(palette) ? palette : SpeakRuntimeConfig.defaultDisplayPalette
        return CameraOverlayState(
            enabled: enabled,
            recording: recording,
            meeting: meeting,
            skin: safeSkin,
            biome: safeBiome,
            palette: safePalette,
            elapsedSec: elapsedSec,
            reduceMotion: reduceMotion,
            nativeMinimalOnly: nativeMinimalOnly
        )
    }
}
