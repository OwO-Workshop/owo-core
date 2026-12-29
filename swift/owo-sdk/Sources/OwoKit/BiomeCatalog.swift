import CoreFoundation
import Darwin
import Foundation
import OwoCtlSwift

/// 8-bit sRGBA color token shared across OwO Swift surfaces (`OwoKit.BiomeCatalog`).
public struct BiomeRGBA8: Sendable, Equatable, Hashable, Codable {
    public let r: UInt8
    public let g: UInt8
    public let b: UInt8
    public let a: UInt8

    public init(r: UInt8, g: UInt8, b: UInt8, a: UInt8 = 255) {
        self.r = r
        self.g = g
        self.b = b
        self.a = a
    }

    /// Returns `true` when perceptual BT.601 luminance is light (`>= 128`).
    public var isLight: Bool {
        Int(r) * 299 + Int(g) * 587 + Int(b) * 114 >= 128_000
    }

    /// Relative perceptual brightness (`0...255`) for choosing high-contrast foreground ink.
    public var perceptualLuma: Double {
        0.299 * Double(r) + 0.587 * Double(g) + 0.114 * Double(b)
    }

    /// Returns crisp dark or white ink choosing whichever maximizes contrast against `self`.
    public var contrastingInk: BiomeRGBA8 {
        let dark = BiomeRGBA8(r: 0x10, g: 0x14, b: 0x1C)
        let light = BiomeRGBA8(r: 0xFF, g: 0xFF, b: 0xFF)
        return dark.wcagContrast(with: self) >= light.wcagContrast(with: self) ? dark : light
    }

    /// Worst-case WCAG 2.1 contrast ratio against `other` (matching `owo-packs` dual-underlay check).
    public func wcagContrast(with other: BiomeRGBA8) -> Double {
        let underlays: [(UInt8, UInt8, UInt8)] =
            other.a < 255 ? [(0, 0, 0), (255, 255, 255)] : [(other.r, other.g, other.b)]
        var worst = Double.infinity
        for base in underlays {
            let effBg = other.a < 255 ? Self.compositeOver(other, bg: base) : base
            let effFg = Self.compositeOver(self, bg: effBg)
            let l1 = Self.relativeLuminance(effFg)
            let l2 = Self.relativeLuminance(effBg)
            let hi = max(l1, l2)
            let lo = min(l1, l2)
            worst = min(worst, (hi + 0.05) / (lo + 0.05))
        }
        return worst
    }

    private static func compositeOver(
        _ fg: BiomeRGBA8,
        bg: (UInt8, UInt8, UInt8)
    ) -> (UInt8, UInt8, UInt8) {
        let alpha = Double(fg.a) / 255.0
        let inv = 1.0 - alpha
        let cr = UInt8(min(255.0, max(0.0, (Double(fg.r) * alpha + Double(bg.0) * inv).rounded())))
        let cg = UInt8(min(255.0, max(0.0, (Double(fg.g) * alpha + Double(bg.1) * inv).rounded())))
        let cb = UInt8(min(255.0, max(0.0, (Double(fg.b) * alpha + Double(bg.2) * inv).rounded())))
        return (cr, cg, cb)
    }

    private static func relativeLuminance(_ rgb: (UInt8, UInt8, UInt8)) -> Double {
        func linear(_ c: UInt8) -> Double {
            let s = Double(c) / 255.0
            return s <= 0.04045 ? (s / 12.92) : pow((s + 0.055) / 1.055, 2.4)
        }
        return 0.2126 * linear(rgb.0) + 0.7152 * linear(rgb.1) + 0.0722 * linear(rgb.2)
    }

    /// Strictly parses `#RRGGBB`, `#RRGGBBAA`, `rgb(r, g, b)`, or `rgba(r, g, b, a)` matching
    /// `spec/schemas/v2/biome-pack.schema.json#/$defs/colorValue` and `owo_packs::parse_color`.
    public static func parse(_ raw: String) -> BiomeRGBA8? {
        if raw.hasPrefix("#") {
            let hex = raw.dropFirst()
            guard hex.count == 6 || hex.count == 8 else { return nil }
            let chars = Array(hex)
            func byte(_ i: Int) -> UInt8? {
                let s = String(chars[i...(i + 1)])
                guard s.allSatisfy(\.isHexDigit) else { return nil }
                return UInt8(s, radix: 16)
            }
            guard let r = byte(0), let g = byte(2), let b = byte(4) else { return nil }
            if hex.count == 8 {
                guard let a = byte(6) else { return nil }
                return BiomeRGBA8(r: r, g: g, b: b, a: a)
            }
            return BiomeRGBA8(r: r, g: g, b: b, a: 255)
        }

        if raw.hasPrefix("rgb("), raw.hasSuffix(")") {
            let inner = String(raw.dropFirst(4).dropLast())
            let parts = inner.split(separator: ",", omittingEmptySubsequences: false).map {
                $0.trimmingCharacters(in: .whitespaces)
            }
            guard parts.count == 3,
                  let r = parseDecimalU8(parts[0]),
                  let g = parseDecimalU8(parts[1]),
                  let b = parseDecimalU8(parts[2])
            else {
                return nil
            }
            return BiomeRGBA8(r: r, g: g, b: b, a: 255)
        }

        if raw.hasPrefix("rgba("), raw.hasSuffix(")") {
            let inner = String(raw.dropFirst(5).dropLast())
            let parts = inner.split(separator: ",", omittingEmptySubsequences: false).map {
                $0.trimmingCharacters(in: .whitespaces)
            }
            guard parts.count == 4,
                  let r = parseDecimalU8(parts[0]),
                  let g = parseDecimalU8(parts[1]),
                  let b = parseDecimalU8(parts[2]),
                  let alpha = parseAlphaFraction(parts[3])
            else {
                return nil
            }
            let a = UInt8(min(255.0, max(0.0, (alpha * 255.0).rounded())))
            return BiomeRGBA8(r: r, g: g, b: b, a: a)
        }

        return nil
    }

    private static func parseDecimalU8(_ raw: String) -> UInt8? {
        guard !raw.isEmpty, raw.count <= 3, raw.utf8.allSatisfy({ $0 >= 48 && $0 <= 57 }) else {
            return nil
        }
        if raw.count > 1 && raw.hasPrefix("0") && raw != "00" {
            return nil
        }
        guard let v = Int(raw), v >= 0 && v <= 255 else { return nil }
        return UInt8(v)
    }

    private static func parseAlphaFraction(_ raw: String) -> Double? {
        guard !raw.isEmpty else { return nil }
        guard raw.utf8.allSatisfy({ ($0 >= 48 && $0 <= 57) || $0 == 46 }) else { return nil }
        let dotCount = raw.filter { $0 == "." }.count
        guard dotCount <= 1 else { return nil }
        if raw.hasSuffix(".") { return nil }
        if dotCount == 1 {
            let parts = raw.split(separator: ".", omittingEmptySubsequences: false)
            guard parts.count == 2 else { return nil }
            let intPart = String(parts[0])
            if !intPart.isEmpty && intPart != "0" && intPart != "1" { return nil }
            if intPart == "1" && !parts[1].allSatisfy({ $0 == "0" }) { return nil }
        } else if raw != "0" && raw != "1" {
            return nil
        }
        guard let val = Double(raw), val.isFinite, val >= 0.0, val <= 1.0 else { return nil }
        return val
    }
}

