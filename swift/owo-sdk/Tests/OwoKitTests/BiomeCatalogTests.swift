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
        XCTAssertEqual(BiomeCatalog.canonicalMinimalIDs, [
            "slate-dark", "graphite", "paper-light", "nord-clean", "high-contrast",
        ])
        XCTAssertEqual(BiomeCatalog.canonicalPixelIDs.count, 10)
        XCTAssertEqual(BiomeCatalog.canonicalAll.count, 15)

        let hc = try XCTUnwrap(BiomeCatalog.shared.descriptor(for: "high-contrast"))
        XCTAssertEqual(hc.chromeStyle, .minimal)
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
}
