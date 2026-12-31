import Darwin
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
import SpeakCameraContract

/// Deterministic plan produced when reconciling standalone `lkg-config.json` edits against `owod` `config.get`.
public struct StandaloneReconciliationPlan: Sendable, Equatable {
    public let entriesToSeed: [ConfigSetEntry]
    public let mergedConfig: SpeakRuntimeConfig

    public init(entriesToSeed: [ConfigSetEntry], mergedConfig: SpeakRuntimeConfig) {
        self.entriesToSeed = entriesToSeed
        self.mergedConfig = mergedConfig
    }
}

/// Full display + core runtime configuration owned by `SpeakSkin`.
///
/// Composes display-blind `SpeakCoreConfig` with global `display.*` preferences and `speak.native_minimal_only`
/// policy, backed directly by `OwoKit.BiomeCatalog` and `SpeakDisplayPolicy`.
public struct SpeakRuntimeConfig: Sendable, Equatable, Codable {
    public static let minOverlayTTLMs: UInt64 = SpeakCoreConfig.minOverlayTTLMs
    public static let maxOverlayTTLMs: UInt64 = SpeakCoreConfig.maxOverlayTTLMs
    public static let defaultDisplayBiome = SpeakDisplayPolicy.defaultBiome
    public static let defaultDisplayColorScheme = SpeakDisplayPolicy.defaultColorScheme
    public static let defaultPixelBiome = SpeakDisplayPolicy.defaultPixelBiome
    public static let defaultDisplayPalette = SpeakDisplayPolicy.defaultColorScheme
    public static let defaultPanelPosition = SpeakCoreConfig.defaultPanelPosition
    public static let defaultAutoPaste = SpeakCoreConfig.defaultAutoPaste
    public static let defaultLanguage = SpeakCoreConfig.defaultLanguage
    public static let defaultCameraOverlay = SpeakCoreConfig.defaultCameraOverlay
    public static let defaultNormalizeContractions = SpeakCoreConfig.defaultNormalizeContractions
    public static let defaultFilterDisfluencies = SpeakCoreConfig.defaultFilterDisfluencies
    public static let defaultConfig = SpeakRuntimeConfig(catalog: .shared)

    private static let knownSpeakKeys: [(dotted: String, short: String)] =
        SpeakCoreConfig.knownCoreKeys + [("speak.native_minimal_only", "native_minimal_only")]

    public let core: SpeakCoreConfig
    /// Legacy `speak.skin` value parsed for backward-compatible LKG decoding and stale-override auto-healing; never overrides `display.biome`.
    public let skinOverride: String?
    public let displayBiome: String
    public let displayColorScheme: String
    public let displayCustomPalette: [String: JSONValue]?
    public let displayPalette: String
    public let reduceMotion: Bool
    public let nativeMinimalOnly: Bool
    public let standaloneDirtyKeys: [String]
    private let resolvedSkinSlug: String

    // Core non-visual forwarding accessors.
    public var encrypt: Bool { core.encrypt }
    public var computeUnits: String { core.computeUnits }
    public var computeMode: CoreMLANEASREngine.ComputeMode { core.computeMode }
    public var overlayTTLMs: UInt64 { core.overlayTTLMs }
    public var panelPosition: String { core.panelPosition }
    public var autoPaste: Bool { core.autoPaste }
    public var language: String { core.language }
    public var cameraOverlay: Bool { core.cameraOverlay }
    public var normalizeContractions: Bool { core.normalizeContractions }
    public var filterDisfluencies: Bool { core.filterDisfluencies }
    public var postProcessorConfig: TranscriptPostProcessorConfig { core.postProcessorConfig }

    /// Resolved skin slug before `NATIVE_MINIMAL_ONLY` enforcement, derived strictly from unified global `display.biome`.
    public var skin: String { resolvedSkinSlug }

    enum CodingKeys: String, CodingKey {
        case skin = "speak.skin"
        case displayBiome = "display.biome"
        case displayColorScheme = "display.color_scheme"
        case displayCustomPalette = "display.custom_palette"
        case displayPalette = "display.palette"
        case reduceMotion = "display.reduce_motion"
        case accessibilityReduceMotion = "accessibility.reduce_motion"
        case nativeMinimalOnly = "speak.native_minimal_only"
        case standaloneDirtyKeys = "standalone_dirty_keys"
    }

