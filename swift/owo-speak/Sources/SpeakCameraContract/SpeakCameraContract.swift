import Foundation
import OwoCtlSwift
import OwoKit

/// Shared identifiers, stream UUIDs, and CoreMediaIO custom property FourCCs for OwO Speak's virtual camera.
///
/// Linked by `SpeakSkin`, `OwoSpeakApp`, and `OwO Speak Camera Extension` so host and system extension
/// share one compiled source of truth.
public enum CameraBridgeConstants {
    public static let providerName = "OwO Speak Camera"
    public static let providerManufacturer = "OwO Workshop"
    public static let virtualDeviceName = "OwO Speak Camera"
    public static let deviceModel = "OwO Speak Virtual Camera"
    public static let virtualDeviceUID = "dev.owo-workshop.owo-speak.camera-device"
    public static let extensionBundleIdentifier = "dev.owo-workshop.owo-speak.camera-extension"

    public static let deviceUUID = UUID(uuid: (
        0x9A, 0x1F, 0x3D, 0x20, 0x6B, 0x4E, 0x4C, 0x12,
        0x9A, 0x50, 0x0E, 0x05, 0xEA, 0x40, 0x00, 0x01
    ))
    public static let sourceStreamUUID = UUID(uuid: (
        0x9A, 0x1F, 0x3D, 0x20, 0x6B, 0x4E, 0x4C, 0x12,
        0x9A, 0x50, 0x0E, 0x05, 0xEA, 0x40, 0x00, 0x02
    ))
    public static let sinkStreamUUID = UUID(uuid: (
        0x9A, 0x1F, 0x3D, 0x20, 0x6B, 0x4E, 0x4C, 0x12,
        0x9A, 0x50, 0x0E, 0x05, 0xEA, 0x40, 0x00, 0x03
    ))

    public static let width: Int32 = 1280
    public static let height: Int32 = 720
    public static let frameRate: Int32 = 30
    public static let fallbackHoldoffNs: UInt64 = 1_000_000_000
    public static let maxOverlayStateBytes = 512

    /// Custom CMIO device property `'owoc'` (subscriber count integer).
    public static let subscriberCountFourCC: UInt32 = 0x6F776F63
    /// Custom CMIO device property `'owos'` (validated `<= 512 B` UTF-8 JSON overlay state).
    public static let overlayStateFourCC: UInt32 = 0x6F776F73

    public static let subscriberCountPropertyRawValue = "4cc_owoc_glob_0000"
    public static let overlayStatePropertyRawValue = "4cc_owos_glob_0000"

    public static let defaultOverlayStateJSON =
        "{\"biome\":\"minimal\",\"elapsed_sec\":0,\"enabled\":false,\"meeting\":false,\"palette\":\"slate-dark\",\"recording\":false,\"reduce_motion\":false,\"skin\":\"native-minimal\"}"
}

/// Single canonical display & `NATIVE_MINIMAL_ONLY` clamping policy shared across
/// `SpeakSkinRegistry`, `SpeakServiceDispatcher`, `CameraBridgeController`,
/// `CameraOverlayCompositor`, and `OwoSpeakCameraExtension`.
public enum SpeakDisplayPolicy {
    public static let nativeMinimalSkinSlug = "native-minimal"
    public static let pixelBiomeSkinSlug = "pixel-biome"
    public static let supportedSkins: Set<String> = [nativeMinimalSkinSlug, pixelBiomeSkinSlug]
    public static let defaultBiome = BiomeCatalog.defaultBiomeID
    public static let defaultColorScheme = BiomeCatalog.defaultColorSchemeID
    public static let defaultPixelBiome = "ancient-temple"

    /// Sole compile-time `-DNATIVE_MINIMAL_ONLY` check across `owo-speak`.
    public static var isCompileTimeNativeMinimalOnly: Bool {
        #if NATIVE_MINIMAL_ONLY
        return true
        #else
        return false
        #endif
    }

    public static func isEnforced(runtimeNativeMinimalOnly: Bool) -> Bool {
        isCompileTimeNativeMinimalOnly || runtimeNativeMinimalOnly
    }

    /// Canonical resolved display appearance after `NATIVE_MINIMAL_ONLY` clamping.
    public struct ResolvedAppearance: Sendable, Equatable, Hashable {
        public let skin: String
        public let biome: String
        public let palette: String
        public let isNativeMinimalOnlyEnforced: Bool

