import Foundation
import OwoCtlSwift
import OwoSpeakCore
import XCTest

final class DisplayBlindCoreAuditTests: XCTestCase {
    private func makeTempDir(_ prefix: String) throws -> URL {
        let dir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    func testOwoSpeakCoreSourcesCarryZeroVisualBiomeSkinOrOverlayLogic() throws {
        let packageRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let coreDir = packageRoot.appendingPathComponent("Sources/OwoSpeakCore", isDirectory: true)
        let files = try FileManager.default.contentsOfDirectory(at: coreDir, includingPropertiesForKeys: nil)
            .filter { $0.pathExtension == "swift" }
            .sorted { $0.lastPathComponent < $1.lastPathComponent }
        XCTAssertFalse(files.isEmpty)

        // Charter §5 invariant: OwoSpeakCore must never own biome catalogs, display names,
        // pill skins, NATIVE_MINIMAL_ONLY clamping, or CameraOverlayState assembly.
        let forbiddenTokens = [
            "BiomeCatalog",
            "CameraOverlayState",
            "displayName(forBiome",
            "skinSlug(forBiome",
            "activeSkinID",
            "activeBiomeID",
            "activePaletteID",
            "reduceMotionEnabled",
            "setCameraOverlayAppearance",
            "currentCameraOverlayState",
            "setActiveSkinID",
            "currentSkinID",
            "canonicalMinimalBiomes",
            "supportedBiomes",
            "supportedPalettes",
            "updatingDisplayBiome",
            "#if NATIVE_MINIMAL_ONLY",
            "userFacingShortLabel",
            "userFacingFunLabel",
        ]

        for fileURL in files {
            let source = try String(contentsOf: fileURL, encoding: .utf8)
            for token in forbiddenTokens {
                XCTAssertFalse(
                    source.contains(token),
                    "Charter §5 violation: \(fileURL.lastPathComponent) must not contain '\(token)'"
                )
            }
        }
    }

    func testSpeakControllerIsDisplayBlindAndRejectsDisplayOwnedCameraRPCs() throws {
        let manifest = SpeakController.buildAbilityManifest()
        try manifest.validate(forServiceID: OwoCtlConstants.speakServiceID)

        let camStatusSpec = try XCTUnwrap(manifest.commands.first { $0.name == "speak.camera_status" })
        XCTAssertEqual(camStatusSpec.riskTier, .readOnly)
        XCTAssertEqual(camStatusSpec.idempotent, true)

        let requestSpec = try XCTUnwrap(manifest.commands.first { $0.name == "speak.setup_request" })
        XCTAssertEqual(requestSpec.riskTier, .write)
        XCTAssertNotEqual(requestSpec.idempotent, true)

        let camSetSpec = try XCTUnwrap(manifest.commands.first { $0.name == "speak.camera_overlay_set" })
        XCTAssertEqual(camSetSpec.riskTier, .write)
        XCTAssertEqual(camSetSpec.idempotent, true)

        let tmp = try makeTempDir("owo-core-blind")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let vault = try SpeakVault(
            rootDirectory: tmp.appendingPathComponent("vault"),
            encrypt: false,
            keyStore: InMemoryKeyStore()
        )
        let clock = ManualSpeakClock(initialMs: 1_000)
        let hardMute = HardMuteCoordinator(
            broker: StubCoreOverlayBroker(),
            clock: clock,
            config: try OverlayLeaseConfig()
        )
        let publishedBox = CorePublishedStatesBox()
        let controller = SpeakController(
            vault: vault,
            hardMute: hardMute,
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: StubCoreASREngine(),
            clock: clock,
            statePublisher: { params in publishedBox.append(params) }
        )

        // speak.status from OwoSpeakCore is strictly display-blind (zero "skin" field).
        let status = try controller.handleServiceCall(command: "speak.status", arguments: [:])
        XCTAssertNil(status["skin"], "OwoSpeakCore speak.status must not publish visual 'skin'")
        XCTAssertEqual(status["camera_overlay"]?.boolValue, false)

        controller.setCameraOverlayEnabled(true)
        let updatedStatus = try controller.handleServiceCall(command: "speak.status", arguments: [:])
        XCTAssertEqual(updatedStatus["camera_overlay"]?.boolValue, true)

        // StateTable payload published by OwoSpeakCore is strictly display-blind (zero "skin" field).
        let lastState = try XCTUnwrap(publishedBox.last())
        XCTAssertNil(lastState.payload["skin"], "OwoSpeakCore StateTable payload must not include 'skin'")

        // Camera overlay status/set RPCs are owned by SpeakServiceDispatcher, never shadowed by OwoSpeakCore.
        for cmd in ["speak.camera_status", "camera.status", "speak.camera_overlay_set", "camera.overlay_set"] {
            XCTAssertThrowsError(
                try controller.handleServiceCall(command: cmd, arguments: ["enabled": .bool(true)]),
                "OwoSpeakCore must not shadow display-owned command '\(cmd)'"
            ) { error in
                guard case OwoCtlError.invalidParams(let msg) = error else {
                    XCTFail("expected OwoCtlError.invalidParams for '\(cmd)', got \(error)")
                    return
                }
                XCTAssertTrue(msg.contains(cmd))
            }
        }
    }

    func testSpeakCoreConfigCameraOverlayParseEncodeLKGAndComponentManifest() throws {
        let tmp = try makeTempDir("owo-core-cfg")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let lkgURL = tmp.appendingPathComponent("lkg-config.json")

        XCTAssertFalse(SpeakCoreConfig.defaultConfig.cameraOverlay)

        let flat = SpeakCoreConfig.parse(fromConfigResult: [
            "config": .object(["speak.camera_overlay": .bool(true)]),
        ])
        XCTAssertTrue(flat.cameraOverlay)

        let nested = SpeakCoreConfig.parse(fromConfigResult: [
            "speak": .object(["camera_overlay": .bool(true)]),
        ])
        XCTAssertTrue(nested.cameraOverlay)

        let updated = try SpeakCoreConfig.defaultConfig.updatingCoreSetting(
            key: "speak.camera_overlay",
            value: .bool(true)
        )
        XCTAssertTrue(updated.cameraOverlay)
        XCTAssertEqual(updated.jsonValue(forCoreKey: "speak.camera_overlay"), .bool(true))

        XCTAssertThrowsError(
            try SpeakCoreConfig.defaultConfig.updatingCoreSetting(
                key: "speak.camera_overlay",
                value: .string("yes")
            )
        ) { error in
            guard case OwoCtlError.invalidParams(let msg) = error else {
                XCTFail("expected OwoCtlError.invalidParams, got \(error)")
                return
            }
            XCTAssertTrue(msg.contains("speak.camera_overlay"))
        }

        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        try SpeakVault.atomicWrite0600(data: try encoder.encode(updated), to: lkgURL, ensureSecureParent: true)
        let loaded = try XCTUnwrap(SpeakCoreConfig.loadLKG(from: lkgURL))
        XCTAssertTrue(loaded.cameraOverlay)

        let packageRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let raw = try Data(contentsOf: packageRoot.appendingPathComponent("owo-component.json"))
        let parsed = try JSONDecoder().decode(JSONValue.self, from: raw)
        let obj = try XCTUnwrap(parsed.objectValue)
        XCTAssertNil(obj["icon_rel"], "nonexistent icon_rel should be removed from owo-component.json")

        let props = try XCTUnwrap(obj["settings_meta"]?.objectValue?["properties"]?.objectValue)
        let camProp = try XCTUnwrap(props["speak.camera_overlay"]?.objectValue)
        XCTAssertEqual(camProp["type"]?.stringValue, "boolean")
        XCTAssertEqual(camProp["default"]?.boolValue, false)
        XCTAssertEqual(camProp["x-owo-widget"]?.stringValue, "toggle")
    }
}

private final class CorePublishedStatesBox: @unchecked Sendable {
    private let lock = NSLock()
    private var items: [StatePublishParams] = []

    func append(_ item: StatePublishParams) {
        lock.withLock { items.append(item) }
    }

    func last() -> StatePublishParams? {
        lock.withLock { items.last }
    }
}

private final class StubCoreOverlayBroker: HardwareOverlayBroker, @unchecked Sendable {
    func acquireOverlayLease(
        config: OverlayLeaseConfig,
        title: String,
        activeTarget: String?,
        nowMs: UInt64,
        context: CallContext?
    ) throws -> ActiveOverlayLease {
        ActiveOverlayLease(
            leaseId: "core-stub-\(nowMs)",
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

private struct StubCoreASREngine: ASREngine {
    let computeUnitsName = "cpuAndNeuralEngine"
    func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        TranscriptionResult(text: "hello", language: language, computeUnits: computeUnitsName, confidence: 1.0)
    }
}