    public init(
        skinOverride: String? = nil,
        displayBiome: String = SpeakRuntimeConfig.defaultDisplayBiome,
        displayColorScheme: String? = nil,
        displayCustomPalette: [String: JSONValue]? = nil,
        displayPalette: String? = nil,
        reduceMotion: Bool = false,
        encrypt: Bool = false,
        computeUnits: String = CoreMLANEASREngine.ComputeMode.cpuAndNeuralEngine.rawValue,
        overlayTTLMs: UInt64 = SpeakConstants.defaultOverlayTTLMs,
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
        let lookupSlugs = [displayBiome, displayColorScheme ?? "", displayPalette ?? ""]
        let activeCatalog = SpeakDisplayPolicy.resolveCatalogForLookup(lookupSlugs, explicit: catalog)
        self.skinOverride = Self.normalizeSkinOverride(skinOverride)
        let resolvedBiome = Self.normalizeBiome(displayBiome, catalog: activeCatalog)
        self.displayBiome = resolvedBiome

        // Canonical #596 `display.color_scheme` wins over deprecated `display.palette` when explicitly set.
        let explicitSchemeRaw = displayColorScheme?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let hasValidExplicitScheme = explicitSchemeRaw.map {
            !$0.isEmpty && $0 != BiomeCatalog.defaultBiomeID
                && !activeCatalog.isPixel($0)
                && ($0 == BiomeCatalog.customColorSchemeID || BiomeCatalog.isValidColorSchemeSlug($0))
        } ?? false

        let effectiveScheme: String
        if hasValidExplicitScheme, let explicitScheme = explicitSchemeRaw {
            effectiveScheme = explicitScheme
        } else if resolvedBiome != BiomeCatalog.defaultBiomeID,
                  let inferred = BiomeCatalog.resolveLegacyMinimalAlias(resolvedBiome)
        {
            effectiveScheme = inferred
        } else if let displayPalette {
            effectiveScheme = Self.normalizePalette(displayPalette, catalog: activeCatalog)
        } else {
            effectiveScheme = Self.defaultDisplayColorScheme
        }
        self.displayColorScheme = effectiveScheme
        self.displayCustomPalette = displayCustomPalette
        self.resolvedSkinSlug = activeCatalog.skinSlug(for: resolvedBiome)

        if activeCatalog.isMinimal(resolvedBiome) {
            self.displayPalette = (resolvedBiome == BiomeCatalog.defaultBiomeID) ? effectiveScheme : resolvedBiome
        } else if hasValidExplicitScheme {
            self.displayPalette = effectiveScheme
        } else if let displayPalette {
            self.displayPalette = Self.normalizePalette(displayPalette, catalog: activeCatalog)
        } else {
            self.displayPalette = effectiveScheme
        }

        self.reduceMotion = reduceMotion
        self.nativeMinimalOnly = nativeMinimalOnly
        self.standaloneDirtyKeys = Self.normalizeDirtyKeys(standaloneDirtyKeys)
        self.core = SpeakCoreConfig(
            encrypt: encrypt,
            computeUnits: computeUnits,
            overlayTTLMs: overlayTTLMs,
            panelPosition: panelPosition,
            autoPaste: autoPaste,
            language: language,
            cameraOverlay: cameraOverlay,
            normalizeContractions: normalizeContractions,
            filterDisfluencies: filterDisfluencies
        )
    }

    private init(
        core: SpeakCoreConfig,
        skinOverride: String?,
        validatedDisplayBiome: String,
        validatedDisplayColorScheme: String,
        validatedDisplayCustomPalette: [String: JSONValue]?,
        validatedSkinSlug: String,
        validatedDisplayPalette: String,
        reduceMotion: Bool,
        nativeMinimalOnly: Bool,
        standaloneDirtyKeys: [String]
    ) {
        self.core = core
        self.skinOverride = Self.normalizeSkinOverride(skinOverride)
        self.displayBiome = validatedDisplayBiome
        self.displayColorScheme = validatedDisplayColorScheme
        self.displayCustomPalette = validatedDisplayCustomPalette
        self.resolvedSkinSlug = validatedSkinSlug
        self.displayPalette = validatedDisplayPalette
        self.reduceMotion = reduceMotion
        self.nativeMinimalOnly = nativeMinimalOnly
        self.standaloneDirtyKeys = Self.normalizeDirtyKeys(standaloneDirtyKeys)
    }