/// Visual chrome mode for a biome pack (`minimal` classic vs `pixel` habitat chrome).
public enum BiomeChromeStyle: String, Sendable, Equatable, Hashable, Codable {
    case minimal
    case pixel

    public var usesPixelChrome: Bool { self == .pixel }
}

/// Visual content shown inside the `268×92` left-rail top strip slot (`#596`).
public enum BiomeSlotMode: String, Sendable, Equatable, Hashable, Codable {
    case metrics
    case habitat
}

/// Selectable color scheme preset for Biome #1 (`minimal`), matching `owo_packs::ColorSchemePreset`.
public struct BiomeColorSchemePreset: Sendable, Equatable, Hashable, Codable {
    public let id: String
    public let name: String
    public let shortLabel: String
    public let tag: String
    public let palette: BiomePaletteTokens

    public init(
        id: String,
        name: String,
        shortLabel: String,
        tag: String,
        palette: BiomePaletteTokens
    ) {
        self.id = id
        self.name = name
        self.shortLabel = shortLabel
        self.tag = tag
        self.palette = palette
    }
}

/// Complete resolved RGBA8 palette tokens for any shipped or custom user `BiomePack`.
public struct BiomePaletteTokens: Sendable, Equatable, Hashable, Codable {
    public let bg: BiomeRGBA8
    public let surface: BiomeRGBA8
    public let panel: BiomeRGBA8
    public let panel2: BiomeRGBA8
    public let chrome: BiomeRGBA8
    public let termBg: BiomeRGBA8
    public let border: BiomeRGBA8
    public let borderHi: BiomeRGBA8
    public let text: BiomeRGBA8
    public let muted: BiomeRGBA8
    public let accent: BiomeRGBA8
    public let accent2: BiomeRGBA8
    public let ok: BiomeRGBA8
    public let warn: BiomeRGBA8
    public let err: BiomeRGBA8
    public let idle: BiomeRGBA8
    public let swatch: BiomeRGBA8
    public let glow: BiomeRGBA8
    public let borderPx: Double
    public let isLight: Bool

    public init(
        bg: BiomeRGBA8,
        surface: BiomeRGBA8,
        panel: BiomeRGBA8,
        panel2: BiomeRGBA8,
        chrome: BiomeRGBA8,
        termBg: BiomeRGBA8,
        border: BiomeRGBA8,
        borderHi: BiomeRGBA8,
        text: BiomeRGBA8,
        muted: BiomeRGBA8,
        accent: BiomeRGBA8,
        accent2: BiomeRGBA8,
        ok: BiomeRGBA8,
        warn: BiomeRGBA8,
        err: BiomeRGBA8,
        idle: BiomeRGBA8,
        swatch: BiomeRGBA8,
        glow: BiomeRGBA8,
        borderPx: Double,
        isLight: Bool
    ) {
        self.bg = bg
        self.surface = surface
        self.panel = panel
        self.panel2 = panel2
        self.chrome = chrome
        self.termBg = termBg
        self.border = border
        self.borderHi = borderHi
        self.text = text
        self.muted = muted
        self.accent = accent
        self.accent2 = accent2
        self.ok = ok
        self.warn = warn
        self.err = err
        self.idle = idle
        self.swatch = swatch
        self.glow = glow
        self.borderPx = borderPx
        self.isLight = isLight
    }
}

/// Single resolved biome descriptor (canonical shipped manifest or runtime custom user pack).
public struct BiomeDescriptor: Sendable, Equatable, Hashable, Codable {
    public let id: String
    public let name: String
    public let shortLabel: String
    public let tag: String
    public let chromeStyle: BiomeChromeStyle
    public let slotMode: BiomeSlotMode
    public let showHabitat: Bool
    public let colorScheme: String?
    public let defaultColorScheme: String?
    public let colorSchemes: [BiomeColorSchemePreset]
    public let palette: BiomePaletteTokens

    public init(
        id: String,
        name: String,
        shortLabel: String,
        tag: String,
        chromeStyle: BiomeChromeStyle,
        slotMode: BiomeSlotMode? = nil,
        showHabitat: Bool,
        colorScheme: String? = nil,
        defaultColorScheme: String? = nil,
        colorSchemes: [BiomeColorSchemePreset] = [],
        palette: BiomePaletteTokens
    ) {
        self.id = id
        self.name = name
        self.shortLabel = shortLabel
        self.tag = tag
        self.chromeStyle = chromeStyle
        self.slotMode = slotMode ?? (showHabitat ? .habitat : .metrics)
        self.showHabitat = showHabitat
        self.colorScheme = colorScheme
        self.defaultColorScheme = defaultColorScheme
        self.colorSchemes = colorSchemes
        self.palette = palette
    }

    public var isMinimal: Bool { chromeStyle == .minimal }
    public var isPixel: Bool { chromeStyle == .pixel }
}

private final class BiomeCatalogCache: @unchecked Sendable {
    private struct Entry {
        let fingerprint: String
        let catalog: BiomeCatalog
    }

    private let lock = NSLock()
    private var entries: [String: Entry] = [:]

    func get(rootPath: String, fingerprint: String) -> BiomeCatalog? {
        lock.lock()
        defer { lock.unlock() }
        guard let entry = entries[rootPath], entry.fingerprint == fingerprint else {
            return nil
        }
        return entry.catalog
    }

    func set(rootPath: String, fingerprint: String, catalog: BiomeCatalog) {
        lock.lock()
        defer { lock.unlock() }
        if entries.count >= 16 {
            entries.removeAll(keepingCapacity: true)
        }
        entries[rootPath] = Entry(fingerprint: fingerprint, catalog: catalog)
    }
}

