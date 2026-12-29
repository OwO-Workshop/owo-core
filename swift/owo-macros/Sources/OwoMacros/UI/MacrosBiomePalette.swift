import AppKit
import Foundation
import OwoCtlSwift
import OwoKit
import OwoMacros

/// 8-bit sRGB color token backed by `OwoKit.BiomeRGBA8` with AppKit `NSColor`/`CGColor` helpers.
public struct MacrosRGBA8: Sendable, Equatable, Hashable {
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

    public init(_ color: BiomeRGBA8) {
        self.r = color.r
        self.g = color.g
        self.b = color.b
        self.a = color.a
    }

    public var biomeRGBA8: BiomeRGBA8 {
        BiomeRGBA8(r: r, g: g, b: b, a: a)
    }

    public var nsColor: NSColor {
        NSColor(
            srgbRed: CGFloat(r) / 255.0,
            green: CGFloat(g) / 255.0,
            blue: CGFloat(b) / 255.0,
            alpha: CGFloat(a) / 255.0
        )
    }

    public var cgColor: CGColor {
        nsColor.cgColor
    }

    func contrast(with other: Self) -> Double {
        biomeRGBA8.wcagContrast(with: other.biomeRGBA8)
    }

    var contrastingInk: Self {
        Self(biomeRGBA8.contrastingInk)
    }

    /// Relative perceptual brightness (`0...255`) for choosing high-contrast foreground ink.
    public var perceptualLuma: Double {
        biomeRGBA8.perceptualLuma
    }
}

/// Canonical `display.biome` / Biome #1 color scheme identifiers mirrored from `OwoKit.BiomeCatalog`
/// (`spec/packs/biomes/*/biome.json`): 5 Biome #1 minimal schemes + 10 pixel biomes.
public enum MacrosBiomeID: String, Sendable, Equatable, Hashable, Codable, CaseIterable {
    case slateDark = "slate-dark"
    case graphite = "graphite"
    case paperLight = "paper-light"
    case nordClean = "nord-clean"
    case highContrast = "high-contrast"
    case ancientTemple = "ancient-temple"
    case space = "space"
    case christmas = "christmas"
    case cozyStudio = "cozy-studio"
    case deepOcean = "deep-ocean"
    case sakuraShrine = "sakura-shrine"
    case cyberArcade = "cyber-arcade"
    case enchantedForest = "enchanted-forest"
    case fourthOfJuly = "fourth-of-july"
    case halloween = "halloween"

    public var label: String {
        BiomeCatalog.shared.displayName(for: rawValue)
    }

    /// Whether this pack uses crisp pixel-styled corners and monospaced chrome (`false` for minimal packs).
    public var usesPixelChrome: Bool {
        BiomeCatalog.shared.isPixel(rawValue)
    }

    /// Parses a `display.biome` slug or ergonomic alias; returns `nil` on unknown IDs.
    public static func parse(_ raw: String?) -> MacrosBiomeID? {
        guard let resolved = BiomeCatalog.resolveAlias(raw) else { return nil }
        return MacrosBiomeID(rawValue: resolved)
    }

    /// Resolves a `display.biome` slug with guaranteed fallback to `.slateDark`.
    public static func resolve(_ raw: String?) -> MacrosBiomeID {
        parse(raw) ?? .slateDark
    }
}

/// Complete resolved theme token set applied across `MacrosStudioWindowController`,
/// adapted directly from `OwoKit.BiomeCatalog` (canonical + custom user packs).
public struct MacrosBiomePalette: Sendable, Equatable, Hashable {
    public let id: String
    public let label: String
    public let usesPixelChrome: Bool
    public let bg: MacrosRGBA8
    public let panel: MacrosRGBA8
    public let panel2: MacrosRGBA8
    public let border: MacrosRGBA8
    public let borderHi: MacrosRGBA8
    public let text: MacrosRGBA8
    public let muted: MacrosRGBA8
    public let accent: MacrosRGBA8
    public let accent2: MacrosRGBA8
    public let ok: MacrosRGBA8
    public let warn: MacrosRGBA8
    public let err: MacrosRGBA8
    public let idle: MacrosRGBA8
    public let glow: MacrosRGBA8
    public let borderPx: Double
    public let isLight: Bool

