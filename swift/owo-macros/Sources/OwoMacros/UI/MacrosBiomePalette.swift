import AppKit
import Foundation
import OwoMacros

/// 8-bit sRGB color token mirroring `SpeakSkin` / `owo-mux/src/palette.rs`.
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

    // Compare opaque sRGB fills in linear light, including saturated biome colors.
    private var luminance: Double {
        func linear(_ byte: UInt8) -> Double {
            let v = Double(byte) / 255
            return v <= 0.04045 ? v / 12.92 : pow((v + 0.055) / 1.055, 2.4)
        }
        return 0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    }

    func contrast(with other: Self) -> Double {
        let a = luminance, b = other.luminance
        return (max(a, b) + 0.05) / (min(a, b) + 0.05)
    }

    var contrastingInk: Self {
        let black = Self(r: 0, g: 0, b: 0)
        let white = Self(r: 255, g: 255, b: 255)
        return contrast(with: black) > contrast(with: white) ? black : white
    }

    /// Relative perceptual brightness (`0...255`) for choosing high-contrast foreground ink.
    public var perceptualLuma: Double {
        0.299 * Double(r) + 0.587 * Double(g) + 0.114 * Double(b)
    }
}

/// Unified `display.biome` pack identifiers mirroring `owo-mux/src/palette.rs` & `SpeakSkinProtocol.swift`:
/// 4 canonical clean minimal packs (`slate-dark` default, `graphite`, `paper-light`, `nord-clean`),
/// the clean minimal `high-contrast` accessibility pack, and 10 pixel biomes.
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
        switch self {
        case .slateDark: return "Slate Dark"
        case .graphite: return "Graphite"
        case .paperLight: return "Paper Light"
        case .nordClean: return "Nord Clean"
        case .highContrast: return "High Contrast"
        case .ancientTemple: return "Ancient Temple"
        case .space: return "Space"
        case .christmas: return "Christmas"
        case .cozyStudio: return "Cozy Studio"
        case .deepOcean: return "Deep Ocean"
        case .sakuraShrine: return "Sakura Shrine"
        case .cyberArcade: return "Cyber Arcade"
        case .enchantedForest: return "Enchanted Forest"
        case .fourthOfJuly: return "4th of July"
        case .halloween: return "Halloween"
        }
    }

    /// Whether this pack uses crisp pixel-styled corners and monospaced chrome (`false` for minimal packs).
    public var usesPixelChrome: Bool {
        switch self {
        case .slateDark, .graphite, .paperLight, .nordClean, .highContrast:
            return false
        case .ancientTemple, .space, .christmas, .cozyStudio, .deepOcean,
             .sakuraShrine, .cyberArcade, .enchantedForest, .fourthOfJuly, .halloween:
            return true
        }
    }

    /// Parses a `display.biome` slug or ergonomic alias; returns `nil` on unknown IDs.
    public static func parse(_ raw: String?) -> MacrosBiomeID? {
        guard let raw else { return nil }
        let normalized = raw
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
            .replacingOccurrences(of: "_", with: "-")
        if let direct = MacrosBiomeID(rawValue: normalized) {
            return direct
        }
        switch normalized {
        case "default", "slate": return .slateDark
        case "paper", "light": return .paperLight
        case "nord", "arctic": return .nordClean
        case "hc": return .highContrast
        case "temple", "desert": return .ancientTemple
        case "studio": return .cozyStudio
        case "underwater", "ocean", "sea", "reef": return .deepOcean
        case "cherry-blossom", "sakura": return .sakuraShrine
        case "cyberpunk", "retro-arcade", "arcade", "neon", "synthwave": return .cyberArcade
        case "forest": return .enchantedForest
        case "july-4", "4th-of-july", "july4": return .fourthOfJuly
        case "xmas": return .christmas
        case "spooky": return .halloween
        default: return nil
        }
    }

    /// Resolves a `display.biome` slug with guaranteed fallback to `.slateDark`.
    public static func resolve(_ raw: String?) -> MacrosBiomeID {
        parse(raw) ?? .slateDark
    }
}

