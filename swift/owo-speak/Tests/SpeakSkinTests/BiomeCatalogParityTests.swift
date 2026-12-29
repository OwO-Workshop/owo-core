import Foundation
import OwoKit
import OwoSpeakCore
import SpeakSkin
import XCTest

final class BiomeCatalogParityTests: XCTestCase {
    private func makeTempDir(_ prefix: String) throws -> URL {
        let dir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    func testAllCanonicalBiomesIncludingHighContrastMatchOwoKitCatalog() throws {
        XCTAssertEqual(SpeakRuntimeConfig.canonicalBiomes, BiomeCatalog.canonicalIDs)
        XCTAssertEqual(SpeakRuntimeConfig.canonicalMinimalBiomes, BiomeCatalog.canonicalMinimalIDs)
        XCTAssertTrue(SpeakRuntimeConfig.supportedMinimalBiomes.contains("high-contrast"))

        let hcDesc = try XCTUnwrap(BiomeCatalog.shared.descriptor(for: "high-contrast"))
        let hcTokens = SpeakThemeTokens.boring(.highContrast)
        XCTAssertEqual(hcTokens.bg, RGBA8Color(hcDesc.palette.bg))
        XCTAssertEqual(hcTokens.panel, RGBA8Color(hcDesc.palette.panel))
        XCTAssertEqual(hcTokens.accent, RGBA8Color(hcDesc.palette.accent))
        XCTAssertEqual(hcTokens.text, RGBA8Color(hcDesc.palette.text))

        let registry = SpeakSkinRegistry(initialBiome: "high-contrast")
        XCTAssertEqual(registry.currentDisplayBiome, "high-contrast")
        XCTAssertEqual(registry.currentPalette, .highContrast)
        XCTAssertEqual(registry.currentSkin.themeTokens, hcTokens)
        XCTAssertEqual(SpeakRuntimeConfig.displayName(forBiome: "high-contrast"), "High Contrast")
    }

    func testCustomUserBiomePackResolvesWithoutFallbackAndPreservesStrictLayoutInvariant() throws {
        let tmp = try makeTempDir("owo-speak-custom-biome")
        defer { try? FileManager.default.removeItem(at: tmp) }

        let sunsetDir = tmp.appendingPathComponent("packs/biomes/custom-sunset", isDirectory: true)
        try FileManager.default.createDirectory(at: sunsetDir, withIntermediateDirectories: true)
        try """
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
        """.write(to: sunsetDir.appendingPathComponent("biome.json"), atomically: true, encoding: .utf8)

        let catalog = BiomeCatalog.load(owoHome: tmp)
        XCTAssertTrue(SpeakRuntimeConfig.isSupportedBiome("custom-sunset", catalog: catalog))
        XCTAssertTrue(SpeakRuntimeConfig.isPixelBiome("custom-sunset", catalog: catalog))
        XCTAssertEqual(SpeakRuntimeConfig.displayName(forBiome: "custom-sunset", catalog: catalog), "Custom Sunset")
        XCTAssertEqual(SpeakRuntimeConfig.skinSlug(forBiome: "custom-sunset", catalog: catalog), "pixel-biome")

        let customTokens = SpeakThemeTokens.resolve(biome: "custom-sunset", catalog: catalog)
        XCTAssertEqual(customTokens.bg, RGBA8Color(r: 28, g: 16, b: 36))
        XCTAssertEqual(customTokens.panel, RGBA8Color(r: 42, g: 24, b: 54))
        XCTAssertEqual(customTokens.accent, RGBA8Color(r: 0xFB, g: 0x71, b: 0x85))
        XCTAssertEqual(customTokens.text, RGBA8Color(r: 0xFF, g: 0xF1, b: 0xF2))

        // Render offscreen PNGs for slate-dark vs custom-sunset and verify distinct RGB pixels
        // with strictly identical LayoutRect hit-targets (Strict Layout Invariant).
        let slateSkin = NativeMinimalSkin(palette: .slateDark)
        let sunsetDesc = try XCTUnwrap(catalog.descriptor(for: "custom-sunset"))
        let sunsetSkin = PixelBiomeSkin(biome: .ancientTemple, customDescriptor: sunsetDesc)
        XCTAssertEqual(sunsetSkin.themeTokens, customTokens)

        let slateCap = try SpeakOffscreenRenderer.renderPNGBytes(skin: slateSkin, state: .idle, scale: 1.0, phaseMs: 0)
        let sunsetCap = try SpeakOffscreenRenderer.renderPNGBytes(skin: sunsetSkin, state: .idle, scale: 1.0, phaseMs: 0)
        XCTAssertNotEqual(slateCap.pngData, sunsetCap.pngData, "custom-sunset capture must differ from slate-dark fallback")
        XCTAssertEqual(slateCap.layout.allRects, sunsetCap.layout.allRects)

        // Updating display.biome with the custom catalog succeeds while unknown slugs still fail closed.
        let updated = try SpeakRuntimeConfig.defaultConfig.updatingDisplayBiome("custom-sunset", catalog: catalog)
        XCTAssertEqual(updated.displayBiome, "custom-sunset")
        XCTAssertThrowsError(try SpeakRuntimeConfig.defaultConfig.updatingDisplayBiome("volcano-lair", catalog: catalog))
    }
}
