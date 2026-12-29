import Foundation
import OwoKit
import XCTest

final class BiomeCatalogTests: XCTestCase {
    private func repoRoot() -> URL {
        // swift/owo-sdk/Tests/OwoKitTests/BiomeCatalogTests.swift -> repo root (4 parents up)
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
    }

    private func makeTempDir(_ prefix: String) throws -> URL {
        let dir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    func testGeneratedCatalogMatchesAllShippedManifestsWithZeroDrift() throws {
        let biomesDir = repoRoot().appendingPathComponent("spec/packs/biomes", isDirectory: true)
        let entries = try FileManager.default.contentsOfDirectory(
            at: biomesDir,
            includingPropertiesForKeys: [.isDirectoryKey],
            options: [.skipsHiddenFiles]
        )

        var diskIDs: [String] = []
        for dir in entries.sorted(by: { $0.lastPathComponent < $1.lastPathComponent }) {
            let dirName = dir.lastPathComponent
            if dirName == "starter-temple" { continue }
            let manifestURL = dir.appendingPathComponent("biome.json")
            guard FileManager.default.fileExists(atPath: manifestURL.path) else { continue }
            let parsed = try XCTUnwrap(
                BiomeCatalog.loadCustomBiomePack(at: dir),
                "failed to parse canonical manifest at \(manifestURL.path)"
            )
            let generated = try XCTUnwrap(
                BiomeCatalog.shared.descriptor(for: dirName),
                "BiomeCatalog missing shipped biome '\(dirName)' — run `python3 -B scripts/gen_biome_catalog.py`"
            )
            XCTAssertEqual(
                generated,
                parsed,
                "OwoKit.BiomeCatalog drifted from spec/packs/biomes/\(dirName)/biome.json — run `python3 -B scripts/gen_biome_catalog.py`"
            )
            diskIDs.append(dirName)
        }

        XCTAssertEqual(Set(BiomeCatalog.canonicalIDs), Set(diskIDs))
        XCTAssertEqual(BiomeCatalog.canonicalMinimalIDs, ["minimal"])
        XCTAssertEqual(BiomeCatalog.canonicalColorSchemeIDs, [
            "slate-dark", "graphite", "paper-light", "nord-clean", "high-contrast",
        ])
        XCTAssertEqual(BiomeCatalog.canonicalPixelIDs.count, 10)
        XCTAssertEqual(BiomeCatalog.canonicalAll.count, 11)

        let hc = try XCTUnwrap(BiomeCatalog.shared.descriptor(for: "high-contrast"))
        XCTAssertEqual(hc.id, "minimal")
        XCTAssertEqual(hc.colorScheme, "high-contrast")
        XCTAssertEqual(hc.chromeStyle, .minimal)
        XCTAssertEqual(hc.slotMode, .metrics)
        XCTAssertFalse(hc.showHabitat)
        XCTAssertEqual(hc.palette.bg, BiomeRGBA8(r: 0, g: 0, b: 0))
        XCTAssertEqual(hc.palette.text, BiomeRGBA8(r: 255, g: 255, b: 255))
        XCTAssertEqual(hc.palette.accent, BiomeRGBA8(r: 0xFF, g: 0xD6, b: 0x0A))
        XCTAssertGreaterThanOrEqual(hc.palette.text.wcagContrast(with: hc.palette.bg), 20.0)
    }

    func testColorParserSupportsHexRgbAndRgbaStrictly() {
        XCTAssertEqual(BiomeRGBA8.parse("#1a2b3c"), BiomeRGBA8(r: 0x1A, g: 0x2B, b: 0x3C, a: 255))
        XCTAssertEqual(BiomeRGBA8.parse("#ff9f1c7a"), BiomeRGBA8(r: 0xFF, g: 0x9F, b: 0x1C, a: 0x7A))
        XCTAssertEqual(BiomeRGBA8.parse("rgb(28, 16, 36)"), BiomeRGBA8(r: 28, g: 16, b: 36, a: 255))
        XCTAssertEqual(BiomeRGBA8.parse("rgba(251, 113, 133, 0.5)"), BiomeRGBA8(r: 251, g: 113, b: 133, a: 128))
        XCTAssertNil(BiomeRGBA8.parse("rgb(256, 0, 0)"))
        XCTAssertNil(BiomeRGBA8.parse("#fff"))
        XCTAssertNil(BiomeRGBA8.parse("hsl(0, 100%, 50%)"))
    }

    func testCustomDiskBiomePackLoadsAndRejectsSymlinksAndLowContrast() throws {
        let tmp = try makeTempDir("owo-kit-biome")
        defer { try? FileManager.default.removeItem(at: tmp) }

        let customDir = tmp.appendingPathComponent("packs/biomes/custom-sunset", isDirectory: true)
        try FileManager.default.createDirectory(at: customDir, withIntermediateDirectories: true)
        let customJSON = """
        {
          "schema": "owo.biome-pack.v2",
          "id": "custom-sunset",
          "name": "Custom Sunset",
          "mode": "pixel",
          "chrome_style": "pixel",
          "show_habitat": true,
          "palette": {
            "bg": "rgb(28, 16, 36)",
            "surface": "rgb(42, 24, 54)",
            "chrome": "rgb(56, 32, 72)",
            "border": "#a855f7",
            "accent": "#fb7185",
            "glow": "rgba(251, 113, 133, 0.5)",
            "text": "#fff1f2",
            "muted": "#f9a8d4"
          }
        }
        """
        try customJSON.write(to: customDir.appendingPathComponent("biome.json"), atomically: true, encoding: .utf8)

        // Low-contrast pack must fail closed (text/bg contrast < 4.5:1).
        let lowContrastDir = tmp.appendingPathComponent("packs/biomes/bad-contrast", isDirectory: true)
        try FileManager.default.createDirectory(at: lowContrastDir, withIntermediateDirectories: true)
        let lowContrastJSON = """
        {
          "schema": "owo.biome-pack.v2",
          "id": "bad-contrast",
          "name": "Bad Contrast",
          "mode": "boring",
          "palette": {
            "bg": "#111111",
            "surface": "#151515",
            "chrome": "#191919",
            "border": "#222222",
            "accent": "#555555",
            "glow": "#55555540",
            "text": "#222222",
            "muted": "#333333"
          }
        }
        """
        try lowContrastJSON.write(to: lowContrastDir.appendingPathComponent("biome.json"), atomically: true, encoding: .utf8)

        // Symlinked manifest must fail closed.
        let symDir = tmp.appendingPathComponent("packs/biomes/sym-pack", isDirectory: true)
        try FileManager.default.createDirectory(at: symDir, withIntermediateDirectories: true)
        try FileManager.default.createSymbolicLink(
            at: symDir.appendingPathComponent("biome.json"),
            withDestinationURL: customDir.appendingPathComponent("biome.json")
        )

        let catalog = BiomeCatalog.load(owoHome: tmp)
        let sunset = try XCTUnwrap(catalog.descriptor(for: "custom-sunset"))
        XCTAssertEqual(sunset.name, "Custom Sunset")
        XCTAssertEqual(sunset.chromeStyle, .pixel)
        XCTAssertTrue(sunset.showHabitat)
        XCTAssertEqual(sunset.palette.bg, BiomeRGBA8(r: 28, g: 16, b: 36))
        XCTAssertEqual(sunset.palette.panel, BiomeRGBA8(r: 42, g: 24, b: 54))
        XCTAssertEqual(sunset.palette.accent, BiomeRGBA8(r: 0xFB, g: 0x71, b: 0x85))

        XCTAssertNil(catalog.descriptor(for: "bad-contrast"), "low-contrast biome pack must be rejected")
        XCTAssertNil(catalog.descriptor(for: "sym-pack"), "symlinked biome manifest must be rejected")
    }

    func testMuxNestedScanPrecedenceAndFailClosedManifestHardening() throws {
        let tmp = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-kit-biome-precedence-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: tmp, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmp) }

