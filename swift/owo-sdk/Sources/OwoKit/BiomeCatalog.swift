// GENERATED FILE — DO NOT EDIT BY HAND.
// Source of truth: spec/packs/biomes/*/biome.json
// Regenerate with: python3 -B scripts/gen_biome_catalog.py

import Darwin
import Foundation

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

    public func withAlpha(_ alpha: UInt8) -> BiomeRGBA8 {
        BiomeRGBA8(r: r, g: g, b: b, a: alpha)
    }

    public func scaledAlpha(_ factor: Double) -> BiomeRGBA8 {
        let clamped = min(max(factor, 0.0), 1.0)
        let scaled = UInt8((Double(a) * clamped).rounded())
        return BiomeRGBA8(r: r, g: g, b: b, a: scaled)
    }

    /// WCAG 2.1 relative luminance for opaque sRGB channels.
    public var relativeLuminance: Double {
        func linear(_ byte: UInt8) -> Double {
            let v = Double(byte) / 255.0
            return v <= 0.04045 ? v / 12.92 : pow((v + 0.055) / 1.055, 2.4)
        }
        return 0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    }

    /// Alpha-composites `self` over opaque `background` via Porter-Duff source-over.
    public func composited(over background: BiomeRGBA8) -> BiomeRGBA8 {
        if a == 255 { return self }
        let alpha = Double(a) / 255.0
        let inv = 1.0 - alpha
        func blend(_ fg: UInt8, _ bg: UInt8) -> UInt8 {
            UInt8(min(max((Double(fg) * alpha + Double(bg) * inv).rounded(), 0.0), 255.0))
        }
        return BiomeRGBA8(
            r: blend(r, background.r),
            g: blend(g, background.g),
            b: blend(b, background.b),
            a: 255
        )
    }

    /// WCAG 2.1 contrast ratio between `self` (foreground) and `other` (background).
    public func wcagContrast(with other: BiomeRGBA8) -> Double {
        let effFg = composited(over: other)
        let l1 = effFg.relativeLuminance
        let l2 = other.relativeLuminance
        return (max(l1, l2) + 0.05) / (min(l1, l2) + 0.05)
    }

    /// High-contrast ink (`#000000` or `#FFFFFF`) maximizing contrast against `self`.
    public var contrastingInk: BiomeRGBA8 {
        let black = BiomeRGBA8(r: 0, g: 0, b: 0)
        let white = BiomeRGBA8(r: 255, g: 255, b: 255)
        return wcagContrast(with: black) > wcagContrast(with: white) ? black : white
    }

    /// Perceptual BT.601 brightness (`0...255`).
    public var perceptualLuma: Double {
        0.299 * Double(r) + 0.587 * Double(g) + 0.114 * Double(b)
    }

    /// Returns `true` when perceptual BT.601 luminance is light (`>= 128`).
    public var isLight: Bool {
        (UInt32(r) * 299 + UInt32(g) * 587 + UInt32(b) * 114) >= 128_000
    }

    /// Strictly parses `#RRGGBB`, `#RRGGBBAA`, `rgb(r, g, b)`, or `rgba(r, g, b, a)` matching
    /// `biome-pack.schema.json#/$defs/colorValue` and `owo-packs::parse_color`.
    public static func parse(_ raw: String) -> BiomeRGBA8? {
        if raw.hasPrefix("#") {
            let hex = String(raw.dropFirst())
            guard (hex.count == 6 || hex.count == 8),
                  hex.unicodeScalars.allSatisfy({
                      ("0"..."9").contains($0)
                          || ("a"..."f").contains($0)
                          || ("A"..."F").contains($0)
                  })
            else {
                return nil
            }
            let bytes = Array(hex)
            func byteAt(_ idx: Int) -> UInt8? {
                UInt8(String(bytes[idx...(idx + 1)]), radix: 16)
            }
            guard let r = byteAt(0), let g = byteAt(2), let b = byteAt(4) else { return nil }
            let a: UInt8
            if bytes.count == 8 {
                guard let parsedA = byteAt(6) else { return nil }
                a = parsedA
            } else {
                a = 255
            }
            return BiomeRGBA8(r: r, g: g, b: b, a: a)
        }

        func parseStrictU8(_ token: Substring) -> UInt8? {
            let s = token.trimmingCharacters(in: .whitespaces)
            guard !s.isEmpty, s.count <= 3,
                  s.unicodeScalars.allSatisfy({ ("0"..."9").contains($0) })
            else {
                return nil
            }
            if s.count > 1, s.hasPrefix("0"), s != "00" { return nil }
            return UInt8(s)
        }

        func parseStrictAlpha(_ token: Substring) -> UInt8? {
            let s = token.trimmingCharacters(in: .whitespaces)
            let valid: Bool
            if s == "1" || s == "0" {
                valid = true
            } else if s.hasPrefix("1.") {
                let frac = s.dropFirst(2)
                valid = !frac.isEmpty && frac.unicodeScalars.allSatisfy({ $0 == "0" })
            } else if s.hasPrefix("0.") {
                let frac = s.dropFirst(2)
                valid = !frac.isEmpty && frac.unicodeScalars.allSatisfy({ ("0"..."9").contains($0) })
            } else if s.hasPrefix(".") {
                let frac = s.dropFirst(1)
                valid = !frac.isEmpty && frac.unicodeScalars.allSatisfy({ ("0"..."9").contains($0) })
            } else {
                valid = false
            }
            guard valid, let v = Double(s), v.isFinite, v >= 0.0, v <= 1.0 else { return nil }
            return UInt8(min(max((v * 255.0).rounded(), 0.0), 255.0))
        }

        if raw.hasPrefix("rgb("), raw.hasSuffix(")") {
            let inner = raw.dropFirst(4).dropLast(1)
            let parts = inner.split(separator: ",", omittingEmptySubsequences: false)
            guard parts.count == 3,
                  let r = parseStrictU8(parts[0]),
                  let g = parseStrictU8(parts[1]),
                  let b = parseStrictU8(parts[2])
            else {
                return nil
            }
            return BiomeRGBA8(r: r, g: g, b: b, a: 255)
        }

        if raw.hasPrefix("rgba("), raw.hasSuffix(")") {
            let inner = raw.dropFirst(5).dropLast(1)
            let parts = inner.split(separator: ",", omittingEmptySubsequences: false)
            guard parts.count == 4,
                  let r = parseStrictU8(parts[0]),
                  let g = parseStrictU8(parts[1]),
                  let b = parseStrictU8(parts[2]),
                  let a = parseStrictAlpha(parts[3])
            else {
                return nil
            }
            return BiomeRGBA8(r: r, g: g, b: b, a: a)
        }

        return nil
    }
}