        public init(
            skin: String,
            biome: String,
            palette: String,
            isNativeMinimalOnlyEnforced: Bool
        ) {
            self.skin = skin
            self.biome = biome
            self.palette = palette
            self.isNativeMinimalOnlyEnforced = isNativeMinimalOnlyEnforced
        }
    }

    /// Zero-disk-I/O fast path when every slug is canonical; loads custom user packs otherwise.
    public static func resolveCatalogForLookup(
        _ slugs: [String],
        explicit: BiomeCatalog?
    ) -> BiomeCatalog {
        if let explicit { return explicit }
        let allCanonical = slugs.allSatisfy { raw in
            let slug = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            return slug.isEmpty
                || slug == BiomeCatalog.customColorSchemeID
                || BiomeCatalog.canonicalDescriptor(for: slug) != nil
                || BiomeCatalog.canonicalColorScheme(for: slug) != nil
        }
        return allCanonical ? BiomeCatalog.shared : BiomeCatalog.load()
    }

    /// Strict exact-lowercase biome allowlist check backed by `OwoKit.BiomeCatalog`.
    public static func isAllowedBiome(
        _ raw: String,
        catalog: BiomeCatalog,
        allowUnregisteredSlugs: Bool = false
    ) -> Bool {
        guard isExactLowercaseSlug(raw) else { return false }
        if catalog.contains(raw) { return true }
        return allowUnregisteredSlugs
            && raw != BiomeCatalog.customColorSchemeID
            && BiomeCatalog.isValidBiomeSlug(raw)
    }

    /// Strict exact-lowercase minimal palette/color-scheme allowlist check backed by `OwoKit.BiomeCatalog`.
    public static func isAllowedPalette(
        _ raw: String,
        catalog: BiomeCatalog,
        allowUnregisteredSlugs: Bool = false
    ) -> Bool {
        guard isExactLowercaseSlug(raw), raw != defaultBiome, !catalog.isPixel(raw) else {
            return false
        }
        if raw == BiomeCatalog.customColorSchemeID
            || catalog.colorScheme(for: raw) != nil
            || catalog.isMinimal(raw)
        {
            return true
        }
        return allowUnregisteredSlugs && BiomeCatalog.isValidColorSchemeSlug(raw)
    }

    private static func isExactLowercaseSlug(_ raw: String) -> Bool {
        !raw.isEmpty && raw == raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    }

    /// Resolves a minimal palette slug, falling back to `slate-dark` when none is valid.
    public static func resolveSafeMinimalPalette(
        palette rawPalette: String,
        biome rawBiome: String,
        catalog: BiomeCatalog,
        allowUnregisteredSlugs: Bool = false
    ) -> String {
        let p = rawPalette.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let b = rawBiome.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if p == BiomeCatalog.customColorSchemeID {
            return BiomeCatalog.customColorSchemeID
        }
        if catalog.colorScheme(for: p) != nil {
            return p
        }
        if p != defaultBiome && catalog.isMinimal(p) {
            return p
        }
        if allowUnregisteredSlugs && p != defaultBiome && BiomeCatalog.isValidColorSchemeSlug(p) && !catalog.isPixel(p) {
            return p
        }
        if b != defaultBiome && catalog.isMinimal(b) {
            return b
        }
        return defaultColorScheme
    }

