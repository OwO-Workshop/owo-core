import Foundation
import OwoCtlSwift
import OwoKit

// MARK: - Vault Documents & Standalone LKG Config

/// Persisted `macros.json` schema inside `~/.owo/products/macros/`.
public struct MacroVaultDocument: Codable, Sendable, Equatable {
    public static let currentSchemaVersion = removeDefaultCmdOCompareSchemaVersion
    /// Existing installs below schema 3 strip the legacy auto-seeded global ⌘O compare bindings once (#36).
    public static let removeDefaultCmdOCompareSchemaVersion = 3
    static let legacyCmdOCompareBindingIds: Set<String> = [
        "global_cmd_o_compare_wispr",
        "global_cmd_o_compare_wispr_stop",
    ]

    public let schemaVersion: Int
    public let bindings: [MacroBinding]

    enum CodingKeys: String, CodingKey {
        case schemaVersion = "schema_version"
        case bindings
    }

    public init(schemaVersion: Int = MacroVaultDocument.currentSchemaVersion, bindings: [MacroBinding]) {
        self.schemaVersion = schemaVersion
        self.bindings = bindings
    }
}

/// Reconciliation plan produced on first connect to `owod` when standalone edits exist.
public struct MacroStandaloneReconciliationPlan: Sendable, Equatable {
    public let entriesToSeed: [ConfigSetEntry]
    public let mergedConfig: MacroLKGConfig

    public init(entriesToSeed: [ConfigSetEntry], mergedConfig: MacroLKGConfig) {
        self.entriesToSeed = entriesToSeed
        self.mergedConfig = mergedConfig
    }
}

/// Persisted `lkg-config.json` schema for standalone resilience and zero-migration `owod` upgrade.
public struct MacroLKGConfig: Codable, Sendable, Equatable {
    public static let chordWindowKey = "macros.chord_window_ms"
    public static let doubleTapWindowKey = "macros.double_tap_window_ms"
    public static let holdThresholdKey = "macros.hold_threshold_ms"
    public static let seizeWootingUwUKey = "macros.seize_wooting_uwu"
    public static let displayBiomeKey = "display.biome"
    public static let displayColorSchemeKey = "display.color_scheme"
    public static let displayCustomPaletteKey = "display.custom_palette"
    public static let appearanceBiomeKey = "appearance.biome"

    public static let defaultDisplayBiome = BiomeCatalog.defaultBiomeID
    public static let defaultDisplayColorScheme = BiomeCatalog.defaultColorSchemeID

    private static let legacyDisplayPaletteKey = "display.palette"
    private static let legacyAppearancePaletteKey = "appearance.palette"

    public let chordWindowMs: UInt64
    public let doubleTapWindowMs: UInt64
    public let holdThresholdMs: UInt64
    public let seizeWootingUwU: Bool
    public let displayBiome: String
    public let displayColorScheme: String
    public let displayCustomPalette: [String: JSONValue]?
    public let configRev: UInt64
    public let standaloneDirtyKeys: [String]

    enum CodingKeys: String, CodingKey {
        case chordWindowMs = "chord_window_ms"
        case doubleTapWindowMs = "double_tap_window_ms"
        case holdThresholdMs = "hold_threshold_ms"
        case seizeWootingUwU = "seize_wooting_uwu"
        case displayBiome = "display_biome"
        case displayColorScheme = "display_color_scheme"
        case displayCustomPalette = "display_custom_palette"
        case configRev = "config_rev"
        case standaloneDirtyKeys = "standalone_dirty_keys"
    }

    private enum LegacyCodingKeys: String, CodingKey {
        case displayPalette = "display_palette"
    }

    public static let `default` = MacroLKGConfig()

