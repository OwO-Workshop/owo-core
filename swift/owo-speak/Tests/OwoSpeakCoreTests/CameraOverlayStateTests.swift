import Foundation
import OwoCtlSwift
import OwoSpeakCore
import XCTest

final class CameraOverlayStateTests: XCTestCase {
    private func makeTempDir(_ prefix: String) throws -> URL {
        let dir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    func testCameraOverlayStateEncodeDecodeRoundTripAndMaxBytes() throws {
        XCTAssertEqual(CameraOverlayState().biome, "minimal")
        XCTAssertEqual(CameraOverlayState().palette, "slate-dark")
        XCTAssertEqual(CameraOverlayState.supportedBiomes.count, 16)
        XCTAssertTrue(CameraOverlayState.supportedBiomes.contains("minimal"))
        XCTAssertTrue(CameraOverlayState.supportedBiomes.contains("high-contrast"))
        XCTAssertTrue(CameraOverlayState.supportedPalettes.contains("high-contrast"))
        XCTAssertTrue(CameraOverlayState.supportedPalettes.contains("custom"))

        let requestedSkin = CameraOverlayState.isCompileTimeNativeMinimalOnly ? "native-minimal" : "pixel-biome"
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
        XCTAssertEqual(state.skin, requestedSkin)

        let data = try state.encodeValidated()
        XCTAssertLessThanOrEqual(data.count, CameraOverlayState.maxEncodedBytes)
        XCTAssertLessThan(data.count, 256, "compact JSON should stay well below 512 B")

        let decoded = try CameraOverlayState.decodeValidated(from: data)
        XCTAssertEqual(decoded, state)

        // Biome #1 with `"custom"` color scheme palette validates and round-trips cleanly (`#596` BR-4).
        let customState = CameraOverlayState(
            enabled: true,
            recording: false,
            meeting: false,
            skin: "native-minimal",
            biome: "minimal",
            palette: "custom",
            elapsedSec: 42,
            reduceMotion: false
        )
        let customRT = try CameraOverlayState.decodeValidated(from: try customState.encodeValidated())
        XCTAssertEqual(customRT, customState)

        // All 15 canonical BiomePack slugs (5 minimal + 10 pixel) round-trip within <= 512 B.
        for slug in SpeakRuntimeConfig.supportedBiomes {
            let expectedSkin = SpeakRuntimeConfig.skinSlug(forBiome: slug)
            let s = CameraOverlayState(
                enabled: true,
                recording: true,
                meeting: false,
                skin: expectedSkin,
                biome: slug,
                palette: SpeakRuntimeConfig.isMinimalBiome(slug) ? slug : "slate-dark",
                elapsedSec: 120,
                reduceMotion: false
            )
            let encoded = try s.encodeValidated()
            XCTAssertLessThanOrEqual(encoded.count, CameraOverlayState.maxEncodedBytes)
            let rt = try CameraOverlayState.decodeValidated(from: encoded)
            XCTAssertEqual(rt.biome, slug)
            XCTAssertEqual(
                rt.skin,
                CameraOverlayState.isCompileTimeNativeMinimalOnly ? "native-minimal" : expectedSkin
            )
        }

        // Verify OwoSpeakCameraExtension main.swift stays synchronized with Biome #1 ("minimal"), presets, and 10 pixel biomes.
        let repoRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let extSource = try String(
            contentsOf: repoRoot.appendingPathComponent("Sources/OwoSpeakCameraExtension/main.swift"),
            encoding: .utf8
        )
        XCTAssertTrue(extSource.contains("\\\"biome\\\":\\\"minimal\\\""))
        XCTAssertTrue(extSource.contains("\\\"palette\\\":\\\"slate-dark\\\""))
        for slug in SpeakRuntimeConfig.supportedBiomes {
            XCTAssertTrue(extSource.contains("\"\(slug)\""), "CMIOExtension missing canonical biome '\(slug)'")
        }

        // Runtime nativeMinimalOnly clamp forces native-minimal regardless of compile flag.
        let clamped = try CameraOverlayState.decodeValidated(from: data, nativeMinimalOnly: true)
        XCTAssertEqual(clamped.skin, "native-minimal")
        XCTAssertEqual(clamped.biome, "cyber-arcade")
        XCTAssertEqual(clamped.palette, "nord-clean")
        XCTAssertEqual(clamped.elapsedSec, 3_725)
    }

    func testCameraOverlayStateFailsClosedOnOversizedMalformedAndUnknownEnums() throws {
        // 1. Empty payload rejected.
        XCTAssertThrowsError(try CameraOverlayState.decodeValidated(from: Data()))

        // 2. Oversized (> 512 B) rejected before decoding.
        let oversized = Data(repeating: UInt8(ascii: " "), count: 513)
        do {
            _ = try CameraOverlayState.decodeValidated(from: oversized)
            XCTFail("expected frameTooLarge for > 512 B payload")
        } catch OwoCtlError.frameTooLarge(let len, let max) {
            XCTAssertEqual(len, 513)
            XCTAssertEqual(max, 512)
        }

        // 3. Malformed JSON / non-object JSON rejected.
        XCTAssertThrowsError(try CameraOverlayState.decodeValidated(from: Data("{bad json".utf8)))
        XCTAssertThrowsError(try CameraOverlayState.decodeValidated(from: Data("[1,2,3]".utf8)))

        // 4. Unknown extra key rejected fail-closed.
        let extraKeyJSON = """
        {"biome":"space","elapsed_sec":0,"enabled":true,"extra":"nope","meeting":false,"palette":"slate-dark","recording":false,"reduce_motion":false,"skin":"native-minimal"}
        """
        XCTAssertThrowsError(try CameraOverlayState.decodeValidated(from: Data(extraKeyJSON.utf8)))

        // 5. Unknown skin, biome, palette rejected fail-closed.
        let badSkinJSON = """
        {"biome":"space","elapsed_sec":0,"enabled":true,"meeting":false,"palette":"slate-dark","recording":false,"reduce_motion":false,"skin":"custom-untrusted"}
        """
        XCTAssertThrowsError(try CameraOverlayState.decodeValidated(from: Data(badSkinJSON.utf8)))

        let badBiomeJSON = """
        {"biome":"volcano-lair","elapsed_sec":0,"enabled":true,"meeting":false,"palette":"slate-dark","recording":false,"reduce_motion":false,"skin":"native-minimal"}
        """
        XCTAssertThrowsError(try CameraOverlayState.decodeValidated(from: Data(badBiomeJSON.utf8)))

        let badPaletteJSON = """
        {"biome":"space","elapsed_sec":0,"enabled":true,"meeting":false,"palette":"neon-pink","recording":false,"reduce_motion":false,"skin":"native-minimal"}
        """
        XCTAssertThrowsError(try CameraOverlayState.decodeValidated(from: Data(badPaletteJSON.utf8)))

        // 6. Direct invalid struct also fails encodeValidated() even under NATIVE_MINIMAL_ONLY.
        let badStruct = CameraOverlayState(enabled: true, skin: "untrusted-skin")
        XCTAssertThrowsError(try badStruct.encodeValidated())
    }

    func testSpeakRuntimeConfigCameraOverlayParseEncodeLKGAndReconcile() throws {
        let tmp = try makeTempDir("owo-cam-cfg")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let lkgURL = tmp.appendingPathComponent("lkg-config.json")

        XCTAssertFalse(SpeakRuntimeConfig.defaultConfig.cameraOverlay)

        // Parse flat and nested config.get payloads.
        let flat = SpeakRuntimeConfig.parse(fromConfigResult: [
            "config": .object(["speak.camera_overlay": .bool(true)]),
        ])
        XCTAssertTrue(flat.cameraOverlay)

        let nested = SpeakRuntimeConfig.parse(fromConfigResult: [
            "speak": .object(["camera_overlay": .bool(true)]),
        ])
        XCTAssertTrue(nested.cameraOverlay)

        // Updating setting + LKG round-trip + standaloneDirtyKeys.
        let dirty = try SpeakRuntimeConfig.defaultConfig.updatingSpeakSetting(
            key: "speak.camera_overlay",
            value: .bool(true),
            markStandaloneDirty: true
        )
        XCTAssertTrue(dirty.cameraOverlay)
        XCTAssertEqual(dirty.standaloneDirtyKeys, ["speak.camera_overlay"])
        XCTAssertEqual(dirty.jsonValue(forSpeakKey: "speak.camera_overlay"), .bool(true))

        // Wrong type rejected fail-closed.
        XCTAssertThrowsError(
            try SpeakRuntimeConfig.defaultConfig.updatingSpeakSetting(
                key: "speak.camera_overlay",
                value: .string("yes"),
                markStandaloneDirty: false
            )
        )

        try SpeakRuntimeConfig.saveLKG(dirty, to: lkgURL)
        let loaded = try XCTUnwrap(SpeakRuntimeConfig.loadLKG(from: lkgURL))
        XCTAssertTrue(loaded.cameraOverlay)
        XCTAssertEqual(loaded.standaloneDirtyKeys, ["speak.camera_overlay"])

        // Reconcile seeds unset remote key; explicit remote value wins when present.
        let seedPlan = SpeakRuntimeConfig.reconcileStandalone(localLKG: loaded, remoteConfigResult: [:])
        XCTAssertEqual(seedPlan.entriesToSeed, [SpeakConfigEntry(key: "speak.camera_overlay", value: .bool(true))])
        XCTAssertTrue(seedPlan.mergedConfig.cameraOverlay)

        let remoteWins = SpeakRuntimeConfig.reconcileStandalone(
            localLKG: loaded,
            remoteConfigResult: ["speak.camera_overlay": .bool(false)]
        )
        XCTAssertTrue(remoteWins.entriesToSeed.isEmpty)
        XCTAssertFalse(remoteWins.mergedConfig.cameraOverlay)
    }

    func testComponentManifestHasCameraOverlaySettingAndNoStaleIconRel() throws {
        let repoRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let raw = try Data(contentsOf: repoRoot.appendingPathComponent("owo-component.json"))
        let parsed = try JSONDecoder().decode(JSONValue.self, from: raw)
        let obj = try XCTUnwrap(parsed.objectValue)
        XCTAssertNil(obj["icon_rel"], "nonexistent icon_rel should be removed from owo-component.json")

        let props = try XCTUnwrap(obj["settings_meta"]?.objectValue?["properties"]?.objectValue)
        let camProp = try XCTUnwrap(props["speak.camera_overlay"]?.objectValue)
        XCTAssertEqual(camProp["type"]?.stringValue, "boolean")
        XCTAssertEqual(camProp["default"]?.boolValue, false)
        XCTAssertEqual(camProp["x-owo-widget"]?.stringValue, "toggle")
    }

    func testControllerCameraOverlayRPCsAndAbilityManifest() throws {
        let manifest = SpeakController.buildAbilityManifest()
        try manifest.validate(forServiceID: OwoCtlConstants.speakServiceID)

        let camStatusSpec = try XCTUnwrap(manifest.commands.first { $0.name == "speak.camera_status" })
        XCTAssertEqual(camStatusSpec.riskTier, .readOnly)
        XCTAssertEqual(camStatusSpec.idempotent, true)

        let request = try XCTUnwrap(manifest.commands.first { $0.name == "speak.setup_request" })
        XCTAssertEqual(request.riskTier, .write)
        XCTAssertNotEqual(request.idempotent, true)
        let camSetSpec = try XCTUnwrap(manifest.commands.first { $0.name == "speak.camera_overlay_set" })
        XCTAssertEqual(camSetSpec.riskTier, .write)
        XCTAssertEqual(camSetSpec.idempotent, true)

        let tmp = try makeTempDir("owo-cam-ctrl")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let vault = try SpeakVault(rootDirectory: tmp.appendingPathComponent("vault"), encrypt: false, keyStore: InMemoryKeyStore())
        let clock = ManualSpeakClock(initialMs: 1_000)
        let hardMute = HardMuteCoordinator(broker: StubCamOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let controller = SpeakController(
            vault: vault,
            hardMute: hardMute,
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: StubCamASREngine(),
            clock: clock
        )

        let initialStatus = try controller.handleServiceCall(command: "speak.status", arguments: [:])
        XCTAssertEqual(initialStatus["camera_overlay"]?.boolValue, false)

        let initialCam = try controller.handleServiceCall(command: "speak.camera_status", arguments: [:])
        XCTAssertEqual(initialCam["enabled"]?.boolValue, false)
        XCTAssertEqual(initialCam["recording"]?.boolValue, false)
        XCTAssertEqual(initialCam["meeting"]?.boolValue, false)

        let enabledCam = try controller.handleServiceCall(
            command: "speak.camera_overlay_set",
            arguments: ["enabled": .bool(true)]
        )
        XCTAssertEqual(enabledCam["enabled"]?.boolValue, true)

        let updatedStatus = try controller.handleServiceCall(command: "speak.status", arguments: [:])
        XCTAssertEqual(updatedStatus["camera_overlay"]?.boolValue, true)

        // Start meeting & advance clock to verify recording/meeting/elapsed_sec projection.
        _ = try controller.startMeeting(title: "Design Review")
        clock.advance(byMs: 65_000)
        try controller.tick()

        let activeCam = try controller.handleServiceCall(command: "speak.camera_status", arguments: [:])
        XCTAssertEqual(activeCam["enabled"]?.boolValue, true)
        XCTAssertEqual(activeCam["recording"]?.boolValue, true)
        XCTAssertEqual(activeCam["meeting"]?.boolValue, true)
        XCTAssertEqual(activeCam["elapsed_sec"]?.uint64Value, 65)

        // Missing or non-boolean 'enabled' fails closed.
        XCTAssertThrowsError(try controller.handleServiceCall(command: "speak.camera_overlay_set", arguments: [:]))
        XCTAssertThrowsError(try controller.handleServiceCall(command: "speak.camera_overlay_set", arguments: ["enabled": .string("true")]))
    }
}

private final class StubCamOverlayBroker: HardwareOverlayBroker, @unchecked Sendable {
    func acquireOverlayLease(
        config: OverlayLeaseConfig,
        title: String,
        activeTarget: String?,
        nowMs: UInt64,
        context: CallContext?
    ) throws -> ActiveOverlayLease {
        ActiveOverlayLease(
            leaseId: "cam-stub-\(nowMs)",
            tier: config.tier,
            layer: config.layer,
            audioPolicy: config.audioPolicy,
            acquiredAtMs: nowMs,
            ttlMs: config.ttlMs
        )
    }

    func renewOverlayLease(
        leaseId: String,
        config: OverlayLeaseConfig,
        nowMs: UInt64,
        context: CallContext?
    ) throws -> ActiveOverlayLease {
        ActiveOverlayLease(
            leaseId: leaseId,
            tier: config.tier,
            layer: config.layer,
            audioPolicy: config.audioPolicy,
            acquiredAtMs: nowMs,
            ttlMs: config.ttlMs
        )
    }

    func releaseOverlayLease(leaseId: String, owner: String) throws {}
    func setMuxHardMute(muted: Bool, reason: String, context: CallContext?) throws {}
    func setHardwareHardMute(muted: Bool, reason: String, context: CallContext?) throws {}
    func publishAudioMuteState(muted: Bool, reason: String, leaseId: String?) throws {}
}

private struct StubCamASREngine: ASREngine {
    let computeUnitsName = "cpuAndNeuralEngine"
    func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        TranscriptionResult(text: "hello", language: language, computeUnits: computeUnitsName, confidence: 1.0)
    }
}