    /// Canonical normalization and `NATIVE_MINIMAL_ONLY` clamping invariant shared by host and extension.
    ///
    /// When `NATIVE_MINIMAL_ONLY` is enforced (compile-time or runtime):
    /// - `skin` is forced to `"native-minimal"`.
    /// - `palette` resolves to the active minimal color scheme (or `"custom"` / `"slate-dark"`).
    /// - Any non-minimal `biome` is clamped to `palette == "custom" ? "minimal" : palette`, while
    ///   already-minimal biomes (`"minimal"`, presets, custom minimal packs) are preserved verbatim.
    public static func normalizeAndClampAppearance(
        skin rawSkin: String,
        biome rawBiome: String,
        palette rawPalette: String,
        nativeMinimalOnly: Bool = false,
        catalog: BiomeCatalog? = nil,
        allowUnregisteredSlugs: Bool = false
    ) -> ResolvedAppearance {
        let trimmedSkin = rawSkin.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let trimmedBiome = rawBiome.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let trimmedPalette = rawPalette.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let activeCatalog = resolveCatalogForLookup([trimmedBiome, trimmedPalette], explicit: catalog)
        let enforced = isEnforced(runtimeNativeMinimalOnly: nativeMinimalOnly)

        if enforced {
            // Under NATIVE_MINIMAL_ONLY, never keep an unregistered custom slug as the clamped minimal biome/palette.
            let safePalette = resolveSafeMinimalPalette(
                palette: trimmedPalette,
                biome: trimmedBiome,
                catalog: activeCatalog,
                allowUnregisteredSlugs: false
            )
            let effectiveBiome: String
            if activeCatalog.isMinimal(trimmedBiome) {
                effectiveBiome = trimmedBiome
            } else {
                effectiveBiome = (safePalette == BiomeCatalog.customColorSchemeID) ? defaultBiome : safePalette
            }
            return ResolvedAppearance(
                skin: nativeMinimalSkinSlug,
                biome: effectiveBiome,
                palette: safePalette,
                isNativeMinimalOnlyEnforced: true
            )
        }

        let biomeAllowed = isAllowedBiome(
            trimmedBiome,
            catalog: activeCatalog,
            allowUnregisteredSlugs: allowUnregisteredSlugs
        )
        let safeBiome = biomeAllowed ? trimmedBiome : defaultBiome
        let effectiveSkin: String
        if !biomeAllowed || activeCatalog.isMinimal(safeBiome) {
            effectiveSkin = nativeMinimalSkinSlug
        } else if supportedSkins.contains(trimmedSkin) {
            effectiveSkin = trimmedSkin
        } else {
            effectiveSkin = activeCatalog.skinSlug(for: safeBiome)
        }
        let effectivePalette = resolveSafeMinimalPalette(
            palette: trimmedPalette,
            biome: safeBiome,
            catalog: activeCatalog,
            allowUnregisteredSlugs: allowUnregisteredSlugs
        )
        return ResolvedAppearance(
            skin: effectiveSkin,
            biome: safeBiome,
            palette: effectivePalette,
            isNativeMinimalOnlyEnforced: false
        )
    }

    /// Applies `normalizeAndClampAppearance` to a `CameraOverlayState`.
    public static func normalizeAndClamp(
        _ state: CameraOverlayState,
        nativeMinimalOnly: Bool = false,
        catalog: BiomeCatalog? = nil,
        allowUnregisteredSlugs: Bool = false
    ) -> CameraOverlayState {
        let resolved = normalizeAndClampAppearance(
            skin: state.skin,
            biome: state.biome,
            palette: state.palette,
            nativeMinimalOnly: nativeMinimalOnly,
            catalog: catalog,
            allowUnregisteredSlugs: allowUnregisteredSlugs
        )
        return CameraOverlayState(
            uncheckedEnabled: state.enabled,
            recording: state.recording,
            meeting: state.meeting,
            skin: resolved.skin,
            biome: resolved.biome,
            palette: resolved.palette,
            elapsedSec: state.elapsedSec,
            reduceMotion: state.reduceMotion
        )
    }
}

/// Compact, strictly validated virtual camera overlay state (`<= 512 B` UTF-8 JSON).
///
/// Shared between `SpeakSkin`, `OwoSpeakApp`, and `OwoSpeakCameraExtension`. Fails closed on
/// oversized (`> 512 B`), malformed, or unknown-key/unknown-enum JSON payloads and delegates
/// all clamping to `SpeakDisplayPolicy.normalizeAndClamp`.
public struct CameraOverlayState: Sendable, Equatable, Hashable, Codable {
    public static let maxEncodedBytes = CameraBridgeConstants.maxOverlayStateBytes
    public static let supportedSkins: Set<String> = SpeakDisplayPolicy.supportedSkins
    public static let allowedKeys: Set<String> = [
        "enabled", "recording", "meeting", "skin", "biome", "palette", "elapsed_sec", "reduce_motion",
    ]

