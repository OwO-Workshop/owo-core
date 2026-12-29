import Darwin
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
import SpeakCameraContract
import SpeakSkin
import XCTest

final class SpeakRuntimeConfigTests: XCTestCase {
    private final class RecordingRPCTransport: OwoSpeakRPCTransport, @unchecked Sendable {
        private let lock = NSLock()
        private var _requests: [(method: String, params: [String: JSONValue])] = []

        var requests: [(method: String, params: [String: JSONValue])] {
            lock.withLock { _requests }
        }

        func sendRequest(method: String, params: [String: JSONValue]) throws -> [String: JSONValue] {
            lock.withLock { _requests.append((method, params)) }
            return ["ok": .bool(true)]
        }
    }

    func testSetGlobalConfigEntriesAllowlistsDisplayBiomeAndRejectsDisplayModeAndPalette() throws {
        let transport = RecordingRPCTransport()

        let biomeRes = try transport.setGlobalConfigEntries([
            SpeakConfigEntry(key: "display.biome", value: .string("nord-clean")),
        ])
        XCTAssertEqual(biomeRes["ok"]?.boolValue, true)

        let speakRes = try transport.setGlobalConfigEntries([
            SpeakConfigEntry(key: "speak.skin", value: .string("auto")),
        ])
        XCTAssertEqual(speakRes["ok"]?.boolValue, true)

        for forbiddenKey in ["display.mode", "display.palette", "mux.theme", "core.log_level"] {
            XCTAssertThrowsError(try transport.setGlobalConfigEntries([
                SpeakConfigEntry(key: forbiddenKey, value: .string("fun")),
            ])) { err in
                guard case OwoCtlError.invalidParams(let msg) = err else {
                    XCTFail("expected OwoCtlError.invalidParams for '\(forbiddenKey)', got \(err)")
                    return
                }
                XCTAssertTrue(msg.contains(forbiddenKey))
            }
        }
        XCTAssertEqual(transport.requests.count, 2, "rejected keys must never hit the wire")
    }