    /// Source-compatible convenience initializer mapping `skin` onto a default `displayBiome`.
    public init(
        skin: String,
        encrypt: Bool = false,
        computeUnits: String = CoreMLANEASREngine.ComputeMode.cpuAndNeuralEngine.rawValue,
        overlayTTLMs: UInt64 = SpeakConstants.defaultOverlayTTLMs,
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
        let activeCatalog = SpeakDisplayPolicy.resolveCatalogForLookup([lower], explicit: nil)
        let derivedBiome: String
        if activeCatalog.contains(lower) {
            derivedBiome = lower
        } else if lower == SpeakDisplayPolicy.pixelBiomeSkinSlug {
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
            standaloneDirtyKeys: standaloneDirtyKeys,
            catalog: activeCatalog
        )
    }

    public init(from decoder: Decoder) throws {
        let core = try SpeakCoreConfig(from: decoder)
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
        let rawMinimal = try c.decodeIfPresent(Bool.self, forKey: .nativeMinimalOnly) ?? false
        let rawDirty = try c.decodeIfPresent([String].self, forKey: .standaloneDirtyKeys) ?? []
        self.init(
            skinOverride: rawSkin,
            displayBiome: resolvedBiome,
            displayColorScheme: rawColorScheme,
            displayCustomPalette: rawCustomPalette,
            displayPalette: rawPalette,
            reduceMotion: rawReduceMotion,
            encrypt: core.encrypt,
            computeUnits: core.computeUnits,
            overlayTTLMs: core.overlayTTLMs,
            nativeMinimalOnly: rawMinimal,
            panelPosition: core.panelPosition,
            autoPaste: core.autoPaste,
            language: core.language,
            cameraOverlay: core.cameraOverlay,
            normalizeContractions: core.normalizeContractions,
            filterDisfluencies: core.filterDisfluencies,
            standaloneDirtyKeys: rawDirty
        )
    }

    public func encode(to encoder: Encoder) throws {
        try core.encode(to: encoder)
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encodeIfPresent(skinOverride, forKey: .skin)
        try c.encode(displayBiome, forKey: .displayBiome)
        try c.encode(displayColorScheme, forKey: .displayColorScheme)
        try c.encodeIfPresent(displayCustomPalette, forKey: .displayCustomPalette)
        try c.encode(displayPalette, forKey: .displayPalette)
        try c.encode(reduceMotion, forKey: .reduceMotion)
        try c.encode(nativeMinimalOnly, forKey: .nativeMinimalOnly)
        if !standaloneDirtyKeys.isEmpty {
            try c.encode(standaloneDirtyKeys, forKey: .standaloneDirtyKeys)
        }
    }