    public static var isCompileTimeNativeMinimalOnly: Bool {
        SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly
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

    fileprivate init(
        uncheckedEnabled enabled: Bool,
        recording: Bool,
        meeting: Bool,
        skin: String,
        biome: String,
        palette: String,
        elapsedSec: UInt32,
        reduceMotion: Bool
    ) {
        self.enabled = enabled
        self.recording = recording
        self.meeting = meeting
        self.skin = skin
        self.biome = biome
        self.palette = palette
        self.elapsedSec = elapsedSec
        self.reduceMotion = reduceMotion
    }

    public init(
        enabled: Bool = false,
        recording: Bool = false,
        meeting: Bool = false,
        skin: String = SpeakDisplayPolicy.nativeMinimalSkinSlug,
        biome: String = SpeakDisplayPolicy.defaultBiome,
        palette: String = SpeakDisplayPolicy.defaultColorScheme,
        elapsedSec: UInt32 = 0,
        reduceMotion: Bool = false,
        nativeMinimalOnly: Bool = false,
        catalog: BiomeCatalog? = nil
    ) {
        self.enabled = enabled
        self.recording = recording
        self.meeting = meeting
        self.elapsedSec = elapsedSec
        self.reduceMotion = reduceMotion

        let enforced = SpeakDisplayPolicy.isEnforced(runtimeNativeMinimalOnly: nativeMinimalOnly)
        // Preserve unrecognized fields so direct `validate()` / `encodeValidated()` still fails closed.
        if enforced {
            let activeCatalog = SpeakDisplayPolicy.resolveCatalogForLookup([biome, palette], explicit: catalog)
            if Self.hasValidFields(skin: skin, biome: biome, palette: palette, catalog: activeCatalog, allowUnregisteredSlugs: false) {
                let resolved = SpeakDisplayPolicy.normalizeAndClampAppearance(
                    skin: skin,
                    biome: biome,
                    palette: palette,
                    nativeMinimalOnly: true,
                    catalog: activeCatalog
                )
                self.skin = resolved.skin
                self.biome = resolved.biome
                self.palette = resolved.palette
            } else {
                self.skin = skin
                self.biome = biome
                self.palette = palette
            }
        } else {
            self.skin = skin
            self.biome = biome
            self.palette = palette
        }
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

        let activeCatalog = SpeakDisplayPolicy.resolveCatalogForLookup([rawBiome, rawPalette], explicit: nil)
        try Self.validateFields(
            skin: rawSkin,
            biome: rawBiome,
            palette: rawPalette,
            catalog: activeCatalog,
            allowUnregisteredSlugs: false
        )

        let resolved = SpeakDisplayPolicy.normalizeAndClampAppearance(
            skin: rawSkin,
            biome: rawBiome,
            palette: rawPalette,
            nativeMinimalOnly: false,
            catalog: activeCatalog
        )
        self.enabled = enabled
        self.recording = recording
        self.meeting = meeting
        self.skin = resolved.skin
        self.biome = resolved.biome
        self.palette = resolved.palette
        self.elapsedSec = elapsedSec
        self.reduceMotion = reduceMotion
    }

    public func encode(to encoder: Encoder) throws {
        let activeCatalog = SpeakDisplayPolicy.resolveCatalogForLookup([biome, palette], explicit: nil)
        try validate(catalog: activeCatalog)
        let effective = SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly
            ? SpeakDisplayPolicy.normalizeAndClamp(self, nativeMinimalOnly: true, catalog: activeCatalog)
            : self
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(effective.enabled, forKey: .enabled)
        try c.encode(effective.recording, forKey: .recording)
        try c.encode(effective.meeting, forKey: .meeting)
        try c.encode(effective.skin, forKey: .skin)
        try c.encode(effective.biome, forKey: .biome)
        try c.encode(effective.palette, forKey: .palette)
        try c.encode(effective.elapsedSec, forKey: .elapsedSec)
        try c.encode(effective.reduceMotion, forKey: .reduceMotion)
    }

    /// Returns the canonical clamped `CameraOverlayState` via `SpeakDisplayPolicy`.
    public func clamped(
        nativeMinimalOnly: Bool = false,
        catalog: BiomeCatalog? = nil,
        allowUnregisteredSlugs: Bool = false
    ) -> CameraOverlayState {
        guard SpeakDisplayPolicy.isEnforced(runtimeNativeMinimalOnly: nativeMinimalOnly) else {
            return self
        }
        guard Self.supportedSkins.contains(skin) else {
            return self
        }
        let activeCatalog = SpeakDisplayPolicy.resolveCatalogForLookup([biome, palette], explicit: catalog)
        return SpeakDisplayPolicy.normalizeAndClamp(
            self,
            nativeMinimalOnly: true,
            catalog: activeCatalog,
            allowUnregisteredSlugs: allowUnregisteredSlugs
        )
    }

    private static func hasValidFields(
        skin: String,
        biome: String,
        palette: String,
        catalog: BiomeCatalog,
        allowUnregisteredSlugs: Bool
    ) -> Bool {
        supportedSkins.contains(skin)
            && SpeakDisplayPolicy.isAllowedBiome(biome, catalog: catalog, allowUnregisteredSlugs: allowUnregisteredSlugs)
            && SpeakDisplayPolicy.isAllowedPalette(palette, catalog: catalog, allowUnregisteredSlugs: allowUnregisteredSlugs)
    }

    /// Validates allowlisted `skin`, `biome`, and `palette` values fail-closed against `OwoKit.BiomeCatalog`.
    public func validate(
        catalog: BiomeCatalog? = nil,
        allowUnregisteredSlugs: Bool = false
    ) throws {
        let activeCatalog = SpeakDisplayPolicy.resolveCatalogForLookup([biome, palette], explicit: catalog)
        try Self.validateFields(
            skin: skin,
            biome: biome,
            palette: palette,
            catalog: activeCatalog,
            allowUnregisteredSlugs: allowUnregisteredSlugs
        )
    }

    fileprivate static func validateFields(
        skin: String,
        biome: String,
        palette: String,
        catalog: BiomeCatalog,
        allowUnregisteredSlugs: Bool
    ) throws {
        guard supportedSkins.contains(skin) else {
            throw OwoCtlError.invalidParams("unsupported camera overlay skin '\(skin)'")
        }
        guard SpeakDisplayPolicy.isAllowedBiome(biome, catalog: catalog, allowUnregisteredSlugs: allowUnregisteredSlugs) else {
            throw OwoCtlError.invalidParams("unsupported camera overlay biome '\(biome)'")
        }
        guard SpeakDisplayPolicy.isAllowedPalette(palette, catalog: catalog, allowUnregisteredSlugs: allowUnregisteredSlugs) else {
            throw OwoCtlError.invalidParams("unsupported camera overlay palette '\(palette)'")
        }
    }

    /// Encodes to compact sorted UTF-8 JSON and guarantees `<= 512 B`.
    public func encodeValidated(
        catalog: BiomeCatalog? = nil,
        allowUnregisteredSlugs: Bool = false
    ) throws -> Data {
        let activeCatalog = SpeakDisplayPolicy.resolveCatalogForLookup([biome, palette], explicit: catalog)
        try validate(catalog: activeCatalog, allowUnregisteredSlugs: allowUnregisteredSlugs)
        let effective = SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly
            ? SpeakDisplayPolicy.normalizeAndClamp(
                self,
                nativeMinimalOnly: true,
                catalog: activeCatalog,
                allowUnregisteredSlugs: allowUnregisteredSlugs
            )
            : self
        let wireObj: [String: JSONValue] = [
            "enabled": .bool(effective.enabled),
            "recording": .bool(effective.recording),
            "meeting": .bool(effective.meeting),
            "skin": .string(effective.skin),
            "biome": .string(effective.biome),
            "palette": .string(effective.palette),
            "elapsed_sec": .uint(UInt64(effective.elapsedSec)),
            "reduce_motion": .bool(effective.reduceMotion),
        ]
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        let data = try encoder.encode(wireObj)
        guard data.count <= Self.maxEncodedBytes else {
            throw OwoCtlError.frameTooLarge(len: data.count, max: Self.maxEncodedBytes)
        }
        return data
    }

    /// Fail-closed decoder enforcing `1...512 B` UTF-8 JSON, exact known keys, strict JSON types,
    /// `OwoKit.BiomeCatalog` allowlists, and `SpeakDisplayPolicy.normalizeAndClamp`.
    public static func decodeValidated(
        from data: Data,
        nativeMinimalOnly: Bool = false,
        catalog: BiomeCatalog? = nil,
        allowUnregisteredSlugs: Bool = false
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
        guard map.count == allowedKeys.count, Set(map.keys) == allowedKeys else {
            let unknown = Set(map.keys).subtracting(allowedKeys).sorted()
            if let firstUnknown = unknown.first {
                throw OwoCtlError.invalidParams("unknown camera overlay state key '\(firstUnknown)'")
            }
            let missing = allowedKeys.subtracting(map.keys).sorted().joined(separator: ", ")
            throw OwoCtlError.invalidParams("missing camera overlay state key(s): \(missing)")
        }
        guard case .bool(let enabled) = map["enabled"],
              case .bool(let recording) = map["recording"],
              case .bool(let meeting) = map["meeting"],
              case .bool(let reduceMotion) = map["reduce_motion"]
        else {
            throw OwoCtlError.invalidParams("camera overlay boolean fields must be JSON booleans")
        }
        let elapsedSec: UInt32
        switch map["elapsed_sec"] {
        case .int(let i) where i >= 0 && i <= Int64(UInt32.max):
            elapsedSec = UInt32(i)
        case .uint(let u) where u <= UInt64(UInt32.max):
            elapsedSec = UInt32(u)
        default:
            throw OwoCtlError.invalidParams("camera overlay 'elapsed_sec' must be a UInt32 integer")
        }
        guard case .string(let skin) = map["skin"],
              case .string(let biome) = map["biome"],
              case .string(let palette) = map["palette"]
        else {
            throw OwoCtlError.invalidParams("camera overlay skin/biome/palette fields must be strings")
        }

        let activeCatalog = SpeakDisplayPolicy.resolveCatalogForLookup([biome, palette], explicit: catalog)
        try validateFields(
            skin: skin,
            biome: biome,
            palette: palette,
            catalog: activeCatalog,
            allowUnregisteredSlugs: allowUnregisteredSlugs
        )

        let rawState = CameraOverlayState(
            uncheckedEnabled: enabled,
            recording: recording,
            meeting: meeting,
            skin: skin,
            biome: biome,
            palette: palette,
            elapsedSec: elapsedSec,
            reduceMotion: reduceMotion
        )
        return SpeakDisplayPolicy.normalizeAndClamp(
            rawState,
            nativeMinimalOnly: nativeMinimalOnly,
            catalog: activeCatalog,
            allowUnregisteredSlugs: allowUnregisteredSlugs
        )
    }

    /// Builds a canonically normalized and clamped `CameraOverlayState` from primitive recording/display fields.
    public static func build(
        enabled: Bool,
        recording: Bool,
        meeting: Bool,
        elapsedSec: UInt32,
        skin: String,
        biome: String,
        palette: String,
        reduceMotion: Bool,
        nativeMinimalOnly: Bool = false,
        catalog: BiomeCatalog? = nil
    ) -> CameraOverlayState {
        let resolved = SpeakDisplayPolicy.normalizeAndClampAppearance(
            skin: skin,
            biome: biome,
            palette: palette,
            nativeMinimalOnly: nativeMinimalOnly,
            catalog: catalog
        )
        return CameraOverlayState(
            uncheckedEnabled: enabled,
            recording: recording,
            meeting: meeting,
            skin: resolved.skin,
            biome: resolved.biome,
            palette: resolved.palette,
            elapsedSec: elapsedSec,
            reduceMotion: reduceMotion
        )
    }
}

/// Compiled `'owos'` JSON validator invoked directly by `OwoSpeakCameraExtension` and tested in SwiftPM.
public enum CameraOverlayValidator {
    /// Validates and canonically clamps a raw `'owos'` UTF-8 JSON payload, returning sorted UTF-8 JSON `<= 512 B`.
    ///
    /// Note: Pass `allowUnregisteredSlugs: true` only inside the sandboxed CMIO system extension, which
    /// cannot scan `$OWO_HOME/packs/biomes/` on disk; non-minimal slugs still clamp under `NATIVE_MINIMAL_ONLY`.
    public static func validateJSON(
        _ raw: String,
        nativeMinimalOnly: Bool = false,
        catalog: BiomeCatalog? = nil,
        allowUnregisteredSlugs: Bool = false
    ) throws -> String {
        let state = try CameraOverlayState.decodeValidated(
            from: Data(raw.utf8),
            nativeMinimalOnly: nativeMinimalOnly,
            catalog: catalog,
            allowUnregisteredSlugs: allowUnregisteredSlugs
        )
        let data = try state.encodeValidated(
            catalog: catalog,
            allowUnregisteredSlugs: allowUnregisteredSlugs
        )
        guard let encoded = String(data: data, encoding: .utf8) else {
            throw OwoCtlError.invalidParams("failed to encode camera overlay state as UTF-8")
        }
        return encoded
    }
}
