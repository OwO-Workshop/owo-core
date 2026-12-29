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
        XCTAssertEqual(updated.skin, "pixel-biome", "SpeakRuntimeConfig.skin must reflect injected custom catalog without disk re-scan")
        XCTAssertThrowsError(try SpeakRuntimeConfig.defaultConfig.updatingDisplayBiome("volcano-lair", catalog: catalog))

        // Custom pixel biome in CameraOverlayCompositor must render its own shortLabel badge & colors (NOT "TEMPLE").
        let sunsetCamState = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "pixel-biome",
            biome: "custom-sunset",
            palette: "slate-dark",
            elapsedSec: 12,
            reduceMotion: true
        )
        let sunsetCamPrims = CameraOverlayCompositor.overlayPrimitives(
            for: sunsetCamState,
            width: 640,
            height: 360,
            skinGuard: SpeakSkinGuard(runtimeNativeMinimalOnly: false, environment: [:]),
            catalog: catalog
        )
        let sunsetTexts = sunsetCamPrims.compactMap { prim -> String? in
            if case .text(_, _, _, _, let content, _, _, _, _, _) = prim { return content }
            return nil
        }
        XCTAssertFalse(sunsetTexts.contains("TEMPLE"), "custom pixel biome must not fall back to Ancient Temple tag")
        if SpeakSkinGuard.isCompileTimeNativeMinimalOnly {
            XCTAssertEqual(
                sunsetTexts,
                ["REC 00:12"],
                "NATIVE_MINIMAL_ONLY must clamp custom pixel biome overlay to minimal REC pill"
            )
        } else {
            XCTAssertTrue(
                sunsetTexts.contains("CUSTOM SUN"),
                "custom pixel biome must use its own uppercased label tag, got \(sunsetTexts)"
            )
        }

        // Custom minimal biome pack must render its exact custom tokens in SpeakSkinRegistry & CameraOverlayCompositor.
        let minimalDir = tmp.appendingPathComponent("packs/biomes/custom-minimal", isDirectory: true)
        try FileManager.default.createDirectory(at: minimalDir, withIntermediateDirectories: true)
        try """
        {
          "schema": "owo.biome-pack.v2",
          "id": "custom-minimal",
          "name": "Custom Minimal",
          "mode": "boring",
          "chrome_style": "minimal",
          "show_habitat": false,
          "palette": {
            "bg": "#081c15",
            "surface": "#1b4332",
            "panel": "#1b4332",
            "chrome": "#2d6a4f",
            "border": "#40916c",
            "accent": "#95d5b2",
            "glow": "#95d5b244",
            "text": "#d8f3dc",
            "muted": "#b7e4c7"
          }
        }
        """.write(to: minimalDir.appendingPathComponent("biome.json"), atomically: true, encoding: .utf8)

        let catalogWithMin = BiomeCatalog.load(owoHome: tmp)
        let minConfig = try SpeakRuntimeConfig.defaultConfig.updatingDisplayBiome("custom-minimal", catalog: catalogWithMin)
        XCTAssertEqual(minConfig.skin, "native-minimal")
        let reg = SpeakSkinRegistry(initialBiome: "slate-dark")
        reg.applyConfig(minConfig, catalog: catalogWithMin)
        XCTAssertEqual(reg.currentSkin.themeTokens.panel, RGBA8Color(r: 0x1B, g: 0x43, b: 0x32))

        let compositor = CameraOverlayCompositor(skinGuard: SpeakSkinGuard(runtimeNativeMinimalOnly: false, environment: [:]))
        let minCamState = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "native-minimal",
            biome: "custom-minimal",
            palette: "custom-minimal",
            elapsedSec: 5,
            reduceMotion: true
        )
        let slateCamState = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "native-minimal",
            biome: "slate-dark",
            palette: "slate-dark",
            elapsedSec: 5,
            reduceMotion: true
        )
        let minPrims = CameraOverlayCompositor.overlayPrimitives(for: minCamState, width: 640, height: 360, catalog: catalogWithMin)
        let slatePrims = CameraOverlayCompositor.overlayPrimitives(for: slateCamState, width: 640, height: 360, catalog: catalogWithMin)
        XCTAssertNotEqual(minPrims, slatePrims, "custom-minimal camera overlay must use its own tokens, not slate-dark")
        XCTAssertNotNil(compositor.renderOverlayCGImage(state: minCamState, width: 640, height: 360, catalog: catalogWithMin))
    }

    func testTicket596Biome1CustomColorSchemeAndWcagFailClosedEvenUnderNativeMinimalOnly() throws {
        let validCustom = SpeakRuntimeConfig.parse(fromConfigResult: [
            "config": .object([
                "display.biome": .string("minimal"),
                "display.color_scheme": .string("custom"),
                "display.custom_palette": .object([
                    "bg": .string("#0b1020"),
                    "panel": .string("#141b30"),
                    "text": .string("#f8fafc"),
                    "accent": .string("#38bdf8"),
                ]),
            ]),
        ])
        XCTAssertEqual(validCustom.displayBiome, "minimal")
        XCTAssertEqual(validCustom.displayColorScheme, "custom")

        let enforcedGuard = SpeakSkinGuard(runtimeNativeMinimalOnly: true, environment: [:])
        let reg = SpeakSkinRegistry(initialBiome: "minimal", skinGuard: enforcedGuard)
        reg.applyConfig(validCustom)
        XCTAssertEqual(reg.currentSkin.id, .nativeMinimal)
        XCTAssertEqual(reg.currentSkin.themeTokens.panel, RGBA8Color(r: 0x14, g: 0x1B, b: 0x30))
        XCTAssertEqual(reg.currentSkin.themeTokens.accent, RGBA8Color(r: 0x38, g: 0xBD, b: 0xF8))

        // Low-contrast custom palette fails closed back to canonical slate-dark.
        let lowContrast = SpeakRuntimeConfig.parse(fromConfigResult: [
            "config": .object([
                "display.biome": .string("minimal"),
                "display.color_scheme": .string("custom"),
                "display.custom_palette": .object([
                    "bg": .string("#111111"),
                    "text": .string("#222222"),
                ]),
            ]),
        ])
        reg.applyConfig(lowContrast)
        let slateTokens = SpeakSkinRegistry(initialBiome: "minimal").currentSkin.themeTokens
        XCTAssertEqual(reg.currentSkin.themeTokens.bg, slateTokens.bg)
        XCTAssertEqual(reg.currentSkin.themeTokens.text, slateTokens.text)
    }
}