        // 1. Nested `buddy/products/mux/biomes/<id>/` is discovered (matching Rust depth-2 scan).
        let muxNestedDir = tmp.appendingPathComponent("buddy/products/mux/biomes/mux-only", isDirectory: true)
        try FileManager.default.createDirectory(at: muxNestedDir, withIntermediateDirectories: true)
        try """
        {
          "schema": "owo.biome-pack.v2",
          "id": "mux-only",
          "name": "Mux Only",
          "mode": "boring",
          "chrome_style": "minimal",
          "show_habitat": false,
          "palette": {
            "bg": "#101820", "surface": "#16202a", "chrome": "#1c2834",
            "border": "#334155", "accent": "#38bdf8", "glow": "#38bdf844",
            "text": "#f8fafc", "muted": "#94a3b8"
          }
        }
        """.write(to: muxNestedDir.appendingPathComponent("biome.json"), atomically: true, encoding: .utf8)

        // 2. Duplicate custom slug: `packs/biomes/` overrides `buddy/products/mux/` (matching Rust).
        let muxDupDir = tmp.appendingPathComponent("buddy/products/mux/biomes/dup-pack", isDirectory: true)
        try FileManager.default.createDirectory(at: muxDupDir, withIntermediateDirectories: true)
        try """
        {
          "schema": "owo.biome-pack.v2",
          "id": "dup-pack",
          "name": "From Mux",
          "mode": "boring",
          "palette": {
            "bg": "#111111", "surface": "#181818", "chrome": "#202020",
            "border": "#333333", "accent": "#ef4444", "glow": "#ef444444",
            "text": "#ffffff", "muted": "#aaaaaa"
          }
        }
        """.write(to: muxDupDir.appendingPathComponent("biome.json"), atomically: true, encoding: .utf8)