    public init(
        chordWindowMs: UInt64 = DEFAULT_CHORD_WINDOW_MS,
        doubleTapWindowMs: UInt64 = DEFAULT_DOUBLE_TAP_WINDOW_MS,
        holdThresholdMs: UInt64 = DEFAULT_HOLD_THRESHOLD_MS,
        seizeWootingUwU: Bool = false,
        displayBiome: String = MacroLKGConfig.defaultDisplayBiome,
        displayColorScheme: String? = nil,
        displayCustomPalette: [String: JSONValue]? = nil,
        configRev: UInt64 = 0,
        standaloneDirtyKeys: [String] = []
    ) {
        self.chordWindowMs = Self.clamp(chordWindowMs, min: 10, max: 200)
        self.doubleTapWindowMs = Self.clamp(doubleTapWindowMs, min: 100, max: 600)
        self.holdThresholdMs = Self.clamp(holdThresholdMs, min: 200, max: 2_000)
        self.seizeWootingUwU = seizeWootingUwU
        let normBiome = Self.normalizeToken(displayBiome, fallback: Self.defaultDisplayBiome)
        self.displayBiome = normBiome
        let inferredScheme: String
        if let explicit = displayColorScheme, !explicit.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            inferredScheme = Self.normalizeToken(explicit, fallback: Self.defaultDisplayColorScheme)
        } else if let aliasScheme = BiomeCatalog.resolveLegacyMinimalAlias(normBiome) {
            inferredScheme = aliasScheme
        } else {
            inferredScheme = Self.defaultDisplayColorScheme
        }
        self.displayColorScheme = inferredScheme
        self.displayCustomPalette = displayCustomPalette
        self.configRev = configRev
        self.standaloneDirtyKeys = Array(Set(standaloneDirtyKeys)).sorted()
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let chord = try c.decodeIfPresent(UInt64.self, forKey: .chordWindowMs) ?? DEFAULT_CHORD_WINDOW_MS
        let doubleTap = try c.decodeIfPresent(UInt64.self, forKey: .doubleTapWindowMs) ?? DEFAULT_DOUBLE_TAP_WINDOW_MS
        let hold = try c.decodeIfPresent(UInt64.self, forKey: .holdThresholdMs) ?? DEFAULT_HOLD_THRESHOLD_MS
        let seize = try c.decodeIfPresent(Bool.self, forKey: .seizeWootingUwU) ?? false
        let decodedBiome = Self.nonEmptyTrimmed(try c.decodeIfPresent(String.self, forKey: .displayBiome))
        let decodedScheme = Self.nonEmptyTrimmed(try c.decodeIfPresent(String.self, forKey: .displayColorScheme))
        let decodedCustom = try c.decodeIfPresent([String: JSONValue].self, forKey: .displayCustomPalette)
        let biome: String
        if let decodedBiome {
            biome = decodedBiome
        } else {
            let legacy = try decoder.container(keyedBy: LegacyCodingKeys.self)
            biome = Self.nonEmptyTrimmed(try legacy.decodeIfPresent(String.self, forKey: .displayPalette))
                ?? Self.defaultDisplayBiome
        }
        let rev = try c.decodeIfPresent(UInt64.self, forKey: .configRev) ?? 0
        let dirty = try c.decodeIfPresent([String].self, forKey: .standaloneDirtyKeys) ?? []
        self.init(
            chordWindowMs: chord,
            doubleTapWindowMs: doubleTap,
            holdThresholdMs: hold,
            seizeWootingUwU: seize,
            displayBiome: biome,
            displayColorScheme: decodedScheme,
            displayCustomPalette: decodedCustom,
            configRev: rev,
            standaloneDirtyKeys: dirty
        )
    }

    public var timingConfig: GestureTimingConfig {
        GestureTimingConfig(
            chordWindowMs: chordWindowMs,
            doubleTapWindowMs: doubleTapWindowMs,
            holdThresholdMs: holdThresholdMs
        )
    }

    public func withConfigRev(_ rev: UInt64) -> MacroLKGConfig {
        MacroLKGConfig(
            chordWindowMs: chordWindowMs,
            doubleTapWindowMs: doubleTapWindowMs,
            holdThresholdMs: holdThresholdMs,
            seizeWootingUwU: seizeWootingUwU,
            displayBiome: displayBiome,
            displayColorScheme: displayColorScheme,
            displayCustomPalette: displayCustomPalette,
            configRev: max(configRev, rev),
            standaloneDirtyKeys: standaloneDirtyKeys
        )
    }

    public func clearingStandaloneDirtyKeys() -> MacroLKGConfig {
        MacroLKGConfig(
            chordWindowMs: chordWindowMs,
            doubleTapWindowMs: doubleTapWindowMs,
            holdThresholdMs: holdThresholdMs,
            seizeWootingUwU: seizeWootingUwU,
            displayBiome: displayBiome,
            displayColorScheme: displayColorScheme,
            displayCustomPalette: displayCustomPalette,
            configRev: configRev,
            standaloneDirtyKeys: []
        )
    }

    public func withStandaloneDirtyKeys(_ keys: [String]) -> MacroLKGConfig {
        MacroLKGConfig(
            chordWindowMs: chordWindowMs,
            doubleTapWindowMs: doubleTapWindowMs,
            holdThresholdMs: holdThresholdMs,
            seizeWootingUwU: seizeWootingUwU,
            displayBiome: displayBiome,
            displayColorScheme: displayColorScheme,
            displayCustomPalette: displayCustomPalette,
            configRev: configRev,
            standaloneDirtyKeys: keys
        )
    }

    public func withDisplayTheme(
        biome: String?,
        colorScheme: String? = nil,
        customPalette: [String: JSONValue]? = nil
    ) -> MacroLKGConfig {
        guard let biome = Self.nonEmptyTrimmed(biome) else {
            return self
        }
        let nextScheme = colorScheme
            ?? ((biome != BiomeCatalog.defaultBiomeID) ? BiomeCatalog.resolveLegacyMinimalAlias(biome) : nil)
            ?? displayColorScheme
        return MacroLKGConfig(
            chordWindowMs: chordWindowMs,
            doubleTapWindowMs: doubleTapWindowMs,
            holdThresholdMs: holdThresholdMs,
            seizeWootingUwU: seizeWootingUwU,
            displayBiome: biome,
            displayColorScheme: nextScheme,
            displayCustomPalette: customPalette ?? displayCustomPalette,
            configRev: configRev,
            standaloneDirtyKeys: standaloneDirtyKeys
        )
    }

    public func jsonValue(forMacrosKey key: String) -> JSONValue? {
        switch key {
        case Self.chordWindowKey: return .int(Int64(clamping: chordWindowMs))
        case Self.doubleTapWindowKey: return .int(Int64(clamping: doubleTapWindowMs))
        case Self.holdThresholdKey: return .int(Int64(clamping: holdThresholdMs))
        case Self.seizeWootingUwUKey: return .bool(seizeWootingUwU)
        default: return nil
        }
    }

    public func updating(key: String, value: JSONValue, markStandaloneDirty: Bool) throws -> MacroLKGConfig {
        var chord = chordWindowMs
        var doubleTap = doubleTapWindowMs
        var hold = holdThresholdMs
        var seize = seizeWootingUwU

        switch key {
        case Self.chordWindowKey:
            guard let v = value.uintValue else {
                throw OwoCtlError.invalidParams("\(key) must be an unsigned integer")
            }
            chord = Self.clamp(v, min: 10, max: 200)
        case Self.doubleTapWindowKey:
            guard let v = value.uintValue else {
                throw OwoCtlError.invalidParams("\(key) must be an unsigned integer")
            }
            doubleTap = Self.clamp(v, min: 100, max: 600)
        case Self.holdThresholdKey:
            guard let v = value.uintValue else {
                throw OwoCtlError.invalidParams("\(key) must be an unsigned integer")
            }
            hold = Self.clamp(v, min: 200, max: 2_000)
        case Self.seizeWootingUwUKey:
            guard let b = value.boolValue else {
                throw OwoCtlError.invalidParams("\(key) must be a boolean")
            }
            seize = b
        default:
            throw OwoCtlError.invalidParams("unsupported macros config key '\(key)'")
        }

        var dirty = Set(standaloneDirtyKeys)
        if markStandaloneDirty {
            dirty.insert(key)
        }
        return MacroLKGConfig(
            chordWindowMs: chord,
            doubleTapWindowMs: doubleTap,
            holdThresholdMs: hold,
            seizeWootingUwU: seize,
            displayBiome: displayBiome,
            displayColorScheme: displayColorScheme,
            displayCustomPalette: displayCustomPalette,
            configRev: configRev,
            standaloneDirtyKeys: Array(dirty)
        )
    }

    /// Parses `macros.*` and authoritative `display.biome`, `display.color_scheme`, and
    /// `display.custom_palette` (with legacy `display.palette` fallback only when `display.biome`
    /// is absent) from an `owod` `config.get` result dictionary.
    public static func parse(fromConfigResult raw: [String: JSONValue]) -> MacroLKGConfig {
        let map = raw["config"]?.objectValue ?? raw
        let rev = raw["config_rev"]?.uintValue ?? 0
        let chord = lookup(key: chordWindowKey, in: map)?.uintValue ?? DEFAULT_CHORD_WINDOW_MS
        let doubleTap = lookup(key: doubleTapWindowKey, in: map)?.uintValue ?? DEFAULT_DOUBLE_TAP_WINDOW_MS
        let hold = lookup(key: holdThresholdKey, in: map)?.uintValue ?? DEFAULT_HOLD_THRESHOLD_MS
        let seize = lookup(key: seizeWootingUwUKey, in: map)?.boolValue ?? false
        let rawBiome = parseDisplayBiome(in: map) ?? defaultDisplayBiome
        let explicitScheme = lookupNonEmptyString(key: displayColorSchemeKey, in: map)
        let customPalette = lookup(key: displayCustomPaletteKey, in: map)?.objectValue
        let effectiveScheme: String
        if let explicitScheme {
            effectiveScheme = explicitScheme
        } else if let aliasScheme = BiomeCatalog.resolveLegacyMinimalAlias(rawBiome) {
            effectiveScheme = aliasScheme
        } else {
            effectiveScheme = defaultDisplayColorScheme
        }
        return MacroLKGConfig(
            chordWindowMs: chord,
            doubleTapWindowMs: doubleTap,
            holdThresholdMs: hold,
            seizeWootingUwU: seize,
            displayBiome: rawBiome,
            displayColorScheme: effectiveScheme,
            displayCustomPalette: customPalette,
            configRev: rev,
            standaloneDirtyKeys: []
        )
    }

    public static func isDisplayOrAppearanceKey(_ key: String) -> Bool {
        key.hasPrefix("display.") || key.hasPrefix("appearance.")
    }

    /// Resolves `display.biome` (falling back to `appearance.biome`, then legacy `display.palette` /
    /// `appearance.palette` only when biome is absent) across flat dotted and nested maps.
    static func parseDisplayBiome(in map: [String: JSONValue]) -> String? {
        lookupNonEmptyString(key: displayBiomeKey, in: map)
            ?? lookupNonEmptyString(key: appearanceBiomeKey, in: map)
            ?? lookupNonEmptyString(key: legacyDisplayPaletteKey, in: map)
            ?? lookupNonEmptyString(key: legacyAppearancePaletteKey, in: map)
    }

    static func nonEmptyTrimmed(_ raw: String?) -> String? {
        guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines),
              !trimmed.isEmpty
        else {
            return nil
        }
        return trimmed
    }

    private static func lookupNonEmptyString(key: String, in map: [String: JSONValue]) -> String? {
        if let direct = nonEmptyTrimmed(map[key]?.stringValue) {
            return direct
        }
        let parts = key.split(separator: ".", maxSplits: 1)
        if parts.count == 2 {
            return nonEmptyTrimmed(map[String(parts[0])]?.objectValue?[String(parts[1])]?.stringValue)
        }
        return nil
    }

    private static func normalizeToken(_ raw: String, fallback: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return trimmed.isEmpty ? fallback : trimmed
    }

    /// Reconciles local standalone dirty `macros.*` edits against remote `owod` `config.get` on first connect:
    /// only `macros.*` keys present in `localLKG.standaloneDirtyKeys` and NOT explicitly set on `owod` are seeded.
    public static func reconcileStandalone(
        localLKG: MacroLKGConfig,
        remoteConfigResult: [String: JSONValue]
    ) -> MacroStandaloneReconciliationPlan {
        let map = remoteConfigResult["config"]?.objectValue ?? remoteConfigResult
        var merged = parse(fromConfigResult: remoteConfigResult)
        var entriesToSeed: [ConfigSetEntry] = []

        for key in localLKG.standaloneDirtyKeys where key.hasPrefix("macros.") {
            guard lookup(key: key, in: map) == nil,
                let localVal = localLKG.jsonValue(forMacrosKey: key)
            else {
                continue
            }
            entriesToSeed.append(ConfigSetEntry(key: key, value: localVal))
            if let applied = try? merged.updating(key: key, value: localVal, markStandaloneDirty: false) {
                merged = applied
            }
        }
        return MacroStandaloneReconciliationPlan(
            entriesToSeed: entriesToSeed,
            mergedConfig: merged.clearingStandaloneDirtyKeys()
        )
    }

    private static func lookup(key: String, in map: [String: JSONValue]) -> JSONValue? {
        if let direct = map[key], direct != .null {
            return direct
        }
        let parts = key.split(separator: ".", maxSplits: 1)
        if parts.count == 2,
            let nested = map[String(parts[0])]?.objectValue?[String(parts[1])],
            nested != .null
        {
            return nested
        }
        return nil
    }

    private static func clamp(_ value: UInt64, min lo: UInt64, max hi: UInt64) -> UInt64 {
        Swift.max(lo, Swift.min(hi, value))
    }
}