/// Complete resolved theme token set applied across `MacrosStudioWindowController`.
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
        let errCol = MacrosRGBA8(r: 0xF8, g: 0x71, b: 0x71)
        switch biome {
        case .slateDark:
            return MacrosBiomePalette(
                id: biome.rawValue,
                label: biome.label,
                usesPixelChrome: biome.usesPixelChrome,
                bg: MacrosRGBA8(r: 0x0F, g: 0x11, b: 0x17),
                panel: MacrosRGBA8(r: 0x16, g: 0x19, b: 0x22),
                panel2: MacrosRGBA8(r: 0x1E, g: 0x22, b: 0x2E),
                border: MacrosRGBA8(r: 0x2B, g: 0x32, b: 0x42),
                borderHi: MacrosRGBA8(r: 0x42, g: 0x4D, b: 0x66),
                text: MacrosRGBA8(r: 0xE6, g: 0xEA, b: 0xF2),
                muted: MacrosRGBA8(r: 0x8B, g: 0x95, b: 0xA8),
                accent: MacrosRGBA8(r: 0x5B, g: 0x8D, b: 0xEF),
                accent2: MacrosRGBA8(r: 0x38, g: 0xBD, b: 0xF8),
                ok: MacrosRGBA8(r: 0x34, g: 0xD3, b: 0x99),
                warn: MacrosRGBA8(r: 0xF5, g: 0x9E, b: 0x0B),
                err: errCol,
                idle: MacrosRGBA8(r: 0x6B, g: 0x72, b: 0x80),
                glow: MacrosRGBA8(r: 0x5B, g: 0x8D, b: 0xEF, a: 46),
                borderPx: 1.0,
                isLight: false
            )
        case .graphite:
            return MacrosBiomePalette(
                id: biome.rawValue,
                label: biome.label,
                usesPixelChrome: biome.usesPixelChrome,
                bg: MacrosRGBA8(r: 0x14, g: 0x14, b: 0x16),
                panel: MacrosRGBA8(r: 0x1C, g: 0x1C, b: 0x20),
                panel2: MacrosRGBA8(r: 0x25, g: 0x25, b: 0x2B),
                border: MacrosRGBA8(r: 0x32, g: 0x32, b: 0x3A),
                borderHi: MacrosRGBA8(r: 0x52, g: 0x52, b: 0x5E),
                text: MacrosRGBA8(r: 0xEC, g: 0xEC, b: 0xEF),
                muted: MacrosRGBA8(r: 0x93, g: 0x93, b: 0x9F),
                accent: MacrosRGBA8(r: 0xA1, g: 0xA1, b: 0xAA),
                accent2: MacrosRGBA8(r: 0x71, g: 0x71, b: 0x7A),
                ok: MacrosRGBA8(r: 0x4A, g: 0xDE, b: 0x80),
                warn: MacrosRGBA8(r: 0xFB, g: 0xBF, b: 0x24),
                err: errCol,
                idle: MacrosRGBA8(r: 0x71, g: 0x71, b: 0x7A),
                glow: MacrosRGBA8(r: 0xA1, g: 0xA1, b: 0xAA, a: 36),
                borderPx: 1.0,
                isLight: false
            )
        case .paperLight:
            return MacrosBiomePalette(
                id: biome.rawValue,
                label: biome.label,
                usesPixelChrome: biome.usesPixelChrome,
                bg: MacrosRGBA8(r: 0xF3, g: 0xF4, b: 0xF6),
                panel: MacrosRGBA8(r: 0xFF, g: 0xFF, b: 0xFF),
                panel2: MacrosRGBA8(r: 0xEE, g: 0xF0, b: 0xF4),
                border: MacrosRGBA8(r: 0xD0, g: 0xD5, b: 0xDD),
                borderHi: MacrosRGBA8(r: 0x98, g: 0xA2, b: 0xB3),
                text: MacrosRGBA8(r: 0x10, g: 0x18, b: 0x28),
                muted: MacrosRGBA8(r: 0x47, g: 0x54, b: 0x67),
                accent: MacrosRGBA8(r: 0x25, g: 0x63, b: 0xEB),
                accent2: MacrosRGBA8(r: 0x02, g: 0x84, b: 0xC7),
                ok: MacrosRGBA8(r: 0x15, g: 0x80, b: 0x3D),
                warn: MacrosRGBA8(r: 0xB4, g: 0x53, b: 0x09),
                err: MacrosRGBA8(r: 0xB9, g: 0x1C, b: 0x1C),
                idle: MacrosRGBA8(r: 0x66, g: 0x70, b: 0x85),
                glow: MacrosRGBA8(r: 0x25, g: 0x63, b: 0xEB, a: 36),
                borderPx: 1.0,
                isLight: true
            )
        case .nordClean:
            return MacrosBiomePalette(
                id: biome.rawValue,
                label: biome.label,
                usesPixelChrome: biome.usesPixelChrome,
                bg: MacrosRGBA8(r: 0x24, g: 0x29, b: 0x33),
                panel: MacrosRGBA8(r: 0x2E, g: 0x34, b: 0x40),
                panel2: MacrosRGBA8(r: 0x3B, g: 0x42, b: 0x52),
                border: MacrosRGBA8(r: 0x43, g: 0x4C, b: 0x5E),
                borderHi: MacrosRGBA8(r: 0x61, g: 0x6E, b: 0x88),
                text: MacrosRGBA8(r: 0xEC, g: 0xEF, b: 0xF4),
                muted: MacrosRGBA8(r: 0x9A, g: 0xA7, b: 0xBD),
                accent: MacrosRGBA8(r: 0x88, g: 0xC0, b: 0xD0),
                accent2: MacrosRGBA8(r: 0x81, g: 0xA1, b: 0xC1),
                ok: MacrosRGBA8(r: 0xA3, g: 0xBE, b: 0x8C),
                warn: MacrosRGBA8(r: 0xEB, g: 0xCB, b: 0x8B),
                err: MacrosRGBA8(r: 0xBF, g: 0x61, b: 0x6A),
                idle: MacrosRGBA8(r: 0x7B, g: 0x88, b: 0xA1),
                glow: MacrosRGBA8(r: 0x88, g: 0xC0, b: 0xD0, a: 46),
                borderPx: 1.0,
                isLight: false
            )
        case .highContrast:
            return MacrosBiomePalette(
                id: biome.rawValue,
                label: biome.label,
                usesPixelChrome: biome.usesPixelChrome,
                bg: MacrosRGBA8(r: 0x00, g: 0x00, b: 0x00),
                panel: MacrosRGBA8(r: 0x0A, g: 0x0A, b: 0x0D),
                panel2: MacrosRGBA8(r: 0x16, g: 0x16, b: 0x1C),
                border: MacrosRGBA8(r: 0x7A, g: 0x84, b: 0x99),
                borderHi: MacrosRGBA8(r: 0xFF, g: 0xFF, b: 0xFF),
                text: MacrosRGBA8(r: 0xFF, g: 0xFF, b: 0xFF),
                muted: MacrosRGBA8(r: 0xD1, g: 0xD5, b: 0xDB),
                accent: MacrosRGBA8(r: 0xFF, g: 0xD6, b: 0x0A),
                accent2: MacrosRGBA8(r: 0x38, g: 0xBD, b: 0xF8),
                ok: MacrosRGBA8(r: 0x4A, g: 0xDE, b: 0x80),
                warn: MacrosRGBA8(r: 0xFA, g: 0xCC, b: 0x15),
                err: MacrosRGBA8(r: 0xFF, g: 0x45, b: 0x3A),
                idle: MacrosRGBA8(r: 0x9C, g: 0xA3, b: 0xAF),
                glow: MacrosRGBA8(r: 0xFF, g: 0xD6, b: 0x0A, a: 72),
                borderPx: 1.5,
                isLight: false
            )
        case .ancientTemple:
            return MacrosBiomePalette(
                id: biome.rawValue,
                label: biome.label,
                usesPixelChrome: biome.usesPixelChrome,
                bg: MacrosRGBA8(r: 0x14, g: 0x10, b: 0x0D),
                panel: MacrosRGBA8(r: 0x1F, g: 0x19, b: 0x15),
                panel2: MacrosRGBA8(r: 0x2A, g: 0x21, b: 0x1B),
                border: MacrosRGBA8(r: 0x63, g: 0x4D, b: 0x39),
                borderHi: MacrosRGBA8(r: 0xA3, g: 0x7F, b: 0x59),
                text: MacrosRGBA8(r: 0xF6, g: 0xEE, b: 0xDC),
                muted: MacrosRGBA8(r: 0xB8, g: 0xA3, b: 0x8B),
                accent: MacrosRGBA8(r: 0xFF, g: 0x9F, b: 0x1C),
                accent2: MacrosRGBA8(r: 0x84, g: 0xCC, b: 0x16),
                ok: MacrosRGBA8(r: 0x84, g: 0xCC, b: 0x16),
                warn: MacrosRGBA8(r: 0xFF, g: 0x9F, b: 0x1C),
                err: errCol,
                idle: MacrosRGBA8(r: 0x9C, g: 0x8F, b: 0x80),
                glow: MacrosRGBA8(r: 0xFF, g: 0x9F, b: 0x1C, a: 122),
                borderPx: 2.0,
                isLight: false
            )
        case .space:
            return MacrosBiomePalette(
                id: biome.rawValue,
                label: biome.label,
                usesPixelChrome: biome.usesPixelChrome,
                bg: MacrosRGBA8(r: 0x07, g: 0x0B, b: 0x14),
                panel: MacrosRGBA8(r: 0x0E, g: 0x17, b: 0x26),
                panel2: MacrosRGBA8(r: 0x16, g: 0x22, b: 0x38),
                border: MacrosRGBA8(r: 0x2A, g: 0x43, b: 0x65),
                borderHi: MacrosRGBA8(r: 0x38, g: 0xBD, b: 0xF8),
                text: MacrosRGBA8(r: 0xE2, g: 0xF1, b: 0xFF),
                muted: MacrosRGBA8(r: 0x84, g: 0xA5, b: 0xC7),
                accent: MacrosRGBA8(r: 0x38, g: 0xBD, b: 0xF8),
                accent2: MacrosRGBA8(r: 0xF5, g: 0x9E, b: 0x0B),
                ok: MacrosRGBA8(r: 0x22, g: 0xD3, b: 0xEE),
                warn: MacrosRGBA8(r: 0xFB, g: 0xBF, b: 0x24),
                err: errCol,
                idle: MacrosRGBA8(r: 0x64, g: 0x74, b: 0x8B),
                glow: MacrosRGBA8(r: 0x38, g: 0xBD, b: 0xF8, a: 133),
                borderPx: 2.0,
                isLight: false
            )
        case .christmas:
            return MacrosBiomePalette(
                id: biome.rawValue,
                label: biome.label,
                usesPixelChrome: biome.usesPixelChrome,
                bg: MacrosRGBA8(r: 0x12, g: 0x17, b: 0x14),
                panel: MacrosRGBA8(r: 0x24, g: 0x19, b: 0x14),
                panel2: MacrosRGBA8(r: 0x31, g: 0x21, b: 0x19),
                border: MacrosRGBA8(r: 0x6B, g: 0x44, b: 0x2E),
                borderHi: MacrosRGBA8(r: 0xA1, g: 0x66, b: 0x43),
                text: MacrosRGBA8(r: 0xFD, g: 0xF6, b: 0xEC),
                muted: MacrosRGBA8(r: 0xC8, g: 0xAD, b: 0x98),
                accent: MacrosRGBA8(r: 0xF8, g: 0x71, b: 0x71),
                accent2: MacrosRGBA8(r: 0x4A, g: 0xDE, b: 0x80),
                ok: MacrosRGBA8(r: 0x4A, g: 0xDE, b: 0x80),
                warn: MacrosRGBA8(r: 0xFB, g: 0xBF, b: 0x24),
                err: errCol,
                idle: MacrosRGBA8(r: 0x94, g: 0xA3, b: 0xB8),
                glow: MacrosRGBA8(r: 0xF8, g: 0x71, b: 0x71, a: 122),
                borderPx: 2.0,
                isLight: false
            )
        case .cozyStudio:
            return MacrosBiomePalette(
                id: biome.rawValue,
                label: biome.label,
                usesPixelChrome: biome.usesPixelChrome,
                bg: MacrosRGBA8(r: 0x17, g: 0x14, b: 0x12),
                panel: MacrosRGBA8(r: 0x23, g: 0x1F, b: 0x1C),
                panel2: MacrosRGBA8(r: 0x2D, g: 0x28, b: 0x24),
                border: MacrosRGBA8(r: 0x57, g: 0x4E, b: 0x46),
                borderHi: MacrosRGBA8(r: 0xD9, g: 0xA0, b: 0x5B),
                text: MacrosRGBA8(r: 0xF7, g: 0xF0, b: 0xE6),
                muted: MacrosRGBA8(r: 0xB5, g: 0xA7, b: 0x98),
                accent: MacrosRGBA8(r: 0xF5, g: 0x9E, b: 0x0B),
                accent2: MacrosRGBA8(r: 0xFB, g: 0xBF, b: 0x24),
                ok: MacrosRGBA8(r: 0x86, g: 0xEF, b: 0xAC),
                warn: MacrosRGBA8(r: 0xF5, g: 0x9E, b: 0x0B),
                err: errCol,
                idle: MacrosRGBA8(r: 0xA8, g: 0xA2, b: 0x9E),
                glow: MacrosRGBA8(r: 0xF5, g: 0x9E, b: 0x0B, a: 115),
                borderPx: 2.0,
                isLight: false
            )
        case .deepOcean:
            return MacrosBiomePalette(
                id: biome.rawValue,
                label: biome.label,
                usesPixelChrome: biome.usesPixelChrome,
                bg: MacrosRGBA8(r: 0x04, g: 0x13, b: 0x1A),
                panel: MacrosRGBA8(r: 0x08, g: 0x20, b: 0x2C),
                panel2: MacrosRGBA8(r: 0x0D, g: 0x2C, b: 0x3B),
                border: MacrosRGBA8(r: 0x15, g: 0x5E, b: 0x75),
                borderHi: MacrosRGBA8(r: 0x2D, g: 0xD4, b: 0xBF),
                text: MacrosRGBA8(r: 0xE6, g: 0xFF, b: 0xFD),
                muted: MacrosRGBA8(r: 0x7D, g: 0xD3, b: 0xCF),
                accent: MacrosRGBA8(r: 0x2D, g: 0xD4, b: 0xBF),
                accent2: MacrosRGBA8(r: 0x38, g: 0xBD, b: 0xF8),
                ok: MacrosRGBA8(r: 0x2D, g: 0xD4, b: 0xBF),
                warn: MacrosRGBA8(r: 0xFB, g: 0x71, b: 0x85),
                err: errCol,
                idle: MacrosRGBA8(r: 0x64, g: 0x87, b: 0x94),
                glow: MacrosRGBA8(r: 0x2D, g: 0xD4, b: 0xBF, a: 133),
                borderPx: 2.0,
                isLight: false
            )
        case .sakuraShrine:
            return MacrosBiomePalette(
                id: biome.rawValue,
                label: biome.label,
                usesPixelChrome: biome.usesPixelChrome,
                bg: MacrosRGBA8(r: 0x17, g: 0x0D, b: 0x12),
                panel: MacrosRGBA8(r: 0x24, g: 0x14, b: 0x1B),
                panel2: MacrosRGBA8(r: 0x31, g: 0x1A, b: 0x24),
                border: MacrosRGBA8(r: 0x7F, g: 0x29, b: 0x43),
                borderHi: MacrosRGBA8(r: 0xF4, g: 0x72, b: 0xB6),
                text: MacrosRGBA8(r: 0xFF, g: 0xF1, b: 0xF5),
                muted: MacrosRGBA8(r: 0xD6, g: 0xA4, b: 0xB4),
                accent: MacrosRGBA8(r: 0xF4, g: 0x72, b: 0xB6),
                accent2: MacrosRGBA8(r: 0xFB, g: 0x71, b: 0x85),
                ok: MacrosRGBA8(r: 0xF9, g: 0xA8, b: 0xD4),
                warn: MacrosRGBA8(r: 0xFB, g: 0xBF, b: 0x24),
                err: errCol,
                idle: MacrosRGBA8(r: 0x9E, g: 0x76, b: 0x84),
                glow: MacrosRGBA8(r: 0xF4, g: 0x72, b: 0xB6, a: 133),
                borderPx: 2.0,
                isLight: false
            )
        case .cyberArcade:
            return MacrosBiomePalette(
                id: biome.rawValue,
                label: biome.label,
                usesPixelChrome: biome.usesPixelChrome,
                bg: MacrosRGBA8(r: 0x0B, g: 0x06, b: 0x14),
                panel: MacrosRGBA8(r: 0x15, g: 0x0C, b: 0x26),
                panel2: MacrosRGBA8(r: 0x20, g: 0x12, b: 0x38),
                border: MacrosRGBA8(r: 0x6D, g: 0x28, b: 0xD9),
                borderHi: MacrosRGBA8(r: 0xE8, g: 0x79, b: 0xF9),
                text: MacrosRGBA8(r: 0xF5, g: 0xF3, b: 0xFF),
                muted: MacrosRGBA8(r: 0xB7, g: 0x9C, b: 0xED),
                accent: MacrosRGBA8(r: 0xE8, g: 0x79, b: 0xF9),
                accent2: MacrosRGBA8(r: 0x22, g: 0xD3, b: 0xEE),
                ok: MacrosRGBA8(r: 0xA3, g: 0xE6, b: 0x35),
                warn: MacrosRGBA8(r: 0xFD, g: 0xE0, b: 0x47),
                err: errCol,
                idle: MacrosRGBA8(r: 0x7C, g: 0x6C, b: 0xA6),
                glow: MacrosRGBA8(r: 0xE8, g: 0x79, b: 0xF9, a: 140),
                borderPx: 3.0,
                isLight: false
            )
        case .enchantedForest:
            return MacrosBiomePalette(
                id: biome.rawValue,
                label: biome.label,
                usesPixelChrome: biome.usesPixelChrome,
                bg: MacrosRGBA8(r: 0x0B, g: 0x13, b: 0x0E),
                panel: MacrosRGBA8(r: 0x15, g: 0x21, b: 0x18),
                panel2: MacrosRGBA8(r: 0x1D, g: 0x2E, b: 0x22),
                border: MacrosRGBA8(r: 0x4D, g: 0x6B, b: 0x3C),
                borderHi: MacrosRGBA8(r: 0xA3, g: 0xE6, b: 0x35),
                text: MacrosRGBA8(r: 0xEF, g: 0xFA, b: 0xE9),
                muted: MacrosRGBA8(r: 0x9E, g: 0xB8, b: 0x96),
                accent: MacrosRGBA8(r: 0xA3, g: 0xE6, b: 0x35),
                accent2: MacrosRGBA8(r: 0xC0, g: 0x84, b: 0xFC),
                ok: MacrosRGBA8(r: 0x4A, g: 0xDE, b: 0x80),
                warn: MacrosRGBA8(r: 0xFD, g: 0xE0, b: 0x47),
                err: errCol,
                idle: MacrosRGBA8(r: 0x76, g: 0x8C, b: 0x72),
                glow: MacrosRGBA8(r: 0xA3, g: 0xE6, b: 0x35, a: 128),
                borderPx: 2.0,
                isLight: false
            )
        case .fourthOfJuly:
            return MacrosBiomePalette(
                id: biome.rawValue,
                label: biome.label,
                usesPixelChrome: biome.usesPixelChrome,
                bg: MacrosRGBA8(r: 0x0B, g: 0x11, b: 0x24),
                panel: MacrosRGBA8(r: 0x13, g: 0x1C, b: 0x38),
                panel2: MacrosRGBA8(r: 0x1B, g: 0x27, b: 0x4D),
                border: MacrosRGBA8(r: 0x33, g: 0x4E, b: 0x8C),
                borderHi: MacrosRGBA8(r: 0x60, g: 0xA5, b: 0xFA),
                text: MacrosRGBA8(r: 0xF1, g: 0xF5, b: 0xFF),
                muted: MacrosRGBA8(r: 0x9D, g: 0xB4, b: 0xE0),
                accent: MacrosRGBA8(r: 0xF4, g: 0x3F, b: 0x5E),
                accent2: MacrosRGBA8(r: 0xFB, g: 0xBF, b: 0x24),
                ok: MacrosRGBA8(r: 0x60, g: 0xA5, b: 0xFA),
                warn: MacrosRGBA8(r: 0xFB, g: 0xBF, b: 0x24),
                err: errCol,
                idle: MacrosRGBA8(r: 0x6B, g: 0x7F, b: 0xA8),
                glow: MacrosRGBA8(r: 0xF4, g: 0x3F, b: 0x5E, a: 133),
                borderPx: 2.0,
                isLight: false
            )
        case .halloween:
            return MacrosBiomePalette(
                id: biome.rawValue,
                label: biome.label,
                usesPixelChrome: biome.usesPixelChrome,
                bg: MacrosRGBA8(r: 0x12, g: 0x0C, b: 0x1A),
                panel: MacrosRGBA8(r: 0x1D, g: 0x13, b: 0x2B),
                panel2: MacrosRGBA8(r: 0x28, g: 0x1A, b: 0x3B),
                border: MacrosRGBA8(r: 0x5B, g: 0x2D, b: 0x7A),
                borderHi: MacrosRGBA8(r: 0xFB, g: 0x92, b: 0x3C),
                text: MacrosRGBA8(r: 0xFB, g: 0xF4, b: 0xFF),
                muted: MacrosRGBA8(r: 0xBB, g: 0xA0, b: 0xCF),
                accent: MacrosRGBA8(r: 0xFB, g: 0x92, b: 0x3C),
                accent2: MacrosRGBA8(r: 0xA3, g: 0xE6, b: 0x35),
                ok: MacrosRGBA8(r: 0xA3, g: 0xE6, b: 0x35),
                warn: MacrosRGBA8(r: 0xFB, g: 0x92, b: 0x3C),
                err: errCol,
                idle: MacrosRGBA8(r: 0x87, g: 0x6F, b: 0x9E),
                glow: MacrosRGBA8(r: 0xFB, g: 0x92, b: 0x3C, a: 138),
                borderPx: 2.0,
                isLight: false
            )
        }
    }

    /// Resolves the active pack directly from `display.biome`, defaulting to `slate-dark`.
    public static func resolve(biome: String?) -> MacrosBiomePalette {
        pack(MacrosBiomeID.resolve(biome))
    }

    /// Convenience resolver reading directly from `MacroLKGConfig`.
    public static func resolve(from config: MacroLKGConfig) -> MacrosBiomePalette {
        resolve(biome: config.displayBiome)
    }
}
