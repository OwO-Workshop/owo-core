import Foundation
import OwoCtlSwift
import OwoKit
import SpeakCameraContract
import XCTest

final class CameraOverlayStateTests: XCTestCase {
    private func makeCustomCatalog() -> BiomeCatalog {
        let baseTokens = BiomeCatalog.shared.resolve("minimal").palette
        let customPixel = BiomeDescriptor(
            id: "custom-sunset",
            name: "Custom Sunset",
            shortLabel: "Sunset",
            tag: "CUSTOM",
            chromeStyle: .pixel,
            slotMode: .habitat,
            showHabitat: true,
            palette: baseTokens
        )
        let customMinimal = BiomeDescriptor(
            id: "custom-minimal",
            name: "Custom Minimal",
            shortLabel: "Custom Min",
            tag: "CUSTOM MIN",
            chromeStyle: .minimal,
            slotMode: .metrics,
            showHabitat: false,
            palette: baseTokens
        )
        return BiomeCatalog(customDescriptors: [customPixel, customMinimal])
    }

    func testCameraOverlayStateAndCompiledValidatorRoundTripAllCanonicalAndCustomSlugs() throws {
        XCTAssertEqual(CameraOverlayState().biome, "minimal")
        XCTAssertEqual(CameraOverlayState().palette, "slate-dark")

        let allCanonicalBiomes = BiomeCatalog.canonicalMinimalIDs
            + BiomeCatalog.canonicalColorSchemeIDs
            + BiomeCatalog.canonicalPixelIDs
        XCTAssertEqual(allCanonicalBiomes.count, 16)
        XCTAssertTrue(allCanonicalBiomes.contains("minimal"))
        XCTAssertTrue(allCanonicalBiomes.contains("high-contrast"))

        let state = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "pixel-biome",
            biome: "cyber-arcade",
            palette: "nord-clean",
            elapsedSec: 3_725,
            reduceMotion: true
        )
        if SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly {
            XCTAssertEqual(state.skin, "native-minimal")
            XCTAssertEqual(state.biome, "nord-clean")
            XCTAssertEqual(state.palette, "nord-clean")
        } else {
            XCTAssertEqual(state.skin, "pixel-biome")
            XCTAssertEqual(state.biome, "cyber-arcade")
            XCTAssertEqual(state.palette, "nord-clean")
        }

        let data = try state.encodeValidated()
        XCTAssertLessThanOrEqual(data.count, CameraOverlayState.maxEncodedBytes)
        XCTAssertLessThan(data.count, 256, "compact JSON should stay well below 512 B")

        let decoded = try CameraOverlayState.decodeValidated(from: data)
        XCTAssertEqual(decoded, state)

        // Exact compiled validator invoked by OwoSpeakCameraExtension matches host decode/encode.
        let rawJSON = try XCTUnwrap(String(data: data, encoding: .utf8))
        let validatedByExt = try CameraOverlayValidator.validateJSON(
            rawJSON,
            catalog: .shared,
            allowUnregisteredSlugs: true
        )
        XCTAssertEqual(validatedByExt, rawJSON)

        // Biome #1 with "custom" color scheme palette validates and round-trips cleanly.
        let customSchemeState = CameraOverlayState(
            enabled: true,
            recording: false,
            meeting: false,
            skin: "native-minimal",
            biome: "minimal",
            palette: "custom",
            elapsedSec: 42,
            reduceMotion: false
        )
        let customSchemeJSON = try XCTUnwrap(String(data: try customSchemeState.encodeValidated(), encoding: .utf8))
        let customSchemeExt = try CameraOverlayValidator.validateJSON(customSchemeJSON, catalog: .shared)
        XCTAssertEqual(customSchemeExt, customSchemeJSON)
        XCTAssertEqual(
            try CameraOverlayState.decodeValidated(from: Data(customSchemeExt.utf8)),
            customSchemeState
        )

