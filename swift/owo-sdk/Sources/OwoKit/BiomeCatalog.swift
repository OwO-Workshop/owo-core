import CoreFoundation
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

/// Visual chrome mode for a biome pack (`minimal` clean studio vs `pixel` habitat chrome).
public enum BiomeChromeStyle: String, Sendable, Equatable, Hashable, Codable {
    case minimal
    case pixel

    public var usesPixelChrome: Bool { self == .pixel }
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
/// fail-closed, mtime-cached discovery of custom user packs under `$OWO_HOME/packs/biomes/` and
/// `$OWO_HOME/buddy/products/mux/` (depth 2, matching Rust `owo-mux` and `owo-buddyd`).
public struct BiomeCatalog: Sendable, Equatable {
    public static let defaultBiomeID = "slate-dark"
    public static let fallbackOk = BiomeRGBA8(r: 0x34, g: 0xD3, b: 0x99)
    public static let fallbackWarn = BiomeRGBA8(r: 0xF5, g: 0x9E, b: 0x0B)
    public static let fallbackErr = BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71)
    private static let maxManifestBytes = 512 * 1024
    private static let minWcagContrast = 4.5
    private static let forbiddenURLSchemes = [
        "http://", "https://", "ftp://", "ws://", "wss://", "file://", "data:", "javascript:",
    ]
    private static let diskCache = BiomeCatalogCache()

    public static let canonicalAll: [BiomeDescriptor] = canonicalMinimal + canonicalPixel
    public static let canonicalMinimalIDs: [String] = canonicalMinimal.map(\.id)
    public static let canonicalPixelIDs: [String] = canonicalPixel.map(\.id)
    public static let canonicalIDs: [String] = canonicalAll.map(\.id)
    public static let canonicalMinimalIDSet: Set<String> = Set(canonicalMinimalIDs)
    public static let canonicalPixelIDSet: Set<String> = Set(canonicalPixelIDs)
    public static let canonicalIDSet: Set<String> = Set(canonicalIDs)

    private static let canonicalByID: [String: BiomeDescriptor] = Dictionary(
        uniqueKeysWithValues: canonicalAll.map { ($0.id, $0) }
    )

    /// Compiled-in canonical catalog (zero disk I/O).
    public static let shared = BiomeCatalog(customDescriptors: [])

    /// Fast O(1) zero-disk-I/O lookup for canonical shipped biomes.
    public static func canonicalDescriptor(for rawID: String?) -> BiomeDescriptor? {
        guard let rawID else { return nil }
        let key = rawID.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return canonicalByID[key]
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

    public let allDescriptors: [BiomeDescriptor]
    private let byID: [String: BiomeDescriptor]

    public init(customDescriptors: [BiomeDescriptor] = []) {
        var mergedByID: [String: BiomeDescriptor] = Dictionary(
            uniqueKeysWithValues: Self.canonicalAll.map { ($0.id, $0) }
        )
        var customOrder: [String] = []
        for custom in customDescriptors {
            let key = custom.id.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            guard !key.isEmpty, Self.isValidBiomeSlug(key), !Self.canonicalIDSet.contains(key) else {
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
                    showHabitat: custom.showHabitat,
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
    }

    public var minimalIDs: [String] { allDescriptors.filter(\.isMinimal).map(\.id) }
    public var allIDs: [String] { allDescriptors.map(\.id) }

    public func descriptor(for rawID: String?) -> BiomeDescriptor? {
        guard let rawID else { return nil }
        let key = rawID.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return byID[key]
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
        if allowAliases {
            return resolve(canonicalizeOrAlias(rawID), allowAliases: false)
        }
        if let found = descriptor(for: rawID) {
            return found
        }
        return byID[Self.defaultBiomeID] ?? Self.canonicalMinimal[0]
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

    /// Resolves canonical biome slugs or ergonomic user/CLI aliases; returns `nil` on unknown IDs.
    public static func resolveAlias(_ raw: String?) -> String? {
        guard let raw else { return nil }
        let cleaned = raw
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
            .replacingOccurrences(of: "_", with: "-")
            .replacingOccurrences(of: " ", with: "-")
        guard !cleaned.isEmpty else { return nil }
        if canonicalIDSet.contains(cleaned) {
            return cleaned
        }
        switch cleaned {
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
        if byID[cleaned] != nil {
            return cleaned
        }
        return Self.resolveAlias(cleaned) ?? Self.defaultBiomeID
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

        let fingerprint = computeScanFingerprint(roots: [muxRoot, muxBiomesRoot, packsBiomesRoot])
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
                // Canonical IDs stay compiled-in authoritative; skip before touching `biome.json`.
                if canonicalIDSet.contains(dirName) || dirName == "biomes" {
                    continue
                }
                guard isValidBiomeSlug(dirName), isSafeRealDirectory(dir) else { continue }
                if let desc = loadCustomBiomePack(at: dir) {
                    custom.append(desc)
                }
            }
        }

        let catalog = BiomeCatalog(customDescriptors: custom)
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
              let mode = root["mode"] as? String,
              mode == "boring" || mode == "pixel",
              let palette = root["palette"] as? [String: Any]
        else {
            return nil
        }
        if let expectedDirectoryName, id != expectedDirectoryName {
            return nil
        }

        let chromeStyle: BiomeChromeStyle
        if let rawChromeVal = root["chrome_style"] {
            guard let rawChrome = rawChromeVal as? String,
                  let parsed = BiomeChromeStyle(rawValue: rawChrome)
            else {
                return nil
            }
            chromeStyle = parsed
        } else {
            chromeStyle = (mode == "boring") ? .minimal : .pixel
        }

        let showHabitat: Bool
        if let rawHabVal = root["show_habitat"] {
            guard let b = exactJSONBool(rawHabVal) else { return nil }
            showHabitat = b
        } else {
            showHabitat = (chromeStyle == .pixel)
        }

        func parseReq(_ key: String) -> BiomeRGBA8? {
            guard let raw = palette[key] as? String else { return nil }
            return BiomeRGBA8.parse(raw)
        }
        func parseOpt(_ key: String, fallback: BiomeRGBA8) -> BiomeRGBA8? {
            guard let val = palette[key], !(val is NSNull) else { return fallback }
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

        guard text.wcagContrast(with: bg) >= minWcagContrast,
              text.wcagContrast(with: surface) >= minWcagContrast,
              text.wcagContrast(with: panel) >= minWcagContrast
        else {
            return nil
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
            tag = isPixel ? "CUSTOM BIOME" : "CUSTOM MINIMAL"
        }

        return BiomeDescriptor(
            id: id,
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
                swatch: accent,
                glow: glow,
                borderPx: borderPx,
                isLight: bg.isLight
            )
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