    func testSpeakRuntimeConfigDisplaySyncEffectiveSkinAndBackwardCompatLKG() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-cfg-display-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])

        XCTAssertEqual(SpeakRuntimeConfig.defaultDisplayBiome, "minimal")
        XCTAssertEqual(SpeakRuntimeConfig.defaultDisplayColorScheme, "slate-dark")
        XCTAssertEqual(SpeakRuntimeConfig.defaultConfig.displayBiome, "minimal")
        XCTAssertEqual(SpeakRuntimeConfig.defaultConfig.displayColorScheme, "slate-dark")
        XCTAssertEqual(SpeakRuntimeConfig.defaultConfig.skin, "native-minimal")

        let minimalSlugs = BiomeCatalog.canonicalMinimalIDs + BiomeCatalog.canonicalColorSchemeIDs
        for slug in minimalSlugs {
            let cfg = SpeakRuntimeConfig(displayBiome: slug)
            XCTAssertEqual(cfg.displayBiome, slug)
            XCTAssertEqual(cfg.displayPalette, slug == "minimal" ? "slate-dark" : slug)
            XCTAssertEqual(cfg.skin, "native-minimal", "minimal pack '\(slug)' must map to native-minimal")
        }
        for slug in BiomeCatalog.canonicalPixelIDs {
            let cfg = SpeakRuntimeConfig(displayBiome: slug)
            XCTAssertEqual(cfg.displayBiome, slug)
            XCTAssertEqual(cfg.skin, "pixel-biome", "pixel biome '\(slug)' must map to pixel-biome")
        }

        let funCfg = SpeakRuntimeConfig.parse(fromConfigResult: [
            "config": .object([
                "display.biome": .string("sakura-shrine"),
                "display.palette": .string("nord-clean"),
                "display.reduce_motion": .bool(true),
            ]),
        ])
        XCTAssertEqual(funCfg.displayBiome, "sakura-shrine")
        XCTAssertEqual(funCfg.displayPalette, "nord-clean")
        XCTAssertTrue(funCfg.reduceMotion)
        XCTAssertNil(funCfg.skinOverride)
        XCTAssertEqual(funCfg.skin, "pixel-biome")

        let autoCfg = SpeakRuntimeConfig.parse(fromConfigResult: [
            "display.biome": .string("space"),
            "speak.skin": .string("auto"),
            "accessibility.reduce_motion": .bool(true),
        ])
        XCTAssertNil(autoCfg.skinOverride)
        XCTAssertEqual(autoCfg.skin, "pixel-biome")
        XCTAssertEqual(autoCfg.displayBiome, "space")
        XCTAssertTrue(autoCfg.reduceMotion)

        let overrideCfg = SpeakRuntimeConfig.parse(fromConfigResult: [
            "display.biome": .string("cyber-arcade"),
            "speak.skin": .string("native-minimal"),
        ])
        XCTAssertEqual(overrideCfg.skinOverride, "native-minimal")
        XCTAssertEqual(overrideCfg.skin, "pixel-biome")

        let nestedCfg = SpeakRuntimeConfig.parse(fromConfigResult: [
            "display": .object([
                "biome": .string("paper-light"),
            ]),
            "accessibility": .object([
                "reduce_motion": .bool(false),
            ]),
        ])
        XCTAssertEqual(nestedCfg.displayBiome, "paper-light")
        XCTAssertEqual(nestedCfg.displayPalette, "paper-light")
        XCTAssertFalse(nestedCfg.reduceMotion)
        XCTAssertEqual(nestedCfg.skin, "native-minimal")

        let unknownCfg = SpeakRuntimeConfig.parse(fromConfigResult: [
            "display.biome": .string("unknown-biome"),
            "display.palette": .string("nord-clean"),
            "speak.skin": .string("unknown-skin"),
        ])
        XCTAssertEqual(unknownCfg.displayBiome, "minimal")
        XCTAssertEqual(unknownCfg.displayColorScheme, "slate-dark")
        XCTAssertEqual(unknownCfg.displayPalette, "slate-dark")
        XCTAssertNil(unknownCfg.skinOverride)
        XCTAssertEqual(unknownCfg.skin, "native-minimal")

        let switchedToMinimal = try overrideCfg.updatingDisplayBiome("  NORD-CLEAN  ")
        XCTAssertEqual(switchedToMinimal.displayBiome, "minimal")
        XCTAssertEqual(switchedToMinimal.displayColorScheme, "nord-clean")
        XCTAssertEqual(switchedToMinimal.displayPalette, "nord-clean")
        XCTAssertEqual(switchedToMinimal.skin, "native-minimal")
        XCTAssertNil(switchedToMinimal.skinOverride)
        let switchedToPixel = try switchedToMinimal.updatingDisplayBiome("halloween")
        XCTAssertEqual(switchedToPixel.displayBiome, "halloween")
        XCTAssertEqual(switchedToPixel.skin, "pixel-biome")
        XCTAssertThrowsError(try switchedToPixel.updatingDisplayBiome("volcano-lair")) { err in
            guard case OwoCtlError.invalidParams = err else {
                XCTFail("expected invalidParams for unknown biome, got \(err)")
                return
            }
        }

        let legacyJSON = """
        {
          "speak.compute_units": "cpuAndGPU",
          "speak.encrypt": true,
          "speak.native_minimal_only": false,
          "speak.overlay_ttl_ms": 20000,
          "speak.skin": "pixel-biome"
        }
        """
        let legacyURL = tmpDir.appendingPathComponent("legacy-lkg.json")
        try SpeakVault.atomicWrite0600(data: Data(legacyJSON.utf8), to: legacyURL, ensureSecureParent: true)
        let decodedLegacy = try XCTUnwrap(try SpeakRuntimeConfig.loadLKG(from: legacyURL))
        XCTAssertEqual(decodedLegacy.skin, "native-minimal")
        XCTAssertEqual(decodedLegacy.skinOverride, "pixel-biome")
        XCTAssertEqual(decodedLegacy.displayBiome, "minimal")
        XCTAssertEqual(decodedLegacy.displayColorScheme, "slate-dark")
        XCTAssertEqual(decodedLegacy.displayPalette, "slate-dark")
        XCTAssertFalse(decodedLegacy.reduceMotion)

        let legacyPaletteJSON = """
        {
          "display.palette": "graphite",
          "speak.encrypt": false
        }
        """
        let legacyPaletteURL = tmpDir.appendingPathComponent("legacy-palette-lkg.json")
        try SpeakVault.atomicWrite0600(data: Data(legacyPaletteJSON.utf8), to: legacyPaletteURL, ensureSecureParent: true)
        let decodedPaletteLegacy = try XCTUnwrap(try SpeakRuntimeConfig.loadLKG(from: legacyPaletteURL))
        XCTAssertEqual(decodedPaletteLegacy.displayBiome, "graphite")
        XCTAssertEqual(decodedPaletteLegacy.displayPalette, "graphite")
        XCTAssertEqual(decodedPaletteLegacy.skin, "native-minimal")

        let roundTripURL = tmpDir.appendingPathComponent("modern-lkg.json")
        try SpeakRuntimeConfig.saveLKG(funCfg, to: roundTripURL)
        XCTAssertEqual(try SpeakRuntimeConfig.loadLKG(from: roundTripURL), funCfg)
        try SpeakRuntimeConfig.saveLKG(overrideCfg, to: roundTripURL)
        XCTAssertEqual(try SpeakRuntimeConfig.loadLKG(from: roundTripURL), overrideCfg)
    }

    func testStaleSpeakSkinNeverOverridesGlobalDisplayBiome() throws {
        let staleMinimal = SpeakRuntimeConfig.parse(fromConfigResult: [
            "config": .object([
                "display.biome": .string("nord-clean"),
                "display.palette": .string("paper-light"),
                "speak.skin": .string("pixel-biome"),
            ]),
        ])
        XCTAssertEqual(staleMinimal.displayBiome, "nord-clean")
        XCTAssertEqual(staleMinimal.displayPalette, "nord-clean")
        XCTAssertEqual(staleMinimal.skinOverride, "pixel-biome")
        XCTAssertEqual(staleMinimal.skin, "native-minimal")

        let stalePixel = SpeakRuntimeConfig.parse(fromConfigResult: [
            "display.biome": .string("cyber-arcade"),
            "speak.skin": .string("native-minimal"),
        ])
        XCTAssertEqual(stalePixel.skinOverride, "native-minimal")
        XCTAssertEqual(stalePixel.skin, "pixel-biome")

        let mixedCaseStale = SpeakRuntimeConfig.parse(fromConfigResult: [
            "config": .object([
                "display.biome": .string("slate-dark"),
                "speak.skin": .string("PIXEL-BIOME"),
            ]),
        ])
        XCTAssertEqual(mixedCaseStale.skinOverride, "pixel-biome")
        XCTAssertEqual(mixedCaseStale.skin, "native-minimal")

        XCTAssertThrowsError(try SpeakRuntimeConfig.defaultConfig.updatingSpeakSetting(
            key: "speak.skin",
            value: .string("pixel-biome"),
            markStandaloneDirty: true
        ))
        XCTAssertThrowsError(try SpeakRuntimeConfig.defaultConfig.updatingSpeakSetting(
            key: "speak.skin",
            value: .string("native-minimal"),
            markStandaloneDirty: false
        ))
        let cleared = try staleMinimal.updatingSpeakSetting(
            key: "speak.skin",
            value: .string("auto"),
            markStandaloneDirty: true
        )
        XCTAssertNil(cleared.skinOverride)
        XCTAssertTrue(cleared.standaloneDirtyKeys.isEmpty)
    }

    func testSpeakRuntimeConfigAutoPasteLanguageCameraOverlayAndReconciliation() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-cfg-sync-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])

        var local = try SpeakRuntimeConfig.defaultConfig.updatingSpeakSetting(
            key: "speak.auto_paste",
            value: .bool(false),
            markStandaloneDirty: true
        )
        local = try local.updatingSpeakSetting(
            key: "speak.language",
            value: .string("de-DE"),
            markStandaloneDirty: true
        )
        local = try local.updatingSpeakSetting(
            key: "speak.encrypt",
            value: .bool(true),
            markStandaloneDirty: true
        )
        local = try local.updatingSpeakSetting(
            key: "speak.camera_overlay",
            value: .bool(true),
            markStandaloneDirty: true
        )
        XCTAssertThrowsError(try local.updatingSpeakSetting(
            key: "display.biome",
            value: .string("cyber-arcade"),
            markStandaloneDirty: true
        ))

        let lkgURL = tmpDir.appendingPathComponent("dirty-lkg.json")
        try SpeakRuntimeConfig.saveLKG(local, to: lkgURL)
        let reloaded = try XCTUnwrap(try SpeakRuntimeConfig.loadLKG(from: lkgURL))
        XCTAssertEqual(reloaded, local)

        // Also prove SpeakCoreConfig (used by owo-core-xpc) decodes the exact same lkg-config.json file cleanly!
        let coreLoaded = try XCTUnwrap(try SpeakCoreConfig.loadLKG(from: lkgURL))
        XCTAssertTrue(coreLoaded.encrypt)
        XCTAssertFalse(coreLoaded.autoPaste)
        XCTAssertEqual(coreLoaded.language, "de-DE")
        XCTAssertTrue(coreLoaded.cameraOverlay)

        let plan = SpeakRuntimeConfig.reconcileStandalone(
            localLKG: reloaded,
            remoteConfigResult: [
                "config": .object([
                    "speak.encrypt": .bool(false),
                    "display.biome": .string("cyber-arcade"),
                ]),
            ]
        )
        XCTAssertEqual(
            plan.entriesToSeed,
            [
                SpeakConfigEntry(key: "speak.auto_paste", value: .bool(false)),
                SpeakConfigEntry(key: "speak.camera_overlay", value: .bool(true)),
                SpeakConfigEntry(key: "speak.language", value: .string("de-DE")),
            ]
        )
        XCTAssertFalse(plan.mergedConfig.encrypt)
        XCTAssertFalse(plan.mergedConfig.autoPaste)
        XCTAssertTrue(plan.mergedConfig.cameraOverlay)
        XCTAssertEqual(plan.mergedConfig.language, "de-DE")
        XCTAssertEqual(plan.mergedConfig.displayBiome, "cyber-arcade")
        XCTAssertEqual(plan.mergedConfig.skin, "pixel-biome")
        XCTAssertEqual(plan.mergedConfig.standaloneDirtyKeys, [])
    }
}