// MARK: - MacroVault (`~/.owo/products/macros/`, 0700/0600, O_NOFOLLOW + Ancestor Symlink Refusal)

/// Hardened local JSON vault storing `macros.json` and `lkg-config.json` under `~/.owo/products/macros/`.
/// File I/O goes through `OwoKit.SafeFileStore` (`0700` parent, `0600` atomic writes, `O_NOFOLLOW`, ancestor symlink refusal).
public final class MacroVault: Sendable {
    public static let macrosFileName = "macros.json"
    public static let lkgConfigFileName = "lkg-config.json"
    public static let maxVaultFileBytes = 2 * 1024 * 1024

    public let directoryURL: URL

    public var macrosFileURL: URL {
        directoryURL.appendingPathComponent(Self.macrosFileName, isDirectory: false)
    }

    public var lkgConfigFileURL: URL {
        directoryURL.appendingPathComponent(Self.lkgConfigFileName, isDirectory: false)
    }

    public init(directoryURL: URL = MacroVault.defaultDirectoryURL()) {
        self.directoryURL = directoryURL.standardizedFileURL
    }

    public static func defaultDirectoryURL(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        let base: URL
        if let owoHome = environment["OWO_HOME"], !owoHome.isEmpty {
            base = URL(fileURLWithPath: owoHome, isDirectory: true)
        } else if let home = environment["HOME"], !home.isEmpty {
            base = URL(fileURLWithPath: home, isDirectory: true)
                .appendingPathComponent(".owo", isDirectory: true)
        } else {
            base = URL(fileURLWithPath: NSHomeDirectory(), isDirectory: true)
                .appendingPathComponent(".owo", isDirectory: true)
        }
        return base
            .appendingPathComponent("products", isDirectory: true)
            .appendingPathComponent("macros", isDirectory: true)
    }