/// Chrome style derived from `owo.biome-pack.v1/v2` (`minimal` vs `pixel`).
public enum BiomeChromeStyle: String, Sendable, Equatable, Hashable, Codable {
    case minimal = "minimal"
    case pixel = "pixel"

    public var usesPixelChrome: Bool { self == .pixel }
    public var speakSkinSlug: String { self == .pixel ? "pixel-biome" : "native-minimal" }
    public var wireDisplayMode: String { self == .pixel ? "fun" : "boring" }
}

/// Complete resolved RGBA8 token set for any shipped or custom `BiomePack`.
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
        self.glow = glow
        self.borderPx = borderPx
        self.isLight = isLight
    }

    public var accentInk: BiomeRGBA8 {
        accent.contrastingInk
    }

    public func labelInk(_ token: BiomeRGBA8, on fill: BiomeRGBA8) -> BiomeRGBA8 {
        token.wcagContrast(with: fill) >= 4.5 ? token : text
    }
}

/// Canonical metadata and resolved palette for a single shipped or custom biome pack.
public struct BiomeDescriptor: Sendable, Equatable, Hashable, Codable {
    public let id: String
    public let name: String
    public let shortLabel: String
    public let tag: String
    public let chromeStyle: BiomeChromeStyle
    public let showHabitat: Bool
    public let palette: BiomePaletteTokens

    public init(
        id: String,
        name: String,
        shortLabel: String,
        tag: String,
        chromeStyle: BiomeChromeStyle,
        showHabitat: Bool,
        palette: BiomePaletteTokens
    ) {
        self.id = id
        self.name = name
        self.shortLabel = shortLabel
        self.tag = tag
        self.chromeStyle = chromeStyle
        self.showHabitat = showHabitat
        self.palette = palette
    }

    public var isMinimal: Bool { chromeStyle == .minimal }
    public var isPixel: Bool { chromeStyle == .pixel }
    public var isLight: Bool { palette.isLight }
}

/// Single authoritative Swift biome catalog generated from `spec/packs/biomes/*/biome.json`
/// plus fail-closed disk loader for custom `$OWO_HOME/packs/biomes/*/biome.json` packs.
public struct BiomeCatalog: Sendable, Equatable {
    public static let defaultBiomeID = "slate-dark"
    public static let defaultPixelBiomeID = "ancient-temple"
    public static let minWcagAAContrast: Double = 4.5
    public static let maxManifestBytes: Int = 1_048_576