/// Single Swift source of truth for canonical biomes (`BiomeCatalog.generated.swift`) plus
/// fail-closed, mtime-cached discovery of custom user packs under `$OWO_HOME/packs/biomes/`,
/// `$OWO_HOME/buddy/products/mux/`, and custom Biome #1 palettes under `$OWO_HOME/global/palettes/`.
public struct BiomeCatalog: Sendable, Equatable {
    public static let defaultBiomeID = "minimal"
    public static let defaultColorSchemeID = "slate-dark"
    public static let customColorSchemeID = "custom"
    public static let fallbackOk = BiomeRGBA8(r: 0x34, g: 0xD3, b: 0x99)
    public static let fallbackWarn = BiomeRGBA8(r: 0xF5, g: 0x9E, b: 0x0B)
    public static let fallbackErr = BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71)
    private static let maxManifestBytes = 512 * 1024
    private static let maxCustomPaletteBytes = 16 * 1024
    private static let minWcagContrast = 4.5
    private static let forbiddenURLSchemes = [
        "http://", "https://", "ftp://", "ws://", "wss://", "file://", "data:", "javascript:",
        "vbscript:",
    ]
    private static let allowedCustomPaletteMetaKeys: Set<String> = [
        "id", "name", "label", "short_label", "tag",
    ]
    private static let allowedCustomPaletteTokenKeys: Set<String> = [
        "bg", "surface", "panel", "panel2", "panel_2", "chrome", "term_bg",
        "border", "border_hi", "text", "muted", "accent", "accent2", "accent_2",
        "ok", "warn", "err", "idle", "swatch", "glow",
    ]
    private static let allowedCustomPaletteTopKeys: Set<String> = allowedCustomPaletteMetaKeys
        .union(allowedCustomPaletteTokenKeys)
        .union(["base", "border_width", "tokens"])
    private static let diskCache = BiomeCatalogCache()

    public static let canonicalAll: [BiomeDescriptor] = canonicalMinimal + canonicalPixel
    public static let canonicalMinimalIDs: [String] = canonicalMinimal.map(\.id)
    public static let canonicalColorSchemeIDs: [String] = canonicalColorSchemes.map(\.id)
    public static let canonicalPixelIDs: [String] = canonicalPixel.map(\.id)
    public static let canonicalIDs: [String] = canonicalAll.map(\.id)
    public static let canonicalMinimalIDSet: Set<String> = Set(canonicalMinimalIDs)
    public static let canonicalColorSchemeIDSet: Set<String> = Set(canonicalColorSchemeIDs)
    public static let canonicalPixelIDSet: Set<String> = Set(canonicalPixelIDs)
    public static let canonicalIDSet: Set<String> = Set(canonicalIDs)

    private static let canonicalByID: [String: BiomeDescriptor] = Dictionary(
        uniqueKeysWithValues: canonicalAll.map { ($0.id, $0) }
    )
    private static let canonicalSchemesByID: [String: BiomeColorSchemePreset] = Dictionary(
        uniqueKeysWithValues: canonicalColorSchemes.map { ($0.id, $0) }
    )

    /// Compiled-in canonical catalog (zero disk I/O).
    public static let shared = BiomeCatalog(customDescriptors: [], customColorSchemes: [])

    /// Returns a built-in Biome #1 color scheme preset by slug (zero disk I/O).
    public static func canonicalColorScheme(for rawID: String?) -> BiomeColorSchemePreset? {
        guard let rawID else { return nil }
        let key = rawID.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return canonicalSchemesByID[key]
    }

    /// Maps `"minimal"`, `"classic"`, or legacy minimal biome slugs (`"slate-dark"`, `"paper-light"`, etc.)
    /// to their canonical Biome #1 color scheme slug; returns `nil` for pixel or unknown IDs.
    public static func resolveLegacyMinimalAlias(_ raw: String?) -> String? {
        guard let raw else { return nil }
        let cleaned = raw
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
            .replacingOccurrences(of: "_", with: "-")
            .replacingOccurrences(of: " ", with: "-")
        switch cleaned {
        case "minimal", "classic", "default", "boring", "clean-studio", "slate", "slate-enterprise", "slate-dark":
            return "slate-dark"
        case "graphite", "mono", "neutral":
            return "graphite"
        case "paper-light", "light", "paper":
            return "paper-light"
        case "nord-clean", "nord", "arctic":
            return "nord-clean"
        case "high-contrast", "hc", "wcag", "aaa", "contrast":
            return "high-contrast"
        default:
            return nil
        }
    }

    /// Fast O(1) zero-disk-I/O lookup for canonical shipped biomes (including Biome #1 presets).
    public static func canonicalDescriptor(for rawID: String?) -> BiomeDescriptor? {
        guard let rawID else { return nil }
        let key = rawID.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if let direct = canonicalByID[key] {
            return direct
        }
        if let preset = canonicalSchemesByID[key] {
            return applySchemePreset(preset, onto: canonicalMinimal[0])
        }
        return nil
    }

    public static func isValidBiomeSlug(_ raw: String) -> Bool {
        let bytes = Array(raw.utf8)
        guard bytes.count >= 2 && bytes.count <= 32 else { return false }
        let first = bytes[0]
        guard (first >= 97 && first <= 122) || (first >= 48 && first <= 57) else { return false }
        return bytes.allSatisfy {
            ($0 >= 97 && $0 <= 122) || ($0 >= 48 && $0 <= 57) || $0 == 45 || $0 == 95
        }
    }

    public static func isValidColorSchemeSlug(_ raw: String) -> Bool {
        isValidBiomeSlug(raw)
    }

    private static func applySchemePreset(
        _ preset: BiomeColorSchemePreset,
        onto base: BiomeDescriptor
    ) -> BiomeDescriptor {
        BiomeDescriptor(
            id: base.id,
            name: preset.name,
            shortLabel: base.shortLabel,
            tag: preset.tag,
            chromeStyle: base.chromeStyle,
            slotMode: base.slotMode,
            showHabitat: base.showHabitat,
            colorScheme: preset.id,
            defaultColorScheme: base.defaultColorScheme,
            colorSchemes: base.colorSchemes,
            palette: preset.palette
        )
    }

    public let allDescriptors: [BiomeDescriptor]
    public let allColorSchemes: [BiomeColorSchemePreset]
    private let byID: [String: BiomeDescriptor]
    private let schemesByID: [String: BiomeColorSchemePreset]

    public init(
        customDescriptors: [BiomeDescriptor] = [],
        customColorSchemes: [BiomeColorSchemePreset] = []
    ) {
        var mergedByID: [String: BiomeDescriptor] = Dictionary(
            uniqueKeysWithValues: Self.canonicalAll.map { ($0.id, $0) }
        )
        var customOrder: [String] = []
        for custom in customDescriptors {
            let key = custom.id.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            guard !key.isEmpty,
                  Self.isValidBiomeSlug(key),
                  !Self.canonicalIDSet.contains(key),
                  !Self.canonicalColorSchemeIDSet.contains(key)
            else {
                continue
            }
            let normalized = custom.id == key
                ? custom
                : BiomeDescriptor(
                    id: key,
                    name: custom.name,
                    shortLabel: custom.shortLabel,
                    tag: custom.tag,
                    chromeStyle: custom.chromeStyle,
                    slotMode: custom.slotMode,
                    showHabitat: custom.showHabitat,
                    colorScheme: custom.colorScheme,
                    defaultColorScheme: custom.defaultColorScheme,
                    colorSchemes: custom.colorSchemes,
                    palette: custom.palette
                )
            if mergedByID[key] == nil {
                customOrder.append(key)
            }
            // Last-writer-wins on duplicate custom slugs (`packs/biomes` overrides `buddy/products/mux`).
            mergedByID[key] = normalized
        }
        let extraMinimal = customOrder
            .compactMap { mergedByID[$0] }
            .filter(\.isMinimal)
            .sorted { $0.id < $1.id }
        let extraPixel = customOrder
            .compactMap { mergedByID[$0] }
            .filter(\.isPixel)
            .sorted { $0.id < $1.id }
        let ordered = Self.canonicalMinimal + extraMinimal + Self.canonicalPixel + extraPixel
        self.allDescriptors = ordered
        self.byID = mergedByID

        var mergedSchemesByID: [String: BiomeColorSchemePreset] = Self.canonicalSchemesByID
        var customSchemeOrder: [String] = []
        for scheme in customColorSchemes {
            let key = scheme.id.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            guard !key.isEmpty,
                  Self.isValidColorSchemeSlug(key),
                  !Self.canonicalColorSchemeIDSet.contains(key),
                  key != Self.customColorSchemeID
            else {
                continue
            }
            if mergedSchemesByID[key] == nil {
                customSchemeOrder.append(key)
            }
            mergedSchemesByID[key] = scheme
        }
        let orderedCustomSchemes = customSchemeOrder
            .compactMap { mergedSchemesByID[$0] }
            .sorted { $0.id < $1.id }
        self.allColorSchemes = Self.canonicalColorSchemes + orderedCustomSchemes
        self.schemesByID = mergedSchemesByID
    }

    public var minimalIDs: [String] { allDescriptors.filter(\.isMinimal).map(\.id) }
    public var allIDs: [String] { allDescriptors.map(\.id) }
    public var colorSchemeIDs: [String] { allColorSchemes.map(\.id) }

    public func colorScheme(for rawID: String?) -> BiomeColorSchemePreset? {
        guard let rawID else { return nil }
        let key = rawID.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return schemesByID[key]
    }

    public func descriptor(for rawID: String?) -> BiomeDescriptor? {
        guard let rawID else { return nil }
        let key = rawID.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if let found = byID[key] {
            return found
        }
        if let preset = schemesByID[key] {
            return Self.applySchemePreset(preset, onto: Self.canonicalMinimal[0])
        }
        return nil
    }

    public func contains(_ rawID: String?) -> Bool {
        descriptor(for: rawID) != nil
    }

    public func isMinimal(_ rawID: String?) -> Bool {
        descriptor(for: rawID)?.isMinimal ?? false
    }

    public func isPixel(_ rawID: String?) -> Bool {
        descriptor(for: rawID)?.isPixel ?? false
    }

    public func resolve(_ rawID: String?, allowAliases: Bool = false) -> BiomeDescriptor {
        resolve(biome: rawID, colorScheme: nil, customPalette: nil, allowAliases: allowAliases)
    }

    /// Resolves `(biome, colorScheme, customPalette)` matching Rust `owo_packs::resolve_biome_with_scheme`.
    public func resolve(
        biome rawBiome: String?,
        colorScheme rawScheme: String?,
        customPalette: [String: Any]? = nil,
        allowAliases: Bool = false
    ) -> BiomeDescriptor {
        let trimmedBiome = rawBiome?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let lowerBiome = trimmedBiome.lowercased()

        // 1. Direct runtime/pixel biome or custom non-primary minimal pack match.
        if !lowerBiome.isEmpty,
           lowerBiome != Self.defaultBiomeID,
           let direct = byID[lowerBiome]
        {
            return direct
        }

        // 2. Alias lookup for pixel biomes when `allowAliases == true`.
        if allowAliases, !lowerBiome.isEmpty {
            let aliased = Self.resolveAlias(lowerBiome)
            if let aliased, let found = byID[aliased], found.isPixel {
                return found
            }
        }

        // 3. Biome #1 (`minimal`), legacy minimal aliases (`slate-dark`, `paper-light`, `classic`, ...),
        //    or direct user color scheme slug.
        let baseMinimal = byID[Self.defaultBiomeID] ?? Self.canonicalMinimal[0]
        let explicitScheme = rawScheme?
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
        let effectiveScheme: String
        if let explicitScheme, !explicitScheme.isEmpty {
            effectiveScheme = explicitScheme
        } else if let schemeFromBiome = schemesByID[lowerBiome] {
            effectiveScheme = schemeFromBiome.id
        } else if let aliasScheme = Self.resolveLegacyMinimalAlias(lowerBiome) {
            effectiveScheme = aliasScheme
        } else {
            effectiveScheme = Self.defaultColorSchemeID
        }

        if effectiveScheme == Self.customColorSchemeID,
           let customPalette,
           let validatedTokens = Self.validateCustomPalette(customPalette)
        {
            let customName = (customPalette["name"] as? String ?? customPalette["label"] as? String)?
                .trimmingCharacters(in: .whitespacesAndNewlines)
            let finalName = (customName?.isEmpty == false) ? customName! : "Custom"
            return BiomeDescriptor(
                id: baseMinimal.id,
                name: finalName,
                shortLabel: baseMinimal.shortLabel,
                tag: "CUSTOM SCHEME",
                chromeStyle: baseMinimal.chromeStyle,
                slotMode: baseMinimal.slotMode,
                showHabitat: baseMinimal.showHabitat,
                colorScheme: Self.customColorSchemeID,
                defaultColorScheme: baseMinimal.defaultColorScheme,
                colorSchemes: baseMinimal.colorSchemes,
                palette: validatedTokens
            )
        }

        if let preset = schemesByID[effectiveScheme] {
            return Self.applySchemePreset(preset, onto: baseMinimal)
        }

        if let fallbackPreset = schemesByID[Self.defaultColorSchemeID] {
            return Self.applySchemePreset(fallbackPreset, onto: baseMinimal)
        }
        return baseMinimal
    }

    public func skinSlug(for rawID: String?) -> String {
        resolve(rawID).isPixel ? "pixel-biome" : "native-minimal"
    }

    public func displayName(for rawID: String?) -> String {
        guard let rawID else { return resolve(nil).name }
        if let found = descriptor(for: rawID) {
            return found.name
        }
        return rawID
            .split(separator: "-")
            .map { $0.prefix(1).uppercased() + $0.dropFirst() }
            .joined(separator: " ")
    }

    /// Resolves canonical biome slugs, Biome #1 color scheme presets, or ergonomic user/CLI aliases.
    public static func resolveAlias(_ raw: String?) -> String? {
        guard let raw else { return nil }
        let cleaned = raw
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
            .replacingOccurrences(of: "_", with: "-")
            .replacingOccurrences(of: " ", with: "-")
        guard !cleaned.isEmpty else { return nil }
        if canonicalIDSet.contains(cleaned) || canonicalColorSchemeIDSet.contains(cleaned) {
            return cleaned
        }
        switch cleaned {
        case "classic": return "minimal"
        case "default", "boring", "clean-studio", "slate", "slate-enterprise": return "slate-dark"
        case "mono", "neutral": return "graphite"
        case "light", "paper": return "paper-light"
        case "nord", "arctic": return "nord-clean"
        case "hc", "wcag", "aaa", "contrast": return "high-contrast"
        case "temple", "desert", "ruins", "mayan": return "ancient-temple"
        case "stars", "cosmic", "orbital": return "space"
        case "xmas", "holiday", "winter": return "christmas"
        case "studio", "cozy", "warm": return "cozy-studio"
        case "underwater", "ocean", "sea", "reef", "aqua": return "deep-ocean"
        case "cherry-blossom", "sakura", "shrine", "cherry": return "sakura-shrine"
        case "cyberpunk", "retro-arcade", "arcade", "cyber", "neon", "synthwave": return "cyber-arcade"
        case "forest", "woodland", "woods": return "enchanted-forest"
        case "july4", "july-4", "4th-of-july", "fireworks": return "fourth-of-july"
        case "spooky", "pumpkin", "october": return "halloween"
        default: return nil
        }
    }

    /// Resolves canonical biome slugs, installed custom slugs, and ergonomic user/CLI aliases.
    public func canonicalizeOrAlias(_ raw: String?) -> String {
        guard let raw else { return Self.defaultBiomeID }
        let cleaned = raw
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
            .replacingOccurrences(of: "_", with: "-")
            .replacingOccurrences(of: " ", with: "-")
        guard !cleaned.isEmpty else { return Self.defaultBiomeID }
        if byID[cleaned] != nil || schemesByID[cleaned] != nil {
            return cleaned
        }
        return Self.resolveAlias(cleaned) ?? Self.defaultBiomeID
    }

    /// Converts a wire `[String: JSONValue]` map to Foundation `[String: Any]` for
    /// `validateCustomPalette` / `resolve(biome:colorScheme:customPalette:)` across Swift products.
    public static func jsonObjectToAny(_ dict: [String: JSONValue]) -> [String: Any] {
        var out: [String: Any] = [:]
        out.reserveCapacity(dict.count)
        for (k, v) in dict {
            out[k] = jsonValueToAny(v)
        }
        return out
    }

    private static func jsonValueToAny(_ value: JSONValue) -> Any {
        switch value {
        case .null: return NSNull()
        case .bool(let b): return b
        case .int(let i): return i
        case .uint(let u): return u
        case .double(let d): return d
        case .string(let s): return s
        case .array(let arr): return arr.map(jsonValueToAny)
        case .object(let obj): return jsonObjectToAny(obj)
        }
    }

    /// Exact Rust `owo_packs::check_rgba_wcag_aa` parity check:
    /// dual underlays (`BLACK`/`WHITE` when `bg.a < 255`), compositing translucent surfaces/accent
    /// over `eff_bg`, and checking `text` >= 4.5:1 + `max(contrast(BLACK, accent), contrast(WHITE, accent)) >= 4.5`.
    private static func checkPaletteWCAGAA(
        text: BiomeRGBA8,
        bg: BiomeRGBA8,
        surface: BiomeRGBA8,
        chrome: BiomeRGBA8,
        panel: BiomeRGBA8? = nil,
        termBg: BiomeRGBA8? = nil,
        accent: BiomeRGBA8? = nil
    ) -> Bool {
        let black = (0.0, 0.0, 0.0)
        let white = (1.0, 1.0, 1.0)
        func toFloats(_ c: BiomeRGBA8) -> (Double, Double, Double, Double) {
            (Double(c.r) / 255.0, Double(c.g) / 255.0, Double(c.b) / 255.0, Double(c.a) / 255.0)
        }
        func composite(_ fg: (Double, Double, Double, Double), over bg: (Double, Double, Double)) -> (Double, Double, Double) {
            let a = fg.3
            let inv = 1.0 - a
            return (fg.0 * a + bg.0 * inv, fg.1 * a + bg.1 * inv, fg.2 * a + bg.2 * inv)
        }
        func relLum(_ rgb: (Double, Double, Double)) -> Double {
            func lin(_ s: Double) -> Double {
                s <= 0.04045 ? (s / 12.92) : pow((s + 0.055) / 1.055, 2.4)
            }
            return 0.2126 * lin(rgb.0) + 0.7152 * lin(rgb.1) + 0.0722 * lin(rgb.2)
        }
        func contrast(_ fg: (Double, Double, Double, Double), on backdrop: (Double, Double, Double)) -> Double {
            let effFg = composite(fg, over: backdrop)
            let l1 = relLum(effFg)
            let l2 = relLum(backdrop)
            let hi = max(l1, l2)
            let lo = min(l1, l2)
            return (hi + 0.05) / (lo + 0.05)
        }

        let bgF = toFloats(bg)
        let textF = toFloats(text)
        let surfaceF = toFloats(surface)
        let chromeF = toFloats(chrome)
        let panelF = panel.map(toFloats)
        let termBgF = termBg.map(toFloats)
        let accentF = accent.map(toFloats)

        let underlays: [(Double, Double, Double)] = bg.a < 255 ? [black, white] : [black]
        for underlay in underlays {
            let effBg = composite(bgF, over: underlay)
            let effSurface = composite(surfaceF, over: effBg)
            let effChrome = composite(chromeF, over: effBg)
            if contrast(textF, on: effBg) < minWcagContrast { return false }
            if contrast(textF, on: effSurface) < minWcagContrast { return false }
            if contrast(textF, on: effChrome) < minWcagContrast { return false }
            if let pf = panelF {
                let effPanel = composite(pf, over: effBg)
                if contrast(textF, on: effPanel) < minWcagContrast { return false }
            }
            if let tf = termBgF {
                let effTerm = composite(tf, over: effBg)
                if contrast(textF, on: effTerm) < minWcagContrast { return false }
            }
            if let af = accentF {
                let effAccent = composite(af, over: effBg)
                let bestInk = max(
                    contrast((0.0, 0.0, 0.0, 1.0), on: effAccent),
                    contrast((1.0, 1.0, 1.0, 1.0), on: effAccent)
                )
                if bestInk < minWcagContrast { return false }
            }
        }
        return true
    }

    /// Fail-closed validator for `display.custom_palette` JSON objects matching Rust
    /// `owo_packs::validate_custom_palette_value` (CSS color syntax, zero URLs, WCAG 2.1 AA >= 4.5:1).
    public static func validateCustomPalette(_ root: [String: Any]) -> BiomePaletteTokens? {
        guard JSONSerialization.isValidJSONObject(root),
              let encoded = try? JSONSerialization.data(withJSONObject: root, options: []),
              encoded.count <= maxCustomPaletteBytes
        else {
            return nil
        }
        guard !containsForbiddenURL(root) else { return nil }

        for key in root.keys {
            guard allowedCustomPaletteTopKeys.contains(key) else { return nil }
            if allowedCustomPaletteMetaKeys.contains(key) {
                guard let s = root[key] as? String,
                      !s.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                      s.utf8.count <= 64
                else {
                    return nil
                }
            }
        }

        let tokensObj: [String: Any]
        if let rawTokens = root["tokens"] {
            guard let nested = rawTokens as? [String: Any] else { return nil }
            for key in root.keys where allowedCustomPaletteTokenKeys.contains(key) {
                return nil
            }
            for key in nested.keys where !allowedCustomPaletteTokenKeys.contains(key) {
                return nil
            }
            tokensObj = nested
        } else {
            tokensObj = root
        }

        var basePalette = canonicalColorScheme(for: defaultColorSchemeID)?.palette
            ?? canonicalMinimal[0].palette
        if let rawBase = root["base"] {
            guard let baseID = rawBase as? String,
                  let preset = canonicalColorScheme(for: baseID)
            else {
                return nil
            }
            basePalette = preset.palette
        }

        var borderPx = basePalette.borderPx
        if let rawBW = root["border_width"] {
            guard let bw = exactJSONInt(rawBW), (1...4).contains(bw) else { return nil }
            borderPx = Double(bw)
        }

        let hasAnyToken = allowedCustomPaletteTokenKeys.contains { tokensObj[$0] != nil }
        guard hasAnyToken || root["base"] != nil else { return nil }

        func readOpt(_ keys: [String]) -> (present: Bool, color: BiomeRGBA8?) {
            var present = false
            var chosen: BiomeRGBA8?
            for k in keys {
                if let val = tokensObj[k] {
                    present = true
                    guard let raw = val as? String, let parsed = BiomeRGBA8.parse(raw) else {
                        return (true, nil)
                    }
                    if chosen == nil {
                        chosen = parsed
                    }
                }
            }
            return (present, chosen)
        }

        let bgRes = readOpt(["bg"])
        if bgRes.present && bgRes.color == nil { return nil }
        if root["base"] == nil, let explicitBg = bgRes.color, explicitBg.isLight,
           let lightBase = canonicalColorScheme(for: "paper-light")?.palette
        {
            basePalette = lightBase
        }
        let bg = bgRes.color ?? basePalette.bg

        let surfaceRes = readOpt(["surface"])
        if surfaceRes.present && surfaceRes.color == nil { return nil }
        let panelRes = readOpt(["panel"])
        if panelRes.present && panelRes.color == nil { return nil }
        let surface = surfaceRes.color ?? panelRes.color ?? basePalette.surface
        let panel = panelRes.color ?? surfaceRes.color ?? basePalette.panel

        let chromeRes = readOpt(["chrome"])
        if chromeRes.present && chromeRes.color == nil { return nil }
        let panel2Res = readOpt(["panel2", "panel_2"])
        if panel2Res.present && panel2Res.color == nil { return nil }
        let chrome = chromeRes.color ?? panel2Res.color ?? basePalette.chrome
        let panel2 = panel2Res.color ?? chromeRes.color ?? basePalette.panel2

        let termBgRes = readOpt(["term_bg"])
        if termBgRes.present && termBgRes.color == nil { return nil }
        let termBg = termBgRes.color ?? (bgRes.present ? bg : basePalette.termBg)

        let textRes = readOpt(["text"])
        if textRes.present && textRes.color == nil { return nil }
        let text = textRes.color ?? basePalette.text

        let mutedRes = readOpt(["muted"])
        if mutedRes.present && mutedRes.color == nil { return nil }
        let muted = mutedRes.color ?? basePalette.muted

        let borderRes = readOpt(["border"])
        if borderRes.present && borderRes.color == nil { return nil }
        let border = borderRes.color ?? basePalette.border

        let accentRes = readOpt(["accent"])
        if accentRes.present && accentRes.color == nil { return nil }
        let accent = accentRes.color ?? basePalette.accent

        let borderHiRes = readOpt(["border_hi"])
        if borderHiRes.present && borderHiRes.color == nil { return nil }
        let borderHi = borderHiRes.color ?? (accentRes.present ? accent : basePalette.borderHi)

        let accent2Res = readOpt(["accent2", "accent_2"])
        if accent2Res.present && accent2Res.color == nil { return nil }
        let accent2 = accent2Res.color ?? (accentRes.present ? accent : basePalette.accent2)

        let okRes = readOpt(["ok"])
        if okRes.present && okRes.color == nil { return nil }
        let ok = okRes.color ?? basePalette.ok

        let warnRes = readOpt(["warn"])
        if warnRes.present && warnRes.color == nil { return nil }
        let warn = warnRes.color ?? basePalette.warn

        let errRes = readOpt(["err"])
        if errRes.present && errRes.color == nil { return nil }
        let err = errRes.color ?? basePalette.err

        let idleRes = readOpt(["idle"])
        if idleRes.present && idleRes.color == nil { return nil }
        let idle = idleRes.color ?? basePalette.idle

        let swatchRes = readOpt(["swatch"])
        if swatchRes.present && swatchRes.color == nil { return nil }
        let swatch = swatchRes.color ?? accent

        let glowRes = readOpt(["glow"])
        if glowRes.present && glowRes.color == nil { return nil }
        let glow = glowRes.color ?? (
            accentRes.present
                ? BiomeRGBA8(r: accent.r, g: accent.g, b: accent.b, a: 46)
                : basePalette.glow
        )

        // Fail-closed WCAG 2.1 AA (>= 4.5:1) check matching Rust `owo_packs::check_rgba_wcag_aa`.
        guard checkPaletteWCAGAA(
            text: text,
            bg: bg,
            surface: surface,
            chrome: chrome,
            panel: panel,
            termBg: termBg,
            accent: accent
        ) else {
            return nil
        }

        return BiomePaletteTokens(
            bg: bg,
            surface: surface,
            panel: panel,
            panel2: panel2,
            chrome: chrome,
            termBg: termBg,
            border: border,
            borderHi: borderHi,
            text: text,
            muted: muted,
            accent: accent,
            accent2: accent2,
            ok: ok,
            warn: warn,
            err: err,
            idle: idle,
            swatch: swatch,
            glow: glow,
            borderPx: borderPx,
            isLight: bg.isLight
        )
    }

    public static func parseNamedCustomPaletteData(_ data: Data) -> BiomeColorSchemePreset? {
        guard data.count <= maxCustomPaletteBytes,
              let obj = try? JSONSerialization.jsonObject(with: data, options: []),
              let root = obj as? [String: Any],
              let rawID = root["id"] as? String
        else {
            return nil
        }
        let id = rawID.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard isValidColorSchemeSlug(id),
              id != customColorSchemeID,
              !canonicalColorSchemeIDSet.contains(id),
              let palette = validateCustomPalette(root)
        else {
            return nil
        }
        let name = (root["name"] as? String ?? root["label"] as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
        let finalName = (name?.isEmpty == false) ? name! : id
        let shortLabel = (root["short_label"] as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
        let finalShort = (shortLabel?.isEmpty == false) ? shortLabel! : finalName
        let tag = (root["tag"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let finalTag = (tag?.isEmpty == false) ? tag! : "CUSTOM SCHEME"
        return BiomeColorSchemePreset(
            id: id,
            name: finalName,
            shortLabel: finalShort,
            tag: finalTag,
            palette: palette
        )
    }

    private static func resolveOWOHome(environment: [String: String]) -> URL {
        if let raw = environment["OWO_HOME"],
           !raw.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        {
            return URL(fileURLWithPath: raw, isDirectory: true)
        }
        return FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".owo", isDirectory: true)
    }

    /// Loads canonical biomes merged with valid custom user packs from `$OWO_HOME/buddy/products/mux/`
    /// (depth 2, including `buddy/products/mux/biomes/`) and `$OWO_HOME/packs/biomes/` (override wins).
    ///
    /// Uses a directory-mtime fingerprint cache so repeated lookups on 30–60 FPS video callbacks or
    /// UI render loops avoid re-opening and re-parsing JSON when pack directories have not changed.
    public static func load(
        owoHome: URL? = nil,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> BiomeCatalog {
        let root = (owoHome ?? resolveOWOHome(environment: environment)).standardizedFileURL
        let muxRoot = root.appendingPathComponent("buddy/products/mux", isDirectory: true)
        let muxBiomesRoot = muxRoot.appendingPathComponent("biomes", isDirectory: true)
        let packsBiomesRoot = root.appendingPathComponent("packs/biomes", isDirectory: true)
        let globalPalettesRoot = root.appendingPathComponent("global/palettes", isDirectory: true)

        let fingerprint = computeScanFingerprint(roots: [muxRoot, muxBiomesRoot, packsBiomesRoot, globalPalettesRoot])
        if let cached = diskCache.get(rootPath: root.path, fingerprint: fingerprint) {
            return cached
        }

        // Order matches Rust `pack_loader.rs` & `watcher.rs`: `buddy/products/mux/` first, then
        // `packs/biomes/` last so `packs/biomes/` overrides on custom-slug collisions.
        let scanRoots = [muxRoot, muxBiomesRoot, packsBiomesRoot]
        var custom: [BiomeDescriptor] = []
        let fm = FileManager.default
        for scanRoot in scanRoots {
            guard isSafeRealDirectory(scanRoot) else { continue }
            guard let children = try? fm.contentsOfDirectory(
                at: scanRoot,
                includingPropertiesForKeys: nil,
                options: [.skipsHiddenFiles]
            ) else {
                continue
            }
            for dir in children.sorted(by: { $0.lastPathComponent < $1.lastPathComponent }) {
                let dirName = dir.lastPathComponent
                // Canonical biome IDs and retired pre-#596 minimal preset IDs stay compiled-in authoritative.
                if canonicalIDSet.contains(dirName) || canonicalColorSchemeIDSet.contains(dirName) || dirName == "biomes" {
                    continue
                }
                guard isValidBiomeSlug(dirName), isSafeRealDirectory(dir) else { continue }
                if let desc = loadCustomBiomePack(at: dir) {
                    custom.append(desc)
                }
            }
        }

        var customSchemes: [BiomeColorSchemePreset] = []
        if isSafeRealDirectory(globalPalettesRoot),
           let files = try? fm.contentsOfDirectory(
               at: globalPalettesRoot,
               includingPropertiesForKeys: nil,
               options: [.skipsHiddenFiles]
           )
        {
            for fileURL in files.sorted(by: { $0.lastPathComponent < $1.lastPathComponent }) {
                guard fileURL.pathExtension.lowercased() == "json" else { continue }
                if let data = try? SafeFileStore.read0600NoFollow(
                    at: fileURL,
                    maxBytes: maxCustomPaletteBytes,
                    requirePrivateOwnerOnly: false
                ),
                   let preset = parseNamedCustomPaletteData(data)
                {
                    customSchemes.append(preset)
                }
            }
        }

        let catalog = BiomeCatalog(customDescriptors: custom, customColorSchemes: customSchemes)
        diskCache.set(rootPath: root.path, fingerprint: fingerprint, catalog: catalog)
        return catalog
    }

    private static func computeScanFingerprint(roots: [URL]) -> String {
        var parts: [String] = []
        parts.reserveCapacity(roots.count)
        for root in roots {
            var st = Darwin.stat()
            if Darwin.lstat(root.path, &st) == 0 {
                parts.append(
                    "\(st.st_ino):\(st.st_mtimespec.tv_sec).\(st.st_mtimespec.tv_nsec):\(st.st_size)"
                )
            } else {
                parts.append("absent")
            }
        }
        return parts.joined(separator: "|")
    }

    private static func isSafeRealDirectory(_ url: URL) -> Bool {
        let path = url.standardizedFileURL.path
        guard (try? SafePathPolicy.validateSafePath(path)) != nil,
              (try? SafePathPolicy.refuseSymlinksOnAncestors(path)) != nil
        else {
            return false
        }
        var st = Darwin.stat()
        guard Darwin.lstat(path, &st) == 0 else { return false }
        return (st.st_mode & S_IFMT) == S_IFDIR
    }

    public static func loadCustomBiomePack(at directory: URL) -> BiomeDescriptor? {
        let manifestURL = directory.appendingPathComponent("biome.json", isDirectory: false)
        guard let data = try? SafeFileStore.read0600NoFollow(
            at: manifestURL,
            maxBytes: maxManifestBytes,
            requirePrivateOwnerOnly: false
        ) else {
            return nil
        }
        return parseBiomeManifestData(data, expectedDirectoryName: directory.lastPathComponent)
    }

    /// Fail-closed parser matching `owo-packs` (`biome-pack.schema.json` v1/v2 + WCAG AA + zero remote URLs).
    public static func parseBiomeManifestData(
        _ data: Data,
        expectedDirectoryName: String? = nil
    ) -> BiomeDescriptor? {
        guard let obj = try? JSONSerialization.jsonObject(with: data, options: []),
              let root = obj as? [String: Any],
              !containsForbiddenURL(root)
        else {
            return nil
        }
        guard let schema = root["schema"] as? String,
              schema == "owo.biome-pack.v1" || schema == "owo.biome-pack.v2",
              let id = root["id"] as? String,
              isValidBiomeSlug(id),
              let name = root["name"] as? String,
              !name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              name.count <= 64,
              let palette = root["palette"] as? [String: Any]
        else {
            return nil
        }
        let mode: String?
        if let rawMode = root["mode"], !(rawMode is NSNull) {
            guard let m = rawMode as? String, m == "boring" || m == "pixel" else { return nil }
            mode = m
        } else {
            if schema == "owo.biome-pack.v1" { return nil }
            mode = nil
        }
        if let expectedDirectoryName, id != expectedDirectoryName {
            return nil
        }

        let chromeStyle: BiomeChromeStyle
        if let rawChromeVal = root["chrome_style"], !(rawChromeVal is NSNull) {
            guard let rawChrome = rawChromeVal as? String,
                  let parsed = BiomeChromeStyle(rawValue: rawChrome)
            else {
                return nil
            }
            if let mode, (mode == "boring") != (parsed == .minimal) {
                return nil
            }
            chromeStyle = parsed
        } else {
            guard let mode else { return nil }
            chromeStyle = (mode == "boring") ? .minimal : .pixel
        }

        let explicitSlotMode: BiomeSlotMode?
        if let rawSlotVal = root["slot_mode"], !(rawSlotVal is NSNull) {
            guard let rawSlot = rawSlotVal as? String,
                  let parsedSlot = BiomeSlotMode(rawValue: rawSlot)
            else {
                return nil
            }
            explicitSlotMode = parsedSlot
        } else {
            explicitSlotMode = nil
        }

        let showHabitat: Bool
        if let rawHabVal = root["show_habitat"], !(rawHabVal is NSNull) {
            guard let b = exactJSONBool(rawHabVal) else { return nil }
            showHabitat = b
        } else if let explicitSlotMode {
            showHabitat = (explicitSlotMode == .habitat)
        } else {
            showHabitat = (chromeStyle == .pixel)
        }

        let slotMode: BiomeSlotMode
        if let explicitSlotMode {
            if (explicitSlotMode == .habitat) != showHabitat {
                return nil
            }
            slotMode = explicitSlotMode
        } else {
            slotMode = showHabitat ? .habitat : .metrics
        }

        func parsePaletteObject(_ palDict: [String: Any], borderPx: Double) -> BiomePaletteTokens? {
            func parseReq(_ key: String) -> BiomeRGBA8? {
                guard let raw = palDict[key] as? String else { return nil }
                return BiomeRGBA8.parse(raw)
            }
            func parseOpt(_ key: String, fallback: BiomeRGBA8) -> BiomeRGBA8? {
                guard let val = palDict[key], !(val is NSNull) else { return fallback }
                guard let raw = val as? String else { return nil }
                return BiomeRGBA8.parse(raw)
            }
            guard let bg = parseReq("bg"),
                  let surface = parseReq("surface"),
                  let panel = parseOpt("panel", fallback: surface),
                  let chrome = parseReq("chrome"),
                  let panel2 = parseOpt("panel2", fallback: chrome),
                  let termBg = parseOpt("term_bg", fallback: bg),
                  let border = parseReq("border"),
                  let accent = parseReq("accent"),
                  let borderHi = parseOpt("border_hi", fallback: accent),
                  let text = parseReq("text"),
                  let muted = parseReq("muted"),
                  let accent2 = parseOpt("accent2", fallback: accent),
                  let ok = parseOpt("ok", fallback: fallbackOk),
                  let warn = parseOpt("warn", fallback: fallbackWarn),
                  let err = parseOpt("err", fallback: fallbackErr),
                  let idle = parseOpt("idle", fallback: muted),
                  let glow = parseReq("glow")
            else {
                return nil
            }
            guard checkPaletteWCAGAA(
                text: text,
                bg: bg,
                surface: surface,
                chrome: chrome,
                panel: panel
            ) else {
                return nil
            }
            return BiomePaletteTokens(
                bg: bg,
                surface: surface,
                panel: panel,
                panel2: panel2,
                chrome: chrome,
                termBg: termBg,
                border: border,
                borderHi: borderHi,
                text: text,
                muted: muted,
                accent: accent,
                accent2: accent2,
                ok: ok,
                warn: warn,
                err: err,
                idle: idle,
                swatch: accent,
                glow: glow,
                borderPx: borderPx,
                isLight: bg.isLight
            )
        }

        let isPixel = (chromeStyle == .pixel)
        var borderPx: Double = isPixel ? 2.0 : 1.0
        if let rawFrameStyle = root["frame_style"], !(rawFrameStyle is NSNull) {
            guard let frameStyle = rawFrameStyle as? [String: Any] else { return nil }
            if let rawBW = frameStyle["border_width"], !(rawBW is NSNull) {
                guard let bw = exactJSONInt(rawBW), (1...4).contains(bw) else { return nil }
                borderPx = Double(bw)
            }
            if let rawBR = frameStyle["border_radius"], !(rawBR is NSNull) {
                guard let br = exactJSONInt(rawBR) else { return nil }
                if isPixel && br != 0 { return nil }
                if !isPixel && !(0...4).contains(br) { return nil }
            }
        }

        guard let resolvedPalette = parsePaletteObject(palette, borderPx: borderPx) else {
            return nil
        }

        var parsedSchemes: [BiomeColorSchemePreset] = []
        var seenSchemeIDs = Set<String>()
        if let rawSchemesVal = root["color_schemes"], !(rawSchemesVal is NSNull) {
            guard let rawSchemes = rawSchemesVal as? [[String: Any]] else { return nil }
            for rawScheme in rawSchemes {
                guard let sid = rawScheme["id"] as? String,
                      isValidColorSchemeSlug(sid),
                      sid != customColorSchemeID,
                      seenSchemeIDs.insert(sid).inserted,
                      let sname = rawScheme["name"] as? String,
                      !sname.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                      let spDict = rawScheme["palette"] as? [String: Any]
                else {
                    return nil
                }
                var sbw = borderPx
                if let rawSBW = rawScheme["border_width"], !(rawSBW is NSNull) {
                    guard let bw = exactJSONInt(rawSBW), (1...4).contains(bw) else { return nil }
                    sbw = Double(bw)
                }
                guard let sPal = parsePaletteObject(spDict, borderPx: sbw) else { return nil }
                let sShort = (rawScheme["short_label"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
                let sTag = (rawScheme["tag"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
                parsedSchemes.append(
                    BiomeColorSchemePreset(
                        id: sid,
                        name: sname,
                        shortLabel: (sShort?.isEmpty == false) ? sShort! : sname,
                        tag: (sTag?.isEmpty == false) ? sTag! : "COLOR SCHEME",
                        palette: sPal
                    )
                )
            }
        }

        let defaultScheme: String?
        if let rawDef = root["default_color_scheme"], !(rawDef is NSNull) {
            guard let ds = rawDef as? String,
                  isValidColorSchemeSlug(ds),
                  seenSchemeIDs.contains(ds)
            else {
                return nil
            }
            defaultScheme = ds
        } else {
            defaultScheme = parsedSchemes.first?.id
        }

        let shortLabel: String
        if let rawShort = root["short_label"], !(rawShort is NSNull) {
            guard let s = rawShort as? String,
                  !s.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                  s.count <= 24
            else {
                return nil
            }
            shortLabel = s
        } else {
            shortLabel = name
        }

        let tag: String
        if let rawTag = root["tag"], !(rawTag is NSNull) {
            guard let s = rawTag as? String,
                  !s.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                  s.count <= 32
            else {
                return nil
            }
            tag = s
        } else if let fx = root["backdrop_fx"] as? [String: Any], let preset = fx["preset"] as? String {
            tag = preset.uppercased()
        } else {
            tag = isPixel ? "CUSTOM BIOME" : "CLASSIC · METRICS"
        }

        return BiomeDescriptor(
            id: id,
            name: name,
            shortLabel: shortLabel,
            tag: tag,
            chromeStyle: chromeStyle,
            slotMode: slotMode,
            showHabitat: showHabitat,
            colorScheme: defaultScheme,
            defaultColorScheme: defaultScheme,
            colorSchemes: parsedSchemes,
            palette: resolvedPalette
        )
    }

    private static func exactJSONBool(_ value: Any) -> Bool? {
        guard let num = value as? NSNumber,
              CFGetTypeID(num as CFTypeRef) == CFBooleanGetTypeID()
        else {
            return nil
        }
        return num.boolValue
    }

    private static func exactJSONInt(_ value: Any) -> Int? {
        guard let num = value as? NSNumber,
              CFGetTypeID(num as CFTypeRef) != CFBooleanGetTypeID()
        else {
            return nil
        }
        let d = num.doubleValue
        guard d.isFinite, d == floor(d), d >= Double(Int.min), d <= Double(Int.max) else {
            return nil
        }
        return Int(d)
    }

    private static func containsForbiddenURL(_ value: Any) -> Bool {
        if let s = value as? String {
            let lower = s.lowercased()
            return forbiddenURLSchemes.contains { lower.contains($0) }
        }
        if let dict = value as? [String: Any] {
            for (k, v) in dict {
                let lowerKey = k.lowercased()
                if forbiddenURLSchemes.contains(where: { lowerKey.contains($0) }) {
                    return true
                }
                if containsForbiddenURL(v) {
                    return true
                }
            }
            return false
        }
        if let arr = value as? [Any] {
            return arr.contains(where: containsForbiddenURL)
        }
        return false
    }
}