        // Every canonical OwoKit.BiomeCatalog slug (minimal, 5 schemes incl. high-contrast, 10 pixel biomes)
        // passes compiled validator within <= 512 B and observes the single clamping invariant.
        for slug in allCanonicalBiomes {
            let expectedSkin = BiomeCatalog.shared.skinSlug(for: slug)
            let isMin = BiomeCatalog.shared.isMinimal(slug)
            let palette = (isMin && slug != BiomeCatalog.defaultBiomeID) ? slug : "nord-clean"
            let s = CameraOverlayState(
                enabled: true,
                recording: true,
                meeting: false,
                skin: expectedSkin,
                biome: slug,
                palette: palette,
                elapsedSec: 120,
                reduceMotion: false
            )
            let encoded = try s.encodeValidated()
            XCTAssertLessThanOrEqual(encoded.count, CameraOverlayState.maxEncodedBytes)
            let encodedStr = try XCTUnwrap(String(data: encoded, encoding: .utf8))

            let hostRT = try CameraOverlayState.decodeValidated(from: encoded, catalog: .shared)
            let extValidated = try CameraOverlayValidator.validateJSON(
                encodedStr,
                catalog: .shared,
                allowUnregisteredSlugs: true
            )
            let extRT = try CameraOverlayState.decodeValidated(from: Data(extValidated.utf8), catalog: .shared)
            XCTAssertEqual(hostRT, extRT, "host and camera extension validator must agree for '\(slug)'")
            if SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly {
                XCTAssertEqual(extRT.skin, "native-minimal")
                XCTAssertEqual(extRT.biome, isMin ? slug : palette)
                XCTAssertEqual(extRT.palette, palette)
            } else {
                XCTAssertEqual(extRT.skin, expectedSkin)
                XCTAssertEqual(extRT.biome, slug)
                XCTAssertEqual(extRT.palette, palette)
            }
        }

        // Registered custom minimal and custom pixel slugs pass strict catalog validation and clamp identically.
        let customCatalog = makeCustomCatalog()
        let customPixelJSON =
            "{\"biome\":\"custom-sunset\",\"elapsed_sec\":15,\"enabled\":true,\"meeting\":true,\"palette\":\"nord-clean\",\"recording\":true,\"reduce_motion\":false,\"skin\":\"pixel-biome\"}"
        let validatedCustomPixel = try CameraOverlayValidator.validateJSON(
            customPixelJSON,
            catalog: customCatalog
        )
        let decodedCustomPixel = try CameraOverlayState.decodeValidated(
            from: Data(validatedCustomPixel.utf8),
            catalog: customCatalog
        )
        if SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly {
            XCTAssertEqual(decodedCustomPixel.skin, "native-minimal")
            XCTAssertEqual(decodedCustomPixel.biome, "nord-clean")
            XCTAssertEqual(decodedCustomPixel.palette, "nord-clean")
        } else {
            XCTAssertEqual(decodedCustomPixel.skin, "pixel-biome")
            XCTAssertEqual(decodedCustomPixel.biome, "custom-sunset")
            XCTAssertEqual(decodedCustomPixel.palette, "nord-clean")
        }