        let packsDupDir = tmp.appendingPathComponent("packs/biomes/dup-pack", isDirectory: true)
        try FileManager.default.createDirectory(at: packsDupDir, withIntermediateDirectories: true)
        try """
        {
          "schema": "owo.biome-pack.v2",
          "id": "dup-pack",
          "name": "From Packs Override",
          "mode": "boring",
          "palette": {
            "bg": "#0a1622", "surface": "#102030", "chrome": "#162a3e",
            "border": "#2a4a68", "accent": "#22c55e", "glow": "#22c55e44",
            "text": "#f8fafc", "muted": "#94a3b8"
          }
        }
        """.write(to: packsDupDir.appendingPathComponent("biome.json"), atomically: true, encoding: .utf8)

        let catalog = BiomeCatalog.load(owoHome: tmp)
        XCTAssertEqual(catalog.descriptor(for: "mux-only")?.name, "Mux Only")
        let dup = try XCTUnwrap(catalog.descriptor(for: "dup-pack"))
        XCTAssertEqual(dup.name, "From Packs Override")
        XCTAssertEqual(dup.palette.accent, BiomeRGBA8(r: 0x22, g: 0xC5, b: 0x5E))

        // 3. Fail-closed manifest hardening: remote URLs, CFBoolean/fractional border_width, non-bool show_habitat.
        let baseValid = """
        {
          "schema": "owo.biome-pack.v2",
          "id": "hardened-test",
          "name": "Hardened",
          "mode": "pixel",
          "palette": {
            "bg": "#101018", "surface": "#181824", "chrome": "#202030",
            "border": "#404060", "accent": "#f59e0b", "glow": "#f59e0b44",
            "text": "#ffffff", "muted": "#aaaaaa"
          }
        }
        """
        XCTAssertNotNil(BiomeCatalog.parseBiomeManifestData(Data(baseValid.utf8), expectedDirectoryName: "hardened-test"))

        let badURL = baseValid.replacingOccurrences(of: "\"Hardened\"", with: "\"https://evil.example/x\"")
        XCTAssertNil(BiomeCatalog.parseBiomeManifestData(Data(badURL.utf8), expectedDirectoryName: "hardened-test"))

        let badBoolWidth = baseValid.replacingOccurrences(
            of: "\"mode\": \"pixel\",",
            with: "\"mode\": \"pixel\", \"frame_style\": {\"border_width\": true},"
        )
        XCTAssertNil(BiomeCatalog.parseBiomeManifestData(Data(badBoolWidth.utf8), expectedDirectoryName: "hardened-test"))

        let badFloatWidth = baseValid.replacingOccurrences(
            of: "\"mode\": \"pixel\",",
            with: "\"mode\": \"pixel\", \"frame_style\": {\"border_width\": 1.9},"
        )
        XCTAssertNil(BiomeCatalog.parseBiomeManifestData(Data(badFloatWidth.utf8), expectedDirectoryName: "hardened-test"))