    public init(from descriptor: BiomeDescriptor) {
        let p = descriptor.palette
        self.id = descriptor.colorScheme ?? descriptor.id
        self.label = descriptor.name
        self.usesPixelChrome = descriptor.chromeStyle.usesPixelChrome
        self.bg = MacrosRGBA8(p.bg)
        self.panel = MacrosRGBA8(p.panel)
        self.panel2 = MacrosRGBA8(p.panel2)
        self.border = MacrosRGBA8(p.border)
        self.borderHi = MacrosRGBA8(p.borderHi)
        self.text = MacrosRGBA8(p.text)
        self.muted = MacrosRGBA8(p.muted)
        self.accent = MacrosRGBA8(p.accent)
        self.accent2 = MacrosRGBA8(p.accent2)
        self.ok = MacrosRGBA8(p.ok)
        self.warn = MacrosRGBA8(p.warn)
        self.err = MacrosRGBA8(p.err)
        self.idle = MacrosRGBA8(p.idle)
        self.glow = MacrosRGBA8(p.glow)
        self.borderPx = p.borderPx
        self.isLight = p.isLight
    }

    /// High-contrast text color suitable for drawing directly on top of `accent` fills.
    public var accentInk: MacrosRGBA8 {
        accent.contrastingInk
    }

    /// Preserve the token for fills and borders, and use readable ink for small labels.
    func labelInk(_ token: MacrosRGBA8, on fill: MacrosRGBA8) -> MacrosRGBA8 {
        token.contrast(with: fill) >= 4.5 ? token : text
    }

    /// Corner radius for window container (`0` for pixel biomes, `10` for clean minimal packs).
    public var windowCornerRadius: CGFloat {
        usesPixelChrome ? 0.0 : 10.0
    }

    /// Corner radius for cards/buttons/inputs (`0` for pixel biomes, `6` for clean minimal packs).
    public var controlCornerRadius: CGFloat {
        usesPixelChrome ? 0.0 : 6.0
    }

    /// Default `slate-dark` pack.
    public static let slateDark = MacrosBiomePalette.pack(.slateDark)

    public static func pack(_ biome: MacrosBiomeID) -> MacrosBiomePalette {
        MacrosBiomePalette(from: BiomeCatalog.shared.resolve(biome.rawValue))
    }

    /// Resolves the active pack from `(display.biome, display.color_scheme, display.custom_palette)`
    /// across canonical and custom `$OWO_HOME` packs/palettes, falling back cleanly to Biome #1
    /// `slate-dark` (zero disk I/O for canonical slugs and built-in color schemes).
    public static func resolve(
        biome: String?,
        colorScheme: String? = nil,
        customPalette: [String: JSONValue]? = nil,
        catalog: BiomeCatalog? = nil
    ) -> MacrosBiomePalette {
        let customAny = customPalette.map(Self.jsonObjectToAny)
        if let catalog {
            return MacrosBiomePalette(
                from: catalog.resolve(
                    biome: biome,
                    colorScheme: colorScheme,
                    customPalette: customAny,
                    allowAliases: true
                )
            )
        }
        let schemeNorm = colorScheme?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let isCanonicalScheme = schemeNorm == nil
            || schemeNorm?.isEmpty == true
            || schemeNorm == BiomeCatalog.customColorSchemeID
            || BiomeCatalog.canonicalColorScheme(for: schemeNorm) != nil
        if BiomeCatalog.canonicalDescriptor(for: biome) != nil && isCanonicalScheme {
            return MacrosBiomePalette(
                from: BiomeCatalog.shared.resolve(
                    biome: biome,
                    colorScheme: colorScheme,
                    customPalette: customAny,
                    allowAliases: true
                )
            )
        }
        return MacrosBiomePalette(
            from: BiomeCatalog.load().resolve(
                biome: biome,
                colorScheme: colorScheme,
                customPalette: customAny,
                allowAliases: true
            )
        )
    }

    private static func jsonObjectToAny(_ map: [String: JSONValue]) -> [String: Any] {
        var out: [String: Any] = [:]
        out.reserveCapacity(map.count)
        for (k, v) in map {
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

    /// Convenience resolver reading directly from `MacroLKGConfig`.
    public static func resolve(
        from config: MacroLKGConfig,
        catalog: BiomeCatalog? = nil
    ) -> MacrosBiomePalette {
        resolve(
            biome: config.displayBiome,
            colorScheme: config.displayColorScheme,
            customPalette: config.displayCustomPalette,
            catalog: catalog
        )
    }
}