        let customMinJSON =
            "{\"biome\":\"custom-minimal\",\"elapsed_sec\":9,\"enabled\":true,\"meeting\":false,\"palette\":\"custom-minimal\",\"recording\":true,\"reduce_motion\":true,\"skin\":\"native-minimal\"}"
        let validatedCustomMin = try CameraOverlayValidator.validateJSON(
            customMinJSON,
            nativeMinimalOnly: true,
            catalog: customCatalog
        )
        let decodedCustomMin = try CameraOverlayState.decodeValidated(
            from: Data(validatedCustomMin.utf8),
            nativeMinimalOnly: true,
            catalog: customCatalog
        )
        XCTAssertEqual(decodedCustomMin.skin, "native-minimal")
        XCTAssertEqual(decodedCustomMin.biome, "custom-minimal")
        XCTAssertEqual(decodedCustomMin.palette, "custom-minimal")
    }

    func testSingleCanonicalNativeMinimalOnlyClampingInvariantAcrossHostAndExtension() throws {
        let rawPixelJSON =
            "{\"biome\":\"cyber-arcade\",\"elapsed_sec\":3725,\"enabled\":true,\"meeting\":true,\"palette\":\"nord-clean\",\"recording\":true,\"reduce_motion\":true,\"skin\":\"pixel-biome\"}"
        let expected = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "native-minimal",
            biome: "nord-clean",
            palette: "nord-clean",
            elapsedSec: 3_725,
            reduceMotion: true
        )

        // 1. Direct init with nativeMinimalOnly: true
        let fromInit = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "pixel-biome",
            biome: "cyber-arcade",
            palette: "nord-clean",
            elapsedSec: 3_725,
            reduceMotion: true,
            nativeMinimalOnly: true
        )
        XCTAssertEqual(fromInit, expected)

        // 2. CameraOverlayState.clamped(nativeMinimalOnly: true)
        let fromClamped = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "pixel-biome",
            biome: "cyber-arcade",
            palette: "nord-clean",
            elapsedSec: 3_725,
            reduceMotion: true
        ).clamped(nativeMinimalOnly: true)
        XCTAssertEqual(fromClamped, expected)

        // 3. SpeakDisplayPolicy.normalizeAndClamp
        let fromPolicy = SpeakDisplayPolicy.normalizeAndClamp(
            CameraOverlayState(
                enabled: true,
                recording: true,
                meeting: true,
                skin: "pixel-biome",
                biome: "cyber-arcade",
                palette: "nord-clean",
                elapsedSec: 3_725,
                reduceMotion: true
            ),
            nativeMinimalOnly: true,
            catalog: .shared
        )
        XCTAssertEqual(fromPolicy, expected)

        // 4. CameraOverlayState.decodeValidated(..., nativeMinimalOnly: true)
        let fromDecode = try CameraOverlayState.decodeValidated(
            from: Data(rawPixelJSON.utf8),
            nativeMinimalOnly: true,
            catalog: .shared
        )
        XCTAssertEqual(fromDecode, expected)

        // 5. CameraOverlayValidator.validateJSON (exact compiled OwoSpeakCameraExtension validator)
        let extJSON = try CameraOverlayValidator.validateJSON(
            rawPixelJSON,
            nativeMinimalOnly: true,
            catalog: .shared,
            allowUnregisteredSlugs: true
        )
        let fromExt = try CameraOverlayState.decodeValidated(from: Data(extJSON.utf8), catalog: .shared)
        XCTAssertEqual(fromExt, expected)

        // 6. Pixel biome with "custom" palette clamps to Biome #1 ("minimal") + palette "custom".
        let customPaletteJSON =
            "{\"biome\":\"cyber-arcade\",\"elapsed_sec\":12,\"enabled\":true,\"meeting\":false,\"palette\":\"custom\",\"recording\":true,\"reduce_motion\":false,\"skin\":\"pixel-biome\"}"
        let extCustom = try CameraOverlayValidator.validateJSON(
            customPaletteJSON,
            nativeMinimalOnly: true,
            catalog: .shared,
            allowUnregisteredSlugs: true
        )
        let decodedCustom = try CameraOverlayState.decodeValidated(from: Data(extCustom.utf8), catalog: .shared)
        XCTAssertEqual(decodedCustom.skin, "native-minimal")
        XCTAssertEqual(decodedCustom.biome, "minimal")
        XCTAssertEqual(decodedCustom.palette, "custom")

        // 7. Sandboxed extension mode clamps unregistered custom pixel slugs under NATIVE_MINIMAL_ONLY.
        let unregJSON =
            "{\"biome\":\"user-neon-pack\",\"elapsed_sec\":7,\"enabled\":true,\"meeting\":false,\"palette\":\"high-contrast\",\"recording\":true,\"reduce_motion\":false,\"skin\":\"pixel-biome\"}"
        let extUnregClamped = try CameraOverlayValidator.validateJSON(
            unregJSON,
            nativeMinimalOnly: true,
            catalog: .shared,
            allowUnregisteredSlugs: true
        )
        let decodedUnreg = try CameraOverlayState.decodeValidated(from: Data(extUnregClamped.utf8), catalog: .shared)
        XCTAssertEqual(decodedUnreg.skin, "native-minimal")
        XCTAssertEqual(decodedUnreg.biome, "high-contrast")
        XCTAssertEqual(decodedUnreg.palette, "high-contrast")
    }

    private func assertThrowsInvalidParams(
        _ expr: @autoclosure () throws -> some Any,
        file: StaticString = #filePath,
        line: UInt = #line
    ) {
        XCTAssertThrowsError(try expr(), file: file, line: line) { error in
            guard case OwoCtlError.invalidParams = error else {
                XCTFail("expected OwoCtlError.invalidParams, got \(error)", file: file, line: line)
                return
            }
        }
    }

    func testCameraOverlayStateAndValidatorFailClosedOnOversizedMalformedAndUnknownInputs() throws {
        // 1. Empty payload rejected.
        assertThrowsInvalidParams(try CameraOverlayState.decodeValidated(from: Data()))
        assertThrowsInvalidParams(try CameraOverlayValidator.validateJSON(""))

        // 2. Oversized (> 512 B) rejected before decoding with frameTooLarge.
        let oversized = Data(repeating: UInt8(ascii: " "), count: 513)
        do {
            _ = try CameraOverlayState.decodeValidated(from: oversized)
            XCTFail("expected frameTooLarge for > 512 B payload")
        } catch OwoCtlError.frameTooLarge(let len, let max) {
            XCTAssertEqual(len, 513)
            XCTAssertEqual(max, 512)
        }
        do {
            _ = try CameraOverlayValidator.validateJSON(String(repeating: " ", count: 513))
            XCTFail("expected frameTooLarge for > 512 B validator payload")
        } catch OwoCtlError.frameTooLarge(let len, let max) {
            XCTAssertEqual(len, 513)
            XCTAssertEqual(max, 512)
        }

        // 3. Malformed JSON / non-object JSON rejected.
        assertThrowsInvalidParams(try CameraOverlayState.decodeValidated(from: Data("{bad json".utf8)))
        assertThrowsInvalidParams(try CameraOverlayState.decodeValidated(from: Data("[1,2,3]".utf8)))
        assertThrowsInvalidParams(try CameraOverlayValidator.validateJSON("{bad json"))

        // 4. Unknown extra key and missing key rejected fail-closed.
        let extraKeyJSON = """
        {"biome":"space","elapsed_sec":0,"enabled":true,"extra":"nope","meeting":false,"palette":"slate-dark","recording":false,"reduce_motion":false,"skin":"native-minimal"}
        """
        assertThrowsInvalidParams(try CameraOverlayState.decodeValidated(from: Data(extraKeyJSON.utf8)))
        assertThrowsInvalidParams(try CameraOverlayValidator.validateJSON(extraKeyJSON, allowUnregisteredSlugs: true))

        let missingKeyJSON = """
        {"biome":"space","elapsed_sec":0,"enabled":true,"meeting":false,"palette":"slate-dark","recording":false,"skin":"native-minimal"}
        """
        assertThrowsInvalidParams(try CameraOverlayValidator.validateJSON(missingKeyJSON, allowUnregisteredSlugs: true))

        // 5. Wrong field types (integer for bool, bool for elapsed_sec, negative/float elapsed_sec) rejected.
        let intBoolJSON = """
        {"biome":"space","elapsed_sec":0,"enabled":1,"meeting":false,"palette":"slate-dark","recording":false,"reduce_motion":false,"skin":"native-minimal"}
        """
        assertThrowsInvalidParams(try CameraOverlayValidator.validateJSON(intBoolJSON, allowUnregisteredSlugs: true))

        let boolElapsedJSON = """
        {"biome":"space","elapsed_sec":true,"enabled":true,"meeting":false,"palette":"slate-dark","recording":false,"reduce_motion":false,"skin":"native-minimal"}
        """
        assertThrowsInvalidParams(try CameraOverlayValidator.validateJSON(boolElapsedJSON, allowUnregisteredSlugs: true))

        let negativeElapsedJSON = """
        {"biome":"space","elapsed_sec":-1,"enabled":true,"meeting":false,"palette":"slate-dark","recording":false,"reduce_motion":false,"skin":"native-minimal"}
        """
        assertThrowsInvalidParams(try CameraOverlayValidator.validateJSON(negativeElapsedJSON, allowUnregisteredSlugs: true))

        // 6. Unknown skin, unknown biome, unknown palette, and invalid slug syntax rejected fail-closed.
        let badSkinJSON = """
        {"biome":"space","elapsed_sec":0,"enabled":true,"meeting":false,"palette":"slate-dark","recording":false,"reduce_motion":false,"skin":"custom-untrusted"}
        """
        assertThrowsInvalidParams(try CameraOverlayState.decodeValidated(from: Data(badSkinJSON.utf8)))
        assertThrowsInvalidParams(try CameraOverlayValidator.validateJSON(badSkinJSON, allowUnregisteredSlugs: true))

        let badBiomeJSON = """
        {"biome":"volcano-lair","elapsed_sec":0,"enabled":true,"meeting":false,"palette":"slate-dark","recording":false,"reduce_motion":false,"skin":"native-minimal"}
        """
        assertThrowsInvalidParams(try CameraOverlayState.decodeValidated(from: Data(badBiomeJSON.utf8), catalog: .shared))
        assertThrowsInvalidParams(try CameraOverlayValidator.validateJSON(badBiomeJSON, catalog: .shared))

        let badPaletteJSON = """
        {"biome":"space","elapsed_sec":0,"enabled":true,"meeting":false,"palette":"neon-pink","recording":false,"reduce_motion":false,"skin":"native-minimal"}
        """
        assertThrowsInvalidParams(try CameraOverlayState.decodeValidated(from: Data(badPaletteJSON.utf8), catalog: .shared))
        assertThrowsInvalidParams(try CameraOverlayValidator.validateJSON(badPaletteJSON, catalog: .shared))

        // 6b. Even under allowUnregisteredSlugs=true (sandboxed extension), canonical pixel biomes as palette,
        // "minimal" as palette, and "custom" as biome MUST fail closed.
        let pixelInPaletteJSON = """
        {"biome":"minimal","elapsed_sec":0,"enabled":true,"meeting":false,"palette":"cyber-arcade","recording":false,"reduce_motion":false,"skin":"native-minimal"}
        """
        assertThrowsInvalidParams(try CameraOverlayValidator.validateJSON(pixelInPaletteJSON, catalog: .shared, allowUnregisteredSlugs: true))
        assertThrowsInvalidParams(try CameraOverlayState.decodeValidated(from: Data(pixelInPaletteJSON.utf8), catalog: .shared))

        let minimalAsPaletteJSON = """
        {"biome":"minimal","elapsed_sec":0,"enabled":true,"meeting":false,"palette":"minimal","recording":false,"reduce_motion":false,"skin":"native-minimal"}
        """
        assertThrowsInvalidParams(try CameraOverlayValidator.validateJSON(minimalAsPaletteJSON, catalog: .shared, allowUnregisteredSlugs: true))
        assertThrowsInvalidParams(try CameraOverlayState.decodeValidated(from: Data(minimalAsPaletteJSON.utf8), catalog: .shared))
        XCTAssertFalse(SpeakDisplayPolicy.isAllowedPalette("minimal", catalog: .shared, allowUnregisteredSlugs: true))

        let customAsBiomeJSON = """
        {"biome":"custom","elapsed_sec":0,"enabled":true,"meeting":false,"palette":"custom","recording":false,"reduce_motion":false,"skin":"native-minimal"}
        """
        assertThrowsInvalidParams(try CameraOverlayValidator.validateJSON(customAsBiomeJSON, catalog: .shared, allowUnregisteredSlugs: true))
        XCTAssertFalse(SpeakDisplayPolicy.isAllowedBiome("custom", catalog: .shared, allowUnregisteredSlugs: true))

        let badSlugSyntaxJSON = """
        {"biome":"../escape","elapsed_sec":0,"enabled":true,"meeting":false,"palette":"slate-dark","recording":false,"reduce_motion":false,"skin":"native-minimal"}
        """
        assertThrowsInvalidParams(try CameraOverlayValidator.validateJSON(badSlugSyntaxJSON, allowUnregisteredSlugs: true))

        let uppercaseSlugJSON = """
        {"biome":"SPACE","elapsed_sec":0,"enabled":true,"meeting":false,"palette":"slate-dark","recording":false,"reduce_motion":false,"skin":"native-minimal"}
        """
        assertThrowsInvalidParams(try CameraOverlayValidator.validateJSON(uppercaseSlugJSON, allowUnregisteredSlugs: true))

        // 7. Direct invalid struct fails encodeValidated() even under NATIVE_MINIMAL_ONLY.
        let badStruct = CameraOverlayState(enabled: true, skin: "untrusted-skin")
        assertThrowsInvalidParams(try badStruct.encodeValidated())
    }

    func testNormalizeAndClampAppearanceNeverEmitsPixelSkinOnMinimalOrFallbackBiomeAndClampsUppercase() {
        // Fallback unknown biome or explicit "minimal" must ALWAYS emit native-minimal skin.
        let fallbackUnknown = SpeakDisplayPolicy.normalizeAndClampAppearance(
            skin: "pixel-biome",
            biome: "not-a-biome",
            palette: "nord-clean",
            nativeMinimalOnly: false,
            catalog: .shared
        )
        XCTAssertEqual(fallbackUnknown.skin, "native-minimal")
        XCTAssertEqual(
            fallbackUnknown.biome,
            SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly ? "nord-clean" : "minimal"
        )
        XCTAssertEqual(fallbackUnknown.palette, "nord-clean")

        let minimalWithPixelSkin = SpeakDisplayPolicy.normalizeAndClampAppearance(
            skin: "pixel-biome",
            biome: "minimal",
            palette: "paper-light",
            nativeMinimalOnly: false,
            catalog: .shared
        )
        XCTAssertEqual(minimalWithPixelSkin.skin, "native-minimal")
        XCTAssertEqual(minimalWithPixelSkin.biome, "minimal")
        XCTAssertEqual(minimalWithPixelSkin.palette, "paper-light")

        // clamped(nativeMinimalOnly: true) clamps even when raw biome is uppercase/unnormalized.
        let uppercasePixel = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "pixel-biome",
            biome: "CYBER-ARCADE",
            palette: "nord-clean",
            elapsedSec: 10,
            reduceMotion: false
        )
        let clamped = uppercasePixel.clamped(nativeMinimalOnly: true, catalog: .shared)
        XCTAssertEqual(clamped.skin, "native-minimal")
        XCTAssertEqual(clamped.biome, "nord-clean")
        XCTAssertEqual(clamped.palette, "nord-clean")
    }

    func testCameraBridgeConstantsDefaultJSONMatchesValidatorAndFourCCs() throws {
        XCTAssertEqual(CameraBridgeConstants.virtualDeviceUID, "dev.owo-workshop.owo-speak.camera-device")
        XCTAssertEqual(CameraBridgeConstants.virtualDeviceName, "OwO Speak Camera")
        XCTAssertEqual(CameraBridgeConstants.extensionBundleIdentifier, "dev.owo-workshop.owo-speak.camera-extension")
        XCTAssertEqual(CameraBridgeConstants.subscriberCountFourCC, 0x6F776F63)
        XCTAssertEqual(CameraBridgeConstants.overlayStateFourCC, 0x6F776F73)

        let validatedDefault = try CameraOverlayValidator.validateJSON(
            CameraBridgeConstants.defaultOverlayStateJSON,
            catalog: .shared
        )
        XCTAssertEqual(validatedDefault, CameraBridgeConstants.defaultOverlayStateJSON)
    }

    func testSpeakCameraContractIsSoleOwnerOfCompileTimeNativeMinimalOnlyFlag() throws {
        let packageRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let sourcesDir = packageRoot.appendingPathComponent("Sources", isDirectory: true)
        guard let enumerator = FileManager.default.enumerator(
            at: sourcesDir,
            includingPropertiesForKeys: [.isRegularFileKey]
        ) else {
            return XCTFail("failed to enumerate \(sourcesDir.path)")
        }
        var matchingFiles: [String] = []
        for case let url as URL in enumerator where url.pathExtension == "swift" {
            let text = try String(contentsOf: url, encoding: .utf8)
            if text.contains("#if NATIVE_MINIMAL_ONLY") || text.contains("#if !NATIVE_MINIMAL_ONLY") {
                let rel = url.path.replacingOccurrences(of: sourcesDir.path + "/", with: "")
                matchingFiles.append(rel)
            }
        }
        XCTAssertEqual(
            matchingFiles.sorted(),
            ["SpeakCameraContract/SpeakCameraContract.swift"],
            "Almanac Ch 2 / #612 invariant: only SpeakDisplayPolicy in SpeakCameraContract.swift may branch on #if NATIVE_MINIMAL_ONLY"
        )
    }
}