    public static let canonicalMinimal: [BiomeDescriptor] = [
        BiomeDescriptor(
            id: "slate-dark",
            name: "Slate Dark",
            shortLabel: "Slate Dark",
            tag: "DEFAULT DARK",
            chromeStyle: .minimal,
            showHabitat: false,
            palette: BiomePaletteTokens(
                bg: BiomeRGBA8(r: 0x0F, g: 0x11, b: 0x17),
                surface: BiomeRGBA8(r: 0x12, g: 0x15, b: 0x1D),
                panel: BiomeRGBA8(r: 0x16, g: 0x19, b: 0x22),
                panel2: BiomeRGBA8(r: 0x1E, g: 0x22, b: 0x2E),
                chrome: BiomeRGBA8(r: 0x1A, g: 0x1E, b: 0x29),
                termBg: BiomeRGBA8(r: 0x0C, g: 0x0E, b: 0x13),
                border: BiomeRGBA8(r: 0x2B, g: 0x32, b: 0x42),
                borderHi: BiomeRGBA8(r: 0x42, g: 0x4D, b: 0x66),
                text: BiomeRGBA8(r: 0xE6, g: 0xEA, b: 0xF2),
                muted: BiomeRGBA8(r: 0x8B, g: 0x95, b: 0xA8),
                accent: BiomeRGBA8(r: 0x5B, g: 0x8D, b: 0xEF),
                accent2: BiomeRGBA8(r: 0x38, g: 0xBD, b: 0xF8),
                ok: BiomeRGBA8(r: 0x34, g: 0xD3, b: 0x99),
                warn: BiomeRGBA8(r: 0xF5, g: 0x9E, b: 0x0B),
                err: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71),
                idle: BiomeRGBA8(r: 0x6B, g: 0x72, b: 0x80),
                glow: BiomeRGBA8(r: 0x5B, g: 0x8D, b: 0xEF, a: 46),
                borderPx: 1.0,
                isLight: false
            )
        ),
        BiomeDescriptor(
            id: "graphite",
            name: "Graphite",
            shortLabel: "Graphite",
            tag: "NEUTRAL MONO",
            chromeStyle: .minimal,
            showHabitat: false,
            palette: BiomePaletteTokens(
                bg: BiomeRGBA8(r: 0x14, g: 0x14, b: 0x16),
                surface: BiomeRGBA8(r: 0x17, g: 0x17, b: 0x1B),
                panel: BiomeRGBA8(r: 0x1C, g: 0x1C, b: 0x20),
                panel2: BiomeRGBA8(r: 0x25, g: 0x25, b: 0x2B),
                chrome: BiomeRGBA8(r: 0x21, g: 0x21, b: 0x26),
                termBg: BiomeRGBA8(r: 0x11, g: 0x11, b: 0x13),
                border: BiomeRGBA8(r: 0x32, g: 0x32, b: 0x3A),
                borderHi: BiomeRGBA8(r: 0x52, g: 0x52, b: 0x5E),
                text: BiomeRGBA8(r: 0xEC, g: 0xEC, b: 0xEF),
                muted: BiomeRGBA8(r: 0x93, g: 0x93, b: 0x9F),
                accent: BiomeRGBA8(r: 0xA1, g: 0xA1, b: 0xAA),
                accent2: BiomeRGBA8(r: 0x71, g: 0x71, b: 0x7A),
                ok: BiomeRGBA8(r: 0x4A, g: 0xDE, b: 0x80),
                warn: BiomeRGBA8(r: 0xFB, g: 0xBF, b: 0x24),
                err: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71),
                idle: BiomeRGBA8(r: 0x71, g: 0x71, b: 0x7A),
                glow: BiomeRGBA8(r: 0xA1, g: 0xA1, b: 0xAA, a: 36),
                borderPx: 1.0,
                isLight: false
            )
        ),
        BiomeDescriptor(
            id: "paper-light",
            name: "Paper Light",
            shortLabel: "Paper Light",
            tag: "HIGH-CONTRAST",
            chromeStyle: .minimal,
            showHabitat: false,
            palette: BiomePaletteTokens(
                bg: BiomeRGBA8(r: 0xF3, g: 0xF4, b: 0xF6),
                surface: BiomeRGBA8(r: 0xF8, g: 0xF9, b: 0xFB),
                panel: BiomeRGBA8(r: 0xFF, g: 0xFF, b: 0xFF),
                panel2: BiomeRGBA8(r: 0xEE, g: 0xF0, b: 0xF4),
                chrome: BiomeRGBA8(r: 0xEE, g: 0xF0, b: 0xF4),
                termBg: BiomeRGBA8(r: 0xFA, g: 0xFB, b: 0xFC),
                border: BiomeRGBA8(r: 0xD0, g: 0xD5, b: 0xDD),
                borderHi: BiomeRGBA8(r: 0x98, g: 0xA2, b: 0xB3),
                text: BiomeRGBA8(r: 0x10, g: 0x18, b: 0x28),
                muted: BiomeRGBA8(r: 0x47, g: 0x54, b: 0x67),
                accent: BiomeRGBA8(r: 0x25, g: 0x63, b: 0xEB),
                accent2: BiomeRGBA8(r: 0x02, g: 0x84, b: 0xC7),
                ok: BiomeRGBA8(r: 0x15, g: 0x80, b: 0x3D),
                warn: BiomeRGBA8(r: 0xB4, g: 0x53, b: 0x09),
                err: BiomeRGBA8(r: 0xB9, g: 0x1C, b: 0x1C),
                idle: BiomeRGBA8(r: 0x66, g: 0x70, b: 0x85),
                glow: BiomeRGBA8(r: 0x25, g: 0x63, b: 0xEB, a: 36),
                borderPx: 1.0,
                isLight: true
            )
        ),
        BiomeDescriptor(
            id: "nord-clean",
            name: "Nord Clean",
            shortLabel: "Nord Clean",
            tag: "ARCTIC SLATE",
            chromeStyle: .minimal,
            showHabitat: false,
            palette: BiomePaletteTokens(
                bg: BiomeRGBA8(r: 0x24, g: 0x29, b: 0x33),
                surface: BiomeRGBA8(r: 0x27, g: 0x2C, b: 0x36),
                panel: BiomeRGBA8(r: 0x2E, g: 0x34, b: 0x40),
                panel2: BiomeRGBA8(r: 0x3B, g: 0x42, b: 0x52),
                chrome: BiomeRGBA8(r: 0x34, g: 0x3B, b: 0x49),
                termBg: BiomeRGBA8(r: 0x20, g: 0x25, b: 0x2E),
                border: BiomeRGBA8(r: 0x43, g: 0x4C, b: 0x5E),
                borderHi: BiomeRGBA8(r: 0x61, g: 0x6E, b: 0x88),
                text: BiomeRGBA8(r: 0xEC, g: 0xEF, b: 0xF4),
                muted: BiomeRGBA8(r: 0x9A, g: 0xA7, b: 0xBD),
                accent: BiomeRGBA8(r: 0x88, g: 0xC0, b: 0xD0),
                accent2: BiomeRGBA8(r: 0x81, g: 0xA1, b: 0xC1),
                ok: BiomeRGBA8(r: 0xA3, g: 0xBE, b: 0x8C),
                warn: BiomeRGBA8(r: 0xEB, g: 0xCB, b: 0x8B),
                err: BiomeRGBA8(r: 0xBF, g: 0x61, b: 0x6A),
                idle: BiomeRGBA8(r: 0x7B, g: 0x88, b: 0xA1),
                glow: BiomeRGBA8(r: 0x88, g: 0xC0, b: 0xD0, a: 46),
                borderPx: 1.0,
                isLight: false
            )
        ),
        BiomeDescriptor(
            id: "high-contrast",
            name: "High Contrast",
            shortLabel: "High Contrast",
            tag: "WCAG AAA",
            chromeStyle: .minimal,
            showHabitat: false,
            palette: BiomePaletteTokens(
                bg: BiomeRGBA8(r: 0x00, g: 0x00, b: 0x00),
                surface: BiomeRGBA8(r: 0x0A, g: 0x0A, b: 0x0D),
                panel: BiomeRGBA8(r: 0x0A, g: 0x0A, b: 0x0D),
                panel2: BiomeRGBA8(r: 0x16, g: 0x16, b: 0x1C),
                chrome: BiomeRGBA8(r: 0x16, g: 0x16, b: 0x1C),
                termBg: BiomeRGBA8(r: 0x00, g: 0x00, b: 0x00),
                border: BiomeRGBA8(r: 0x7A, g: 0x84, b: 0x99),
                borderHi: BiomeRGBA8(r: 0xFF, g: 0xFF, b: 0xFF),
                text: BiomeRGBA8(r: 0xFF, g: 0xFF, b: 0xFF),
                muted: BiomeRGBA8(r: 0xD1, g: 0xD5, b: 0xDB),
                accent: BiomeRGBA8(r: 0xFF, g: 0xD6, b: 0x0A),
                accent2: BiomeRGBA8(r: 0x38, g: 0xBD, b: 0xF8),
                ok: BiomeRGBA8(r: 0x4A, g: 0xDE, b: 0x80),
                warn: BiomeRGBA8(r: 0xFA, g: 0xCC, b: 0x15),
                err: BiomeRGBA8(r: 0xFF, g: 0x45, b: 0x3A),
                idle: BiomeRGBA8(r: 0x9C, g: 0xA3, b: 0xAF),
                glow: BiomeRGBA8(r: 0xFF, g: 0xD6, b: 0x0A, a: 72),
                borderPx: 2.0,
                isLight: false
            )
        ),
    ]

    public static let canonicalPixel: [BiomeDescriptor] = [
        BiomeDescriptor(
            id: "ancient-temple",
            name: "Ancient Temple",
            shortLabel: "Temple",
            tag: "TORCH + MOSS",
            chromeStyle: .pixel,
            showHabitat: true,
            palette: BiomePaletteTokens(
                bg: BiomeRGBA8(r: 0x14, g: 0x10, b: 0x0D),
                surface: BiomeRGBA8(r: 0x1F, g: 0x19, b: 0x15),
                panel: BiomeRGBA8(r: 0x1F, g: 0x19, b: 0x15),
                panel2: BiomeRGBA8(r: 0x2A, g: 0x21, b: 0x1B),
                chrome: BiomeRGBA8(r: 0x2A, g: 0x21, b: 0x1B),
                termBg: BiomeRGBA8(r: 0x11, g: 0x0D, b: 0x0A),
                border: BiomeRGBA8(r: 0x63, g: 0x4D, b: 0x39),
                borderHi: BiomeRGBA8(r: 0xA3, g: 0x7F, b: 0x59),
                text: BiomeRGBA8(r: 0xF6, g: 0xEE, b: 0xDC),
                muted: BiomeRGBA8(r: 0xB8, g: 0xA3, b: 0x8B),
                accent: BiomeRGBA8(r: 0xFF, g: 0x9F, b: 0x1C),
                accent2: BiomeRGBA8(r: 0x84, g: 0xCC, b: 0x16),
                ok: BiomeRGBA8(r: 0x84, g: 0xCC, b: 0x16),
                warn: BiomeRGBA8(r: 0xFF, g: 0x9F, b: 0x1C),
                err: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71),
                idle: BiomeRGBA8(r: 0x9C, g: 0x8F, b: 0x80),
                glow: BiomeRGBA8(r: 0xFF, g: 0x9F, b: 0x1C, a: 122),
                borderPx: 2.0,
                isLight: false
            )
        ),
        BiomeDescriptor(
            id: "christmas",
            name: "Christmas",
            shortLabel: "Xmas",
            tag: "SNOW + PINE",
            chromeStyle: .pixel,
            showHabitat: true,
            palette: BiomePaletteTokens(
                bg: BiomeRGBA8(r: 0x12, g: 0x17, b: 0x14),
                surface: BiomeRGBA8(r: 0x24, g: 0x19, b: 0x14),
                panel: BiomeRGBA8(r: 0x24, g: 0x19, b: 0x14),
                panel2: BiomeRGBA8(r: 0x31, g: 0x21, b: 0x19),
                chrome: BiomeRGBA8(r: 0x31, g: 0x21, b: 0x19),
                termBg: BiomeRGBA8(r: 0x12, g: 0x0E, b: 0x0C),
                border: BiomeRGBA8(r: 0x6B, g: 0x44, b: 0x2E),
                borderHi: BiomeRGBA8(r: 0xA1, g: 0x66, b: 0x43),
                text: BiomeRGBA8(r: 0xFD, g: 0xF6, b: 0xEC),
                muted: BiomeRGBA8(r: 0xC8, g: 0xAD, b: 0x98),
                accent: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71),
                accent2: BiomeRGBA8(r: 0x4A, g: 0xDE, b: 0x80),
                ok: BiomeRGBA8(r: 0x4A, g: 0xDE, b: 0x80),
                warn: BiomeRGBA8(r: 0xFB, g: 0xBF, b: 0x24),
                err: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71),
                idle: BiomeRGBA8(r: 0x94, g: 0xA3, b: 0xB8),
                glow: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71, a: 122),
                borderPx: 2.0,
                isLight: false
            )
        ),
        BiomeDescriptor(
            id: "cozy-studio",
            name: "Cozy Studio",
            shortLabel: "Studio",
            tag: "PEGBOARD",
            chromeStyle: .pixel,
            showHabitat: true,
            palette: BiomePaletteTokens(
                bg: BiomeRGBA8(r: 0x17, g: 0x14, b: 0x12),
                surface: BiomeRGBA8(r: 0x23, g: 0x1F, b: 0x1C),
                panel: BiomeRGBA8(r: 0x23, g: 0x1F, b: 0x1C),
                panel2: BiomeRGBA8(r: 0x2D, g: 0x28, b: 0x24),
                chrome: BiomeRGBA8(r: 0x2D, g: 0x28, b: 0x24),
                termBg: BiomeRGBA8(r: 0x14, g: 0x12, b: 0x10),
                border: BiomeRGBA8(r: 0x57, g: 0x4E, b: 0x46),
                borderHi: BiomeRGBA8(r: 0xD9, g: 0xA0, b: 0x5B),
                text: BiomeRGBA8(r: 0xF7, g: 0xF0, b: 0xE6),
                muted: BiomeRGBA8(r: 0xB5, g: 0xA7, b: 0x98),
                accent: BiomeRGBA8(r: 0xF5, g: 0x9E, b: 0x0B),
                accent2: BiomeRGBA8(r: 0xFB, g: 0xBF, b: 0x24),
                ok: BiomeRGBA8(r: 0x86, g: 0xEF, b: 0xAC),
                warn: BiomeRGBA8(r: 0xF5, g: 0x9E, b: 0x0B),
                err: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71),
                idle: BiomeRGBA8(r: 0xA8, g: 0xA2, b: 0x9E),
                glow: BiomeRGBA8(r: 0xF5, g: 0x9E, b: 0x0B, a: 115),
                borderPx: 2.0,
                isLight: false
            )
        ),
        BiomeDescriptor(
            id: "cyber-arcade",
            name: "Cyber Arcade",
            shortLabel: "Arcade",
            tag: "CRT + NEON",
            chromeStyle: .pixel,
            showHabitat: true,
            palette: BiomePaletteTokens(
                bg: BiomeRGBA8(r: 0x0B, g: 0x06, b: 0x14),
                surface: BiomeRGBA8(r: 0x15, g: 0x0C, b: 0x26),
                panel: BiomeRGBA8(r: 0x15, g: 0x0C, b: 0x26),
                panel2: BiomeRGBA8(r: 0x20, g: 0x12, b: 0x38),
                chrome: BiomeRGBA8(r: 0x20, g: 0x12, b: 0x38),
                termBg: BiomeRGBA8(r: 0x08, g: 0x04, b: 0x10),
                border: BiomeRGBA8(r: 0x6D, g: 0x28, b: 0xD9),
                borderHi: BiomeRGBA8(r: 0xE8, g: 0x79, b: 0xF9),
                text: BiomeRGBA8(r: 0xF5, g: 0xF3, b: 0xFF),
                muted: BiomeRGBA8(r: 0xB7, g: 0x9C, b: 0xED),
                accent: BiomeRGBA8(r: 0xE8, g: 0x79, b: 0xF9),
                accent2: BiomeRGBA8(r: 0x22, g: 0xD3, b: 0xEE),
                ok: BiomeRGBA8(r: 0xA3, g: 0xE6, b: 0x35),
                warn: BiomeRGBA8(r: 0xFD, g: 0xE0, b: 0x47),
                err: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71),
                idle: BiomeRGBA8(r: 0x7C, g: 0x6C, b: 0xA6),
                glow: BiomeRGBA8(r: 0xE8, g: 0x79, b: 0xF9, a: 140),
                borderPx: 3.0,
                isLight: false
            )
        ),
        BiomeDescriptor(
            id: "deep-ocean",
            name: "Deep Ocean",
            shortLabel: "Ocean",
            tag: "KELP + SONAR",
            chromeStyle: .pixel,
            showHabitat: true,
            palette: BiomePaletteTokens(
                bg: BiomeRGBA8(r: 0x04, g: 0x13, b: 0x1A),
                surface: BiomeRGBA8(r: 0x08, g: 0x20, b: 0x2C),
                panel: BiomeRGBA8(r: 0x08, g: 0x20, b: 0x2C),
                panel2: BiomeRGBA8(r: 0x0D, g: 0x2C, b: 0x3B),
                chrome: BiomeRGBA8(r: 0x0D, g: 0x2C, b: 0x3B),
                termBg: BiomeRGBA8(r: 0x04, g: 0x10, b: 0x16),
                border: BiomeRGBA8(r: 0x15, g: 0x5E, b: 0x75),
                borderHi: BiomeRGBA8(r: 0x2D, g: 0xD4, b: 0xBF),
                text: BiomeRGBA8(r: 0xE6, g: 0xFF, b: 0xFD),
                muted: BiomeRGBA8(r: 0x7D, g: 0xD3, b: 0xCF),
                accent: BiomeRGBA8(r: 0x2D, g: 0xD4, b: 0xBF),
                accent2: BiomeRGBA8(r: 0x38, g: 0xBD, b: 0xF8),
                ok: BiomeRGBA8(r: 0x2D, g: 0xD4, b: 0xBF),
                warn: BiomeRGBA8(r: 0xFB, g: 0x71, b: 0x85),
                err: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71),
                idle: BiomeRGBA8(r: 0x64, g: 0x87, b: 0x94),
                glow: BiomeRGBA8(r: 0x2D, g: 0xD4, b: 0xBF, a: 133),
                borderPx: 2.0,
                isLight: false
            )
        ),
        BiomeDescriptor(
            id: "enchanted-forest",
            name: "Enchanted Forest",
            shortLabel: "Forest",
            tag: "SHROOMS + SPORE",
            chromeStyle: .pixel,
            showHabitat: true,
            palette: BiomePaletteTokens(
                bg: BiomeRGBA8(r: 0x0B, g: 0x13, b: 0x0E),
                surface: BiomeRGBA8(r: 0x15, g: 0x21, b: 0x18),
                panel: BiomeRGBA8(r: 0x15, g: 0x21, b: 0x18),
                panel2: BiomeRGBA8(r: 0x1D, g: 0x2E, b: 0x22),
                chrome: BiomeRGBA8(r: 0x1D, g: 0x2E, b: 0x22),
                termBg: BiomeRGBA8(r: 0x09, g: 0x10, b: 0x0B),
                border: BiomeRGBA8(r: 0x4D, g: 0x6B, b: 0x3C),
                borderHi: BiomeRGBA8(r: 0xA3, g: 0xE6, b: 0x35),
                text: BiomeRGBA8(r: 0xEF, g: 0xFA, b: 0xE9),
                muted: BiomeRGBA8(r: 0x9E, g: 0xB8, b: 0x96),
                accent: BiomeRGBA8(r: 0xA3, g: 0xE6, b: 0x35),
                accent2: BiomeRGBA8(r: 0xC0, g: 0x84, b: 0xFC),
                ok: BiomeRGBA8(r: 0x4A, g: 0xDE, b: 0x80),
                warn: BiomeRGBA8(r: 0xFD, g: 0xE0, b: 0x47),
                err: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71),
                idle: BiomeRGBA8(r: 0x76, g: 0x8C, b: 0x72),
                glow: BiomeRGBA8(r: 0xA3, g: 0xE6, b: 0x35, a: 128),
                borderPx: 2.0,
                isLight: false
            )
        ),
        BiomeDescriptor(
            id: "fourth-of-july",
            name: "4th of July",
            shortLabel: "July 4th",
            tag: "FIREWORKS + BUNTING",
            chromeStyle: .pixel,
            showHabitat: true,
            palette: BiomePaletteTokens(
                bg: BiomeRGBA8(r: 0x0B, g: 0x11, b: 0x24),
                surface: BiomeRGBA8(r: 0x13, g: 0x1C, b: 0x38),
                panel: BiomeRGBA8(r: 0x13, g: 0x1C, b: 0x38),
                panel2: BiomeRGBA8(r: 0x1B, g: 0x27, b: 0x4D),
                chrome: BiomeRGBA8(r: 0x1B, g: 0x27, b: 0x4D),
                termBg: BiomeRGBA8(r: 0x08, g: 0x0D, b: 0x1C),
                border: BiomeRGBA8(r: 0x33, g: 0x4E, b: 0x8C),
                borderHi: BiomeRGBA8(r: 0x60, g: 0xA5, b: 0xFA),
                text: BiomeRGBA8(r: 0xF1, g: 0xF5, b: 0xFF),
                muted: BiomeRGBA8(r: 0x9D, g: 0xB4, b: 0xE0),
                accent: BiomeRGBA8(r: 0xF4, g: 0x3F, b: 0x5E),
                accent2: BiomeRGBA8(r: 0xFB, g: 0xBF, b: 0x24),
                ok: BiomeRGBA8(r: 0x60, g: 0xA5, b: 0xFA),
                warn: BiomeRGBA8(r: 0xFB, g: 0xBF, b: 0x24),
                err: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71),
                idle: BiomeRGBA8(r: 0x6B, g: 0x7F, b: 0xA8),
                glow: BiomeRGBA8(r: 0xF4, g: 0x3F, b: 0x5E, a: 133),
                borderPx: 2.0,
                isLight: false
            )
        ),
        BiomeDescriptor(
            id: "halloween",
            name: "Halloween",
            shortLabel: "Spooky",
            tag: "PUMPKINS + BATS",
            chromeStyle: .pixel,
            showHabitat: true,
            palette: BiomePaletteTokens(
                bg: BiomeRGBA8(r: 0x12, g: 0x0C, b: 0x1A),
                surface: BiomeRGBA8(r: 0x1D, g: 0x13, b: 0x2B),
                panel: BiomeRGBA8(r: 0x1D, g: 0x13, b: 0x2B),
                panel2: BiomeRGBA8(r: 0x28, g: 0x1A, b: 0x3B),
                chrome: BiomeRGBA8(r: 0x28, g: 0x1A, b: 0x3B),
                termBg: BiomeRGBA8(r: 0x0D, g: 0x08, b: 0x14),
                border: BiomeRGBA8(r: 0x5B, g: 0x2D, b: 0x7A),
                borderHi: BiomeRGBA8(r: 0xFB, g: 0x92, b: 0x3C),
                text: BiomeRGBA8(r: 0xFB, g: 0xF4, b: 0xFF),
                muted: BiomeRGBA8(r: 0xBB, g: 0xA0, b: 0xCF),
                accent: BiomeRGBA8(r: 0xFB, g: 0x92, b: 0x3C),
                accent2: BiomeRGBA8(r: 0xA3, g: 0xE6, b: 0x35),
                ok: BiomeRGBA8(r: 0xA3, g: 0xE6, b: 0x35),
                warn: BiomeRGBA8(r: 0xFB, g: 0x92, b: 0x3C),
                err: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71),
                idle: BiomeRGBA8(r: 0x87, g: 0x6F, b: 0x9E),
                glow: BiomeRGBA8(r: 0xFB, g: 0x92, b: 0x3C, a: 138),
                borderPx: 2.0,
                isLight: false
            )
        ),
        BiomeDescriptor(
            id: "sakura-shrine",
            name: "Sakura Shrine",
            shortLabel: "Sakura",
            tag: "SHOJI + LANTERN",
            chromeStyle: .pixel,
            showHabitat: true,
            palette: BiomePaletteTokens(
                bg: BiomeRGBA8(r: 0x17, g: 0x0D, b: 0x12),
                surface: BiomeRGBA8(r: 0x24, g: 0x14, b: 0x1B),
                panel: BiomeRGBA8(r: 0x24, g: 0x14, b: 0x1B),
                panel2: BiomeRGBA8(r: 0x31, g: 0x1A, b: 0x24),
                chrome: BiomeRGBA8(r: 0x31, g: 0x1A, b: 0x24),
                termBg: BiomeRGBA8(r: 0x14, g: 0x0B, b: 0x0F),
                border: BiomeRGBA8(r: 0x7F, g: 0x29, b: 0x43),
                borderHi: BiomeRGBA8(r: 0xF4, g: 0x72, b: 0xB6),
                text: BiomeRGBA8(r: 0xFF, g: 0xF1, b: 0xF5),
                muted: BiomeRGBA8(r: 0xD6, g: 0xA4, b: 0xB4),
                accent: BiomeRGBA8(r: 0xF4, g: 0x72, b: 0xB6),
                accent2: BiomeRGBA8(r: 0xFB, g: 0x71, b: 0x85),
                ok: BiomeRGBA8(r: 0xF9, g: 0xA8, b: 0xD4),
                warn: BiomeRGBA8(r: 0xFB, g: 0xBF, b: 0x24),
                err: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71),
                idle: BiomeRGBA8(r: 0x9E, g: 0x76, b: 0x84),
                glow: BiomeRGBA8(r: 0xF4, g: 0x72, b: 0xB6, a: 133),
                borderPx: 2.0,
                isLight: false
            )
        ),
        BiomeDescriptor(
            id: "space",
            name: "Space",
            shortLabel: "Space",
            tag: "PCB + LEDS",
            chromeStyle: .pixel,
            showHabitat: true,
            palette: BiomePaletteTokens(
                bg: BiomeRGBA8(r: 0x07, g: 0x0B, b: 0x14),
                surface: BiomeRGBA8(r: 0x0E, g: 0x17, b: 0x26),
                panel: BiomeRGBA8(r: 0x0E, g: 0x17, b: 0x26),
                panel2: BiomeRGBA8(r: 0x16, g: 0x22, b: 0x38),
                chrome: BiomeRGBA8(r: 0x16, g: 0x22, b: 0x38),
                termBg: BiomeRGBA8(r: 0x06, g: 0x0A, b: 0x12),
                border: BiomeRGBA8(r: 0x2A, g: 0x43, b: 0x65),
                borderHi: BiomeRGBA8(r: 0x38, g: 0xBD, b: 0xF8),
                text: BiomeRGBA8(r: 0xE2, g: 0xF1, b: 0xFF),
                muted: BiomeRGBA8(r: 0x84, g: 0xA5, b: 0xC7),
                accent: BiomeRGBA8(r: 0x38, g: 0xBD, b: 0xF8),
                accent2: BiomeRGBA8(r: 0xF5, g: 0x9E, b: 0x0B),
                ok: BiomeRGBA8(r: 0x22, g: 0xD3, b: 0xEE),
                warn: BiomeRGBA8(r: 0xFB, g: 0xBF, b: 0x24),
                err: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71),
                idle: BiomeRGBA8(r: 0x64, g: 0x74, b: 0x8B),
                glow: BiomeRGBA8(r: 0x38, g: 0xBD, b: 0xF8, a: 133),
                borderPx: 2.0,
                isLight: false
            )
        ),
    ]

    public static let canonicalAll: [BiomeDescriptor] = canonicalMinimal + canonicalPixel
    public static let canonicalMinimalIDs: [String] = canonicalMinimal.map(\.id)
    public static let canonicalPixelIDs: [String] = canonicalPixel.map(\.id)
    public static let canonicalIDs: [String] = canonicalAll.map(\.id)
    public static let canonicalMinimalIDSet: Set<String> = Set(canonicalMinimalIDs)
    public static let canonicalPixelIDSet: Set<String> = Set(canonicalPixelIDs)
    public static let canonicalIDSet: Set<String> = Set(canonicalIDs)

    /// Immutable built-in canonical catalog (all shipped minimal + pixel packs).
    public static let shared = BiomeCatalog(customDescriptors: [])

    public let descriptors: [BiomeDescriptor]
    private let byID: [String: BiomeDescriptor]

    public init(customDescriptors: [BiomeDescriptor] = []) {
        var mergedByID: [String: BiomeDescriptor] = [:]
        var ordered: [BiomeDescriptor] = []

        for desc in Self.canonicalAll {
            mergedByID[desc.id] = desc
            ordered.append(desc)
        }

        var extraMinimal: [BiomeDescriptor] = []
        var extraPixel: [BiomeDescriptor] = []
        for custom in customDescriptors {
            let key = custom.id.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            guard Self.isValidBiomeSlug(key) else { continue }
            if let existingIdx = ordered.firstIndex(where: { $0.id == key }) {
                ordered[existingIdx] = custom
                mergedByID[key] = custom
            } else if mergedByID[key] == nil {
                mergedByID[key] = custom
                if custom.isMinimal {
                    extraMinimal.append(custom)
                } else {
                    extraPixel.append(custom)
                }
            }
        }
        extraMinimal.sort { $0.id < $1.id }
        extraPixel.sort { $0.id < $1.id }

        let minimalPart = ordered.filter(\.isMinimal) + extraMinimal
        let pixelPart = ordered.filter(\.isPixel) + extraPixel
        self.descriptors = minimalPart + pixelPart
        self.byID = mergedByID
    }

    public var minimalDescriptors: [BiomeDescriptor] { descriptors.filter(\.isMinimal) }
    public var pixelDescriptors: [BiomeDescriptor] { descriptors.filter(\.isPixel) }
    public var minimalIDs: [String] { minimalDescriptors.map(\.id) }
    public var pixelIDs: [String] { pixelDescriptors.map(\.id) }
    public var allIDs: [String] { descriptors.map(\.id) }

    /// Validates a biome slug strictly against `^[a-z0-9][a-z0-9_-]{1,31}$`.
    public static func isValidBiomeSlug(_ raw: String) -> Bool {
        let scalars = Array(raw.unicodeScalars)
        guard scalars.count >= 2, scalars.count <= 32 else { return false }
        let first = scalars[0]
        guard ("a"..."z").contains(first) || ("0"..."9").contains(first) else { return false }
        return scalars.allSatisfy {
            ("a"..."z").contains($0) || ("0"..."9").contains($0) || $0 == "_" || $0 == "-"
        }
    }

    /// Maps ergonomic aliases (e.g. `"hc"`, `"default"`, `"temple"`) to canonical biome IDs.
    public static func resolveAlias(_ raw: String?) -> String? {
        guard let raw else { return nil }
        let normalized = raw
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
            .replacingOccurrences(of: "_", with: "-")
        if canonicalIDSet.contains(normalized) {
            return normalized
        }
        switch normalized {
        case "default", "slate", "slate-enterprise": return "slate-dark"
        case "paper", "light": return "paper-light"
        case "nord", "arctic": return "nord-clean"
        case "hc": return "high-contrast"
        case "temple", "desert": return "ancient-temple"
        case "studio": return "cozy-studio"
        case "underwater", "ocean", "sea", "reef": return "deep-ocean"
        case "cherry-blossom", "sakura": return "sakura-shrine"
        case "cyberpunk", "retro-arcade", "arcade", "neon", "synthwave": return "cyber-arcade"
        case "forest": return "enchanted-forest"
        case "july-4", "4th-of-july", "july4": return "fourth-of-july"
        case "xmas": return "christmas"
        case "spooky": return "halloween"
        default: return nil
        }
    }

    /// Exact normalized lookup against canonical + loaded custom biome packs.
    public func descriptor(for rawID: String?) -> BiomeDescriptor? {
        guard let rawID else { return nil }
        let normalized = rawID.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !normalized.isEmpty else { return nil }
        return byID[normalized]
    }

    /// Resolves `rawID` (custom packs first, then canonical packs, then optional aliases,
    /// falling back to `slate-dark`).
    public func resolve(_ rawID: String?, allowAliases: Bool = false) -> BiomeDescriptor {
        if let direct = descriptor(for: rawID) {
            return direct
        }
        if allowAliases, let aliased = Self.resolveAlias(rawID), let found = byID[aliased] {
            return found
        }
        return byID[Self.defaultBiomeID] ?? Self.canonicalMinimal[0]
    }

    public func contains(_ rawID: String) -> Bool {
        descriptor(for: rawID) != nil
    }

    public func isMinimal(_ rawID: String) -> Bool {
        descriptor(for: rawID)?.isMinimal ?? false
    }

    public func isPixel(_ rawID: String) -> Bool {
        descriptor(for: rawID)?.isPixel ?? false
    }

    public func displayName(for rawID: String) -> String {
        descriptor(for: rawID)?.name ?? rawID
    }

    public func skinSlug(for rawID: String) -> String {
        (descriptor(for: rawID)?.chromeStyle ?? .minimal).speakSkinSlug
    }

    /// Resolves `$OWO_HOME` or `~/.owo` without hardcoding machine-specific paths.
    public static func defaultOwoHome(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        if let raw = environment["OWO_HOME"]?.trimmingCharacters(in: .whitespacesAndNewlines),
           !raw.isEmpty
        {
            return URL(fileURLWithPath: raw, isDirectory: true)
        }
        return FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".owo", isDirectory: true)
    }

    /// Loads canonical shipped biomes plus validated custom user biome packs from
    /// `<owoHome>/packs/biomes/*/biome.json` and `<owoHome>/buddy/products/mux/*/biome.json`.
    public static func load(
        owoHome: URL? = nil,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> BiomeCatalog {
        let home = owoHome ?? defaultOwoHome(environment: environment)
        let scanRoots = [
            home.appendingPathComponent("buddy/products/mux", isDirectory: true),
            home.appendingPathComponent("packs/biomes", isDirectory: true),
        ]
        var custom: [BiomeDescriptor] = []
        let fm = FileManager.default
        for root in scanRoots {
            guard (try? SafePathPolicy.refuseSymlinksOnAncestors(root.path)) != nil else {
                continue
            }
            var isDir: ObjCBool = false
            guard fm.fileExists(atPath: root.path, isDirectory: &isDir), isDir.boolValue else {
                continue
            }
            guard let children = try? fm.contentsOfDirectory(
                at: root,
                includingPropertiesForKeys: [.isDirectoryKey, .isSymbolicLinkKey],
                options: [.skipsHiddenFiles]
            ) else {
                continue
            }
            for dir in children.sorted(by: { $0.lastPathComponent < $1.lastPathComponent }) {
                if let desc = loadCustomBiomePack(at: dir), !Self.canonicalIDSet.contains(desc.id) {
                    custom.append(desc)
                }
            }
        }
        return BiomeCatalog(customDescriptors: custom)
    }

    /// Fail-closed loader for a single `<dir>/biome.json` pack (`O_NOFOLLOW`, zero symlinks,
    /// strict color grammar, WCAG AA `>= 4.5:1` contrast, and schema check).
    public static func loadCustomBiomePack(at directory: URL) -> BiomeDescriptor? {
        guard (try? SafePathPolicy.refuseSymlinksOnAncestors(directory.path)) != nil else {
            return nil
        }
        let manifestURL = directory.appendingPathComponent("biome.json", isDirectory: false)
        guard (try? SafePathPolicy.refuseSymlinksOnAncestors(manifestURL.path)) != nil else {
            return nil
        }
        let fd = Darwin.open(manifestURL.path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC)
        guard fd >= 0 else { return nil }
        defer { Darwin.close(fd) }

        var st = Darwin.stat()
        guard Darwin.fstat(fd, &st) == 0,
              (st.st_mode & S_IFMT) == S_IFREG,
              st.st_size > 0,
              st.st_size <= maxManifestBytes
        else {
            return nil
        }

        var data = Data(count: Int(st.st_size))
        let readCount = data.withUnsafeMutableBytes { buf -> Int in
            guard let base = buf.baseAddress else { return -1 }
            var total = 0
            while total < buf.count {
                let n = Darwin.read(fd, base.advanced(by: total), buf.count - total)
                if n < 0 {
                    if errno == EINTR { continue }
                    return -1
                }
                if n == 0 { break }
                total += n
            }
            return total
        }
        guard readCount == Int(st.st_size) else { return nil }
        return parseBiomeManifestData(data)
    }

    /// Parses and validates a `owo.biome-pack.v1/v2` JSON payload into a `BiomeDescriptor`.
    public static func parseBiomeManifestData(_ data: Data) -> BiomeDescriptor? {
        guard !data.isEmpty, data.count <= maxManifestBytes else { return nil }
        guard let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else {
            return nil
        }
        guard let schema = obj["schema"] as? String,
              schema == "owo.biome-pack.v1" || schema == "owo.biome-pack.v2",
              let rawID = obj["id"] as? String,
              isValidBiomeSlug(rawID),
              let name = obj["name"] as? String,
              !name.isEmpty, name.count <= 48,
              let mode = obj["mode"] as? String,
              mode == "boring" || mode == "pixel",
              let pal = obj["palette"] as? [String: Any]
        else {
            return nil
        }

        let chromeStyle: BiomeChromeStyle
        if let rawChrome = obj["chrome_style"] as? String {
            guard let parsed = BiomeChromeStyle(rawValue: rawChrome) else { return nil }
            if (mode == "boring" && parsed != .minimal) || (mode == "pixel" && parsed != .pixel) {
                return nil
            }
            chromeStyle = parsed
        } else {
            chromeStyle = mode == "boring" ? .minimal : .pixel
        }

        let showHabitat: Bool
        if let explicitShow = obj["show_habitat"] as? Bool {
            showHabitat = explicitShow
        } else {
            showHabitat = chromeStyle == .pixel
        }

        func reqColor(_ key: String) -> BiomeRGBA8? {
            guard let s = pal[key] as? String else { return nil }
            return BiomeRGBA8.parse(s)
        }
        func optColor(_ key: String, fallback: BiomeRGBA8) -> BiomeRGBA8? {
            guard let raw = pal[key] else { return fallback }
            guard let s = raw as? String else { return nil }
            return BiomeRGBA8.parse(s)
        }

        guard let bg = reqColor("bg"),
              let surface = reqColor("surface"),
              let panel = optColor("panel", fallback: surface),
              let chrome = reqColor("chrome"),
              let panel2 = optColor("panel2", fallback: chrome),
              let termBg = optColor("term_bg", fallback: bg),
              let border = reqColor("border"),
              let accent = reqColor("accent"),
              let borderHi = optColor("border_hi", fallback: accent),
              let text = reqColor("text"),
              let muted = reqColor("muted"),
              let accent2 = optColor("accent2", fallback: accent),
              let ok = optColor("ok", fallback: BiomeRGBA8(r: 0x34, g: 0xD3, b: 0x99)),
              let warn = optColor("warn", fallback: BiomeRGBA8(r: 0xF5, g: 0x9E, b: 0x0B)),
              let err = optColor("err", fallback: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71)),
              let idle = optColor("idle", fallback: muted),
              let glow = reqColor("glow")
        else {
            return nil
        }

        // WCAG AA (>= 4.5:1) fail-closed check matching owo-packs.
        let black = BiomeRGBA8(r: 0, g: 0, b: 0)
        let white = BiomeRGBA8(r: 255, g: 255, b: 255)
        let underlays = bg.a < 255 ? [black, white] : [black]
        for underlay in underlays {
            let effBg = bg.composited(over: underlay)
            let layers = [
                effBg,
                surface.composited(over: effBg),
                panel.composited(over: effBg),
                chrome.composited(over: effBg),
            ]
            for layer in layers where text.wcagContrast(with: layer) < minWcagAAContrast {
                return nil
            }
        }

        var borderPx: Double = chromeStyle == .pixel ? 2.0 : 1.0
        if let frameStyle = obj["frame_style"] as? [String: Any],
           let bwNum = frameStyle["border_width"] as? NSNumber
        {
            let bw = bwNum.intValue
            guard bw >= 1, bw <= 4 else { return nil }
            borderPx = Double(bw)
        }

        let shortLabel = (obj["short_label"] as? String).flatMap { $0.isEmpty ? nil : $0 } ?? name
        let tag: String
        if let explicitTag = obj["tag"] as? String, !explicitTag.isEmpty {
            tag = explicitTag
        } else if let fx = obj["backdrop_fx"] as? [String: Any],
                  let preset = fx["preset"] as? String, !preset.isEmpty
        {
            tag = preset.uppercased()
        } else {
            tag = chromeStyle == .pixel ? "CUSTOM BIOME" : "CUSTOM MINIMAL"
        }

        return BiomeDescriptor(
            id: rawID,
            name: name,
            shortLabel: shortLabel,
            tag: tag,
            chromeStyle: chromeStyle,
            showHabitat: showHabitat,
            palette: BiomePaletteTokens(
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
                glow: glow,
                borderPx: borderPx,
                isLight: bg.isLight
            )
        )
    }
}