    /// Loads persisted bindings from `macros.json` with zero disk writes.
    /// Returns `nil` only when `macros.json` does not exist (`ENOENT`).
    public func loadBindings() throws -> [MacroBinding]? {
        try loadDocument()?.bindings
    }

    /// Applies one-time schema < 3 cleanup of the legacy auto-seeded global ⌘O compare bindings.
    /// Writes `macros.json` only when a migration is required.
    @discardableResult
    public func migrateBindingsIfNeeded() throws -> [MacroBinding]? {
        try loadAndMigrateDocument()?.bindings
    }

    private func loadDocument() throws -> MacroVaultDocument? {
        guard let data = try readFile0600NoFollow(at: macrosFileURL) else {
            return nil
        }
        return try JSONDecoder().decode(MacroVaultDocument.self, from: data)
    }

    private func loadAndMigrateDocument() throws -> MacroVaultDocument? {
        guard let doc = try loadDocument() else { return nil }
        guard doc.schemaVersion < MacroVaultDocument.removeDefaultCmdOCompareSchemaVersion else {
            return doc
        }
        // Only strip legacy auto-seeded compare bindings that still hijack global Cmd+O;
        // preserve any binding the user edited in-place to a different key or scope.
        let cleaned = doc.bindings.filter { binding in
            guard MacroVaultDocument.legacyCmdOCompareBindingIds.contains(binding.id) else {
                return true
            }
            let isGlobalCmdO = binding.trigger?.scope == .global
                && binding.key.lowercased() == "o"
                && binding.modifiers == ["cmd"]
            return !isGlobalCmdO
        }
        try saveBindings(cleaned)
        return MacroVaultDocument(schemaVersion: MacroVaultDocument.currentSchemaVersion, bindings: cleaned)
    }