    /// Parses `owod` `config.get` responses supporting wrapped `{"config": {...}}` and flat/nested `speak.*` + `display.*` maps.
    public static func parse(
        fromConfigResult result: [String: JSONValue],
        defaults: SpeakRuntimeConfig = .defaultConfig,
        catalog: BiomeCatalog = BiomeCatalog.load()
    ) -> SpeakRuntimeConfig {
        let parsedCore = SpeakCoreConfig.parse(fromConfigResult: result, defaults: defaults.core)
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
        let isAuthoritativeConfigSnapshot = result["config"]?.objectValue != nil
        let effectiveDisplayColorScheme: String?
        if let rawDisplayColorScheme {
            effectiveDisplayColorScheme = rawDisplayColorScheme
        } else if explicitBiomeInvalid {
            effectiveDisplayColorScheme = Self.defaultDisplayColorScheme
        } else if rawDisplayPalette != nil {
            effectiveDisplayColorScheme = nil
        } else if isAuthoritativeConfigSnapshot {
            effectiveDisplayColorScheme = (rawDisplayBiome == nil) ? Self.defaultDisplayColorScheme : nil
        } else {
            effectiveDisplayColorScheme = (rawDisplayBiome == nil) ? defaults.displayColorScheme : nil
        }
        let effectiveDisplayPalette: String?
        if explicitBiomeInvalid {
            effectiveDisplayPalette = Self.defaultDisplayPalette
        } else if let rawDisplayPalette {
            effectiveDisplayPalette = rawDisplayPalette
        } else if rawDisplayColorScheme != nil {
            effectiveDisplayPalette = nil
        } else {
            effectiveDisplayPalette = defaults.displayPalette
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
        let nativeMinimalOnly = lookupSpeak("speak.native_minimal_only", shortKey: "native_minimal_only")?.boolValue
            ?? defaults.nativeMinimalOnly

        return SpeakRuntimeConfig(
            skinOverride: skinOverride,
            displayBiome: displayBiome,
            displayColorScheme: effectiveDisplayColorScheme,
            displayCustomPalette: effectiveCustomPalette,
            displayPalette: effectiveDisplayPalette,
            reduceMotion: reduceMotion,
            encrypt: parsedCore.encrypt,
            computeUnits: parsedCore.computeUnits,
            overlayTTLMs: parsedCore.overlayTTLMs,
            nativeMinimalOnly: nativeMinimalOnly,
            panelPosition: parsedCore.panelPosition,
            autoPaste: parsedCore.autoPaste,
            language: parsedCore.language,
            cameraOverlay: parsedCore.cameraOverlay,
            normalizeContractions: parsedCore.normalizeContractions,
            filterDisfluencies: parsedCore.filterDisfluencies,
            catalog: catalog
        )
    }

    public static func explicitSpeakKeys(inConfigResult result: [String: JSONValue]) -> Set<String> {
        let root = result["config"]?.objectValue ?? result
        let nestedSpeak = root["speak"]?.objectValue
        var present = SpeakCoreConfig.explicitCoreKeys(inConfigResult: result)
        let minimalVal = root["speak.native_minimal_only"] ?? nestedSpeak?["native_minimal_only"]
        if let minimalVal, minimalVal != .null {
            present.insert("speak.native_minimal_only")
        }
        return present
    }

    public func jsonValue(forSpeakKey key: String) -> JSONValue? {
        if let coreVal = core.jsonValue(forCoreKey: key) {
            return coreVal
        }
        switch key {
        case "speak.skin": return .string(skinOverride ?? "auto")
        case "speak.native_minimal_only": return .bool(nativeMinimalOnly)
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

        if key == "speak.skin" {
            guard let raw = value.stringValue else {
                throw OwoCtlError.invalidParams("speak.skin requires a string value")
            }
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            guard trimmed == "auto" || trimmed.isEmpty else {
                throw OwoCtlError.invalidParams("speak.skin override '\(raw)' is disabled; update global display.biome instead")
            }
            return SpeakRuntimeConfig(
                core: core,
                skinOverride: nil,
                validatedDisplayBiome: displayBiome,
                validatedDisplayColorScheme: displayColorScheme,
                validatedDisplayCustomPalette: displayCustomPalette,
                validatedSkinSlug: resolvedSkinSlug,
                validatedDisplayPalette: displayPalette,
                reduceMotion: reduceMotion,
                nativeMinimalOnly: nativeMinimalOnly,
                standaloneDirtyKeys: standaloneDirtyKeys
            )
        }

        if key == "speak.native_minimal_only" {
            guard let b = value.boolValue else {
                throw OwoCtlError.invalidParams("speak.native_minimal_only requires a boolean value")
            }
            var nextDirty = standaloneDirtyKeys
            if markStandaloneDirty {
                nextDirty.append(key)
            }
            return SpeakRuntimeConfig(
                core: core,
                skinOverride: skinOverride,
                validatedDisplayBiome: displayBiome,
                validatedDisplayColorScheme: displayColorScheme,
                validatedDisplayCustomPalette: displayCustomPalette,
                validatedSkinSlug: resolvedSkinSlug,
                validatedDisplayPalette: displayPalette,
                reduceMotion: reduceMotion,
                nativeMinimalOnly: b,
                standaloneDirtyKeys: nextDirty
            )
        }

        let updatedCore = try core.updatingCoreSetting(key: key, value: value)
        var nextDirty = standaloneDirtyKeys
        if markStandaloneDirty {
            nextDirty.append(key)
        }
        return SpeakRuntimeConfig(
            core: updatedCore,
            skinOverride: skinOverride,
            validatedDisplayBiome: displayBiome,
            validatedDisplayColorScheme: displayColorScheme,
            validatedDisplayCustomPalette: displayCustomPalette,
            validatedSkinSlug: resolvedSkinSlug,
            validatedDisplayPalette: displayPalette,
            reduceMotion: reduceMotion,
            nativeMinimalOnly: nativeMinimalOnly,
            standaloneDirtyKeys: nextDirty
        )
    }

    /// Updates global `display.biome` / `display.color_scheme` backed by `OwoKit.BiomeCatalog`.
    public func updatingDisplayBiome(
        _ rawBiome: String,
        skinOverride nextSkinOverride: String? = nil,
        catalog: BiomeCatalog? = nil
    ) throws -> SpeakRuntimeConfig {
        let lower = rawBiome.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let activeCatalog = SpeakDisplayPolicy.resolveCatalogForLookup([lower], explicit: catalog)
        guard activeCatalog.contains(lower) else {
            throw OwoCtlError.invalidParams("display.biome must be a canonical or installed BiomePack (got '\(rawBiome)')")
        }
        let isColorSchemePreset = activeCatalog.colorScheme(for: lower) != nil
        let canonicalBiome = isColorSchemePreset ? BiomeCatalog.defaultBiomeID : lower
        let nextScheme = isColorSchemePreset ? lower : displayColorScheme
        return SpeakRuntimeConfig(
            core: core,
            skinOverride: nextSkinOverride,
            validatedDisplayBiome: canonicalBiome,
            validatedDisplayColorScheme: nextScheme,
            validatedDisplayCustomPalette: displayCustomPalette,
            validatedSkinSlug: activeCatalog.skinSlug(for: canonicalBiome),
            validatedDisplayPalette: activeCatalog.isMinimal(canonicalBiome) ? nextScheme : displayPalette,
            reduceMotion: reduceMotion,
            nativeMinimalOnly: nativeMinimalOnly,
            standaloneDirtyKeys: standaloneDirtyKeys
        )
    }

    public func clearingSkinOverride() -> SpeakRuntimeConfig {
        guard skinOverride != nil else { return self }
        return SpeakRuntimeConfig(
            core: core,
            skinOverride: nil,
            validatedDisplayBiome: displayBiome,
            validatedDisplayColorScheme: displayColorScheme,
            validatedDisplayCustomPalette: displayCustomPalette,
            validatedSkinSlug: resolvedSkinSlug,
            validatedDisplayPalette: displayPalette,
            reduceMotion: reduceMotion,
            nativeMinimalOnly: nativeMinimalOnly,
            standaloneDirtyKeys: standaloneDirtyKeys
        )
    }

    public func withStandaloneDirtyKeys(_ keys: [String]) -> SpeakRuntimeConfig {
        SpeakRuntimeConfig(
            core: core,
            skinOverride: skinOverride,
            validatedDisplayBiome: displayBiome,
            validatedDisplayColorScheme: displayColorScheme,
            validatedDisplayCustomPalette: displayCustomPalette,
            validatedSkinSlug: resolvedSkinSlug,
            validatedDisplayPalette: displayPalette,
            reduceMotion: reduceMotion,
            nativeMinimalOnly: nativeMinimalOnly,
            standaloneDirtyKeys: keys
        )
    }

    public func clearingStandaloneDirtyKeys() -> SpeakRuntimeConfig {
        withStandaloneDirtyKeys([])
    }

    public static func reconcileStandalone(
        localLKG: SpeakRuntimeConfig,
        remoteConfigResult: [String: JSONValue]
    ) -> StandaloneReconciliationPlan {
        let remoteExplicit = explicitSpeakKeys(inConfigResult: remoteConfigResult)
        var merged = parse(fromConfigResult: remoteConfigResult)
        var entriesToSeed: [ConfigSetEntry] = []

        for key in localLKG.standaloneDirtyKeys where key.hasPrefix("speak.") {
            guard !remoteExplicit.contains(key), let localVal = localLKG.jsonValue(forSpeakKey: key) else {
                continue
            }
            do {
                merged = try merged.updatingSpeakSetting(key: key, value: localVal, markStandaloneDirty: false)
                entriesToSeed.append(ConfigSetEntry(key: key, value: localVal))
            } catch {
                FileHandle.standardError.write(
                    Data("Warning: skipped invalid standalone LKG setting '\(key)' during reconcile: \(error)\n".utf8)
                )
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
        SpeakCoreConfig.defaultLKGURL(environment: environment)
    }

    public static func saveLKG(_ config: SpeakRuntimeConfig, to url: URL = defaultLKGURL()) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let data = try encoder.encode(config)
        try SpeakVault.atomicWrite0600(data: data, to: url, ensureSecureParent: true)
    }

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
        return SpeakDisplayPolicy.supportedSkins.contains(trimmed) ? trimmed : nil
    }

    private static func resolveBiomeWithLegacyFallback(
        explicitBiome: String?,
        legacyPalette: String?,
        fallback: String,
        catalog: BiomeCatalog? = nil
    ) -> String {
        if let explicitBiome {
            let active = SpeakDisplayPolicy.resolveCatalogForLookup([explicitBiome], explicit: catalog)
            return normalizeBiome(explicitBiome, catalog: active)
        }
        if let legacyPalette {
            let trimmed = legacyPalette.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            let active = SpeakDisplayPolicy.resolveCatalogForLookup([trimmed], explicit: catalog)
            if active.isMinimal(trimmed) {
                return trimmed
            }
        }
        let active = SpeakDisplayPolicy.resolveCatalogForLookup([fallback], explicit: catalog)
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
        guard trimmed != BiomeCatalog.defaultBiomeID, !catalog.isPixel(trimmed) else {
            return defaultDisplayPalette
        }
        if trimmed == BiomeCatalog.customColorSchemeID
            || catalog.colorScheme(for: trimmed) != nil
            || catalog.isMinimal(trimmed)
        {
            return trimmed
        }
        return defaultDisplayPalette
    }

    private static func normalizeDirtyKeys(_ raw: [String]) -> [String] {
        let allowed = Set(knownSpeakKeys.map(\.dotted))
        return Array(Set(raw.filter { allowed.contains($0) })).sorted()
    }
    /// Validates a `role=product` `speak.*` `config.set` batch against the closed Speak key/value schema.
    public static func validateSpeakConfigEntries(_ entries: [ConfigSetEntry]) throws {
        guard !entries.isEmpty else {
            throw OwoCtlError.invalidParams("config.set requires at least one entry")
        }
        var probe = SpeakRuntimeConfig.defaultConfig
        for entry in entries {
            try entry.validate()
            probe = try probe.updatingSpeakSetting(
                key: entry.key,
                value: entry.value,
                markStandaloneDirty: false
            )
        }
    }

    /// Allowlists and validates `speak.*` and canonical global `display.*` entries before `role=client` `config.set`.
    public static func validateGlobalConfigEntries(_ entries: [ConfigSetEntry]) throws {
        guard !entries.isEmpty else {
            throw OwoCtlError.invalidParams("config.set requires at least one entry")
        }
        var probe = SpeakRuntimeConfig.defaultConfig
        for entry in entries {
            try entry.validate()
            if entry.key.hasPrefix("speak.") {
                probe = try probe.updatingSpeakSetting(
                    key: entry.key,
                    value: entry.value,
                    markStandaloneDirty: false
                )
            } else if entry.key == "display.biome" || entry.key == "display.color_scheme" {
                guard let str = entry.value.stringValue else {
                    throw OwoCtlError.invalidParams("\(entry.key) requires a string value")
                }
                try validatePrintableField(str, field: entry.key, maxLen: 64)
            } else if entry.key == "display.custom_palette" {
                switch entry.value {
                case .object, .null:
                    break
                default:
                    throw OwoCtlError.invalidParams("display.custom_palette requires an object or null value")
                }
            } else {
                throw OwoCtlError.invalidParams("unsupported global config.set key '\(entry.key)'")
            }
        }
    }
}