        let badIntHabitat = baseValid.replacingOccurrences(
            of: "\"mode\": \"pixel\",",
            with: "\"mode\": \"pixel\", \"show_habitat\": 1,"
        )
        XCTAssertNil(BiomeCatalog.parseBiomeManifestData(Data(badIntHabitat.utf8), expectedDirectoryName: "hardened-test"))
    }

    func testBiome1ColorSchemesCustomPaletteWCAGAndDiskGlobalPalettes() throws {
        // 1. Biome #1 preset selection (`minimal` + `paper-light`).
        let paper = BiomeCatalog.shared.resolve(biome: "minimal", colorScheme: "paper-light")
        XCTAssertEqual(paper.id, "minimal")
        XCTAssertEqual(paper.colorScheme, "paper-light")
        XCTAssertEqual(paper.slotMode, .metrics)
        XCTAssertTrue(paper.palette.isLight)

        // 2. Valid custom WCAG AA palette resolves on Biome #1.
        let validCustom: [String: Any] = [
            "bg": "#0b1020",
            "surface": "#12182b",
            "chrome": "#182038",
            "term_bg": "#080c18",
            "border": "#2a3556",
            "text": "#f1f5f9",
            "muted": "#94a3b8",
            "accent": "#38bdf8",
            "accent2": "#a78bfa",
        ]
        let resolvedCustom = BiomeCatalog.shared.resolve(
            biome: "minimal",
            colorScheme: "custom",
            customPalette: validCustom
        )
        XCTAssertEqual(resolvedCustom.id, "minimal")
        XCTAssertEqual(resolvedCustom.colorScheme, "custom")
        XCTAssertEqual(resolvedCustom.palette.bg, BiomeRGBA8(r: 0x0B, g: 0x10, b: 0x20))
        XCTAssertEqual(resolvedCustom.palette.accent, BiomeRGBA8(r: 0x38, g: 0xBD, b: 0xF8))

        // 3. Low-contrast custom palette fails closed (validateCustomPalette == nil; resolve falls back to slate-dark).
        let badCustom: [String: Any] = [
            "bg": "#111111",
            "surface": "#151515",
            "chrome": "#191919",
            "border": "#222222",
            "text": "#222222",
            "muted": "#333333",
            "accent": "#555555",
        ]
        XCTAssertNil(BiomeCatalog.validateCustomPalette(badCustom))
        let fallback = BiomeCatalog.shared.resolve(
            biome: "minimal",
            colorScheme: "custom",
            customPalette: badCustom
        )
        XCTAssertEqual(fallback.colorScheme, "slate-dark")

        // 4. User custom schemes in `$OWO_HOME/global/palettes/*.json` load valid schemes and reject bad contrast.
        let tmp = try makeTempDir("owo-kit-global-palettes")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let palDir = tmp.appendingPathComponent("global/palettes", isDirectory: true)
        try FileManager.default.createDirectory(at: palDir, withIntermediateDirectories: true)
        try """
        {"id":"ocean-mono","name":"Ocean Mono","bg":"#08121e","surface":"#0f1d2e","chrome":"#162940","border":"#284466","text":"#eef6ff","muted":"#8fb3d9","accent":"#38bdf8"}
        """.write(to: palDir.appendingPathComponent("ocean-mono.json"), atomically: true, encoding: .utf8)
        try """
        {"id":"bad-scheme","name":"Bad","bg":"#111111","text":"#222222","accent":"#333333"}
        """.write(to: palDir.appendingPathComponent("bad-scheme.json"), atomically: true, encoding: .utf8)

        let diskCatalog = BiomeCatalog.load(owoHome: tmp)
        XCTAssertNotNil(diskCatalog.colorScheme(for: "ocean-mono"))
        XCTAssertNil(diskCatalog.colorScheme(for: "bad-scheme"))
        let ocean = diskCatalog.resolve(biome: "minimal", colorScheme: "ocean-mono")
        XCTAssertEqual(ocean.id, "minimal")
        XCTAssertEqual(ocean.colorScheme, "ocean-mono")
        XCTAssertEqual(ocean.palette.bg, BiomeRGBA8(r: 0x08, g: 0x12, b: 0x1E))

        // Rust/Swift WCAG & schema parity (`#596` Step 4 catches):
        // 1. Mid-luminance accent `#c06000` (4.91:1 vs #000000) MUST pass just like Rust `owo-packs`.
        let amberAccent = BiomeCatalog.validateCustomPalette([
            "bg": "#0b1020",
            "text": "#f8fafc",
            "accent": "#c06000",
        ])
        XCTAssertNotNil(amberAccent, "accent #c06000 must pass WCAG AA against #000000 matching Rust")
        // 2. Unknown key, NSNull color, mixed top-level + tokens, and reserved/canonical disk IDs fail closed.
        XCTAssertNil(BiomeCatalog.validateCustomPalette(["bg": "#0b1020", "bogus": "#ffffff"]))
        XCTAssertNil(BiomeCatalog.validateCustomPalette(["bg": NSNull(), "text": "#ffffff"]))
        XCTAssertNil(BiomeCatalog.validateCustomPalette(["bg": "#0b1020", "tokens": ["text": "#ffffff"]]))
        XCTAssertNil(BiomeCatalog.parseNamedCustomPaletteData(Data(##"{"id":"slate-dark","bg":"#0b1020","text":"#f8fafc"}"##.utf8)))
        XCTAssertNil(BiomeCatalog.parseNamedCustomPaletteData(Data(##"{"id":"custom","bg":"#0b1020","text":"#f8fafc"}"##.utf8)))
    }
}