    /// Loads persisted bindings when `macros.json` exists, stripping legacy auto-seeded global ⌘O
    /// compare bindings once on schema < 3, or seeds and atomically saves `0600` first-run defaults.
    public func loadOrSeedDefaultBindings(
        seedProvider: () -> [MacroBinding] = MacroDispatcher.defaultFirstRunBindings
    ) throws -> [MacroBinding] {
        if let migrated = try migrateBindingsIfNeeded() {
            return migrated
        }
        let seeded = seedProvider()
        try saveBindings(seeded)
        return seeded
    }

    /// Atomically persists bindings to `macros.json` with `0700` dir and `0600` file permissions.
    public func saveBindings(_ bindings: [MacroBinding]) throws {
        let doc = MacroVaultDocument(bindings: bindings)
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let data = try encoder.encode(doc)
        try atomicWrite0600NoFollow(data: data, to: macrosFileURL)
    }

    /// Loads persisted standalone config from `lkg-config.json`. Returns `nil` only on `ENOENT`.
    public func loadLKGConfig() throws -> MacroLKGConfig? {
        guard let data = try readFile0600NoFollow(at: lkgConfigFileURL) else {
            return nil
        }
        return try JSONDecoder().decode(MacroLKGConfig.self, from: data)
    }

    /// Atomically persists standalone config to `lkg-config.json` with `0700` dir and `0600` file permissions.
    public func saveLKGConfig(_ config: MacroLKGConfig) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let data = try encoder.encode(config)
        try atomicWrite0600NoFollow(data: data, to: lkgConfigFileURL)
    }


    private func readFile0600NoFollow(at url: URL) throws -> Data? {
        try SafeFileStore.read0600NoFollow(
            at: url,
            maxBytes: Self.maxVaultFileBytes,
            requirePrivateOwnerOnly: true
        )
    }

    private func atomicWrite0600NoFollow(data: Data, to url: URL) throws {
        try SafeFileStore.atomicWrite0600(data: data, to: url, ensureSecureParent: true)
    }
}
