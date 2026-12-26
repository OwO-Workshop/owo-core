import CryptoKit
import Darwin
import Foundation
import OwoCtlSwift
import OwoSpeakCore
import OwoSpeakXPC
import SpeakSkin
import XCTest

final class SpeakSkinAndHeadlessTests: XCTestCase {
    /// Virtual key code of `O`; ⌘O belongs to OwO Macros, so Speak must pass it through.
    private static let oKeyCode: UInt16 = 31

    func testSpeakSkinDecouplingAndStrictLayoutInvariant() throws {
        let minimal = NativeMinimalSkin()
        let biome = PixelBiomeSkin()
        XCTAssertEqual(minimal.id, .nativeMinimal)
        XCTAssertEqual(minimal.displayMode, "boring")
        XCTAssertFalse(minimal.usesPixelAssets)

        XCTAssertEqual(biome.id, .pixelBiome)
        XCTAssertEqual(biome.displayMode, "fun")
        XCTAssertTrue(biome.usesPixelAssets)

        let layoutA = SpeakSkinLayout()
        let layoutB = SpeakSkinLayout()
        XCTAssertEqual(layoutA.allRects, layoutB.allRects)
        XCTAssertEqual(layoutA.waveformBars.count, 8)
        XCTAssertEqual(
            layoutA.hitTest(x: layoutA.cancelButton.centerX, y: layoutA.cancelButton.centerY)?.id,
            "cancel_button"
        )
    }

    func testNativeMinimalOnlyGuardRuntimeAndEnv() {
        let runtimeGuard = SpeakSkinGuard(runtimeNativeMinimalOnly: true, environment: [:])
        XCTAssertTrue(runtimeGuard.isEnforced)
        XCTAssertEqual(runtimeGuard.resolveSkinID("pixel-biome"), .nativeMinimal)

        let envGuard = SpeakSkinGuard(
            runtimeNativeMinimalOnly: false,
            environment: ["OWO_SPEAK_NATIVE_MINIMAL_ONLY": "1"]
        )
        XCTAssertTrue(envGuard.isEnforced)
        XCTAssertEqual(envGuard.resolveSkinID("pixel-biome"), .nativeMinimal)

        let registry = SpeakSkinRegistry(initialSkin: "pixel-biome", skinGuard: runtimeGuard)
        XCTAssertEqual(registry.currentSkin.id, .nativeMinimal)
        XCTAssertFalse(registry.currentSkin.usesPixelAssets)

        let openGuard = SpeakSkinGuard(runtimeNativeMinimalOnly: false, environment: [:])
        let expected: SpeakSkinID = SpeakSkinGuard.isCompileTimeNativeMinimalOnly ? .nativeMinimal : .pixelBiome
        XCTAssertEqual(openGuard.resolveSkinID("pixel-biome"), expected)
        XCTAssertEqual(openGuard.resolveSkinID("corrupt-or-missing"), .nativeMinimal)
    }

    func testRealOffscreenPNGCapture0600ConfinementPixelCapAndSymlinkRejection() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-cap-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let listeningState = SpeakState.listening(
            rmsBands: [0.2, 0.5, 0.85, 0.95, 0.7, 0.45, 0.3, 0.15],
            elapsedMs: 1_500,
            activeTarget: "OwO Mux"
        )

        let minimalCap = try SpeakOffscreenRenderer.capture(
            request: CaptureRequest(surface: "speak", includeLayoutRects: true),
            skin: NativeMinimalSkin(),
            state: listeningState,
            capturesRoot: tmpDir
        )
        XCTAssertEqual(minimalCap.skin, "native-minimal")
        XCTAssertEqual(minimalCap.displayMode, "boring")
        XCTAssertTrue(OwoCtlValidators.isValidSHA256Hex(minimalCap.sha256))
        XCTAssertEqual(minimalCap.layoutRects?.count, 12)

        let pngBytes = try Data(contentsOf: URL(fileURLWithPath: minimalCap.pngPath))
        XCTAssertEqual(pngBytes.prefix(8), Data([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]))
        XCTAssertTrue(pngBytes.range(of: Data("IEND".utf8)) != nil)
        let computedSHA = SHA256.hash(data: pngBytes).map { String(format: "%02x", $0) }.joined()
        XCTAssertEqual(computedSHA, minimalCap.sha256)
        var st = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(minimalCap.pngPath, &st), 0)
        XCTAssertEqual(st.st_mode & 0o777, 0o600)

        let biomeCap = try SpeakOffscreenRenderer.capture(
            request: CaptureRequest(surface: "speak", includeLayoutRects: true),
            skin: PixelBiomeSkin(),
            state: listeningState,
            capturesRoot: tmpDir
        )
        XCTAssertEqual(biomeCap.skin, "pixel-biome")
        XCTAssertEqual(biomeCap.displayMode, "fun")
        XCTAssertNotEqual(biomeCap.sha256, minimalCap.sha256)
        XCTAssertEqual(biomeCap.layoutRects, minimalCap.layoutRects)

        // Fail-closed: reject `..` traversal, external absolute paths, non-.png extensions, foreign surface, and OOM pixel sizes.
        XCTAssertThrowsError(try SpeakOffscreenRenderer.capture(
            request: CaptureRequest(outPath: "../escape.png"),
            skin: NativeMinimalSkin(),
            state: .idle,
            capturesRoot: tmpDir
        ))
        XCTAssertThrowsError(try SpeakOffscreenRenderer.capture(
            request: CaptureRequest(outPath: "/tmp/outside-captures-root.png"),
            skin: NativeMinimalSkin(),
            state: .idle,
            capturesRoot: tmpDir
        ))
        XCTAssertThrowsError(try SpeakOffscreenRenderer.capture(
            request: CaptureRequest(outPath: "not-a-png.txt"),
            skin: NativeMinimalSkin(),
            state: .idle,
            capturesRoot: tmpDir
        ))
        XCTAssertThrowsError(try SpeakOffscreenRenderer.capture(
            request: CaptureRequest(surface: "mux"),
            skin: NativeMinimalSkin(),
            state: .idle,
            capturesRoot: tmpDir
        ))
        XCTAssertThrowsError(try SpeakOffscreenRenderer.capture(
            request: CaptureRequest(width: 8_192, height: 8_192, scale: 4.0),
            skin: NativeMinimalSkin(),
            state: .idle,
            capturesRoot: tmpDir
        ))

        let linkTarget = tmpDir.appendingPathComponent("real.png")
        let linkPath = tmpDir.appendingPathComponent("evil-link.png")
        try FileManager.default.createSymbolicLink(at: linkPath, withDestinationURL: linkTarget)
        XCTAssertThrowsError(try SpeakOffscreenRenderer.capture(
            request: CaptureRequest(outPath: linkPath.path),
            skin: NativeMinimalSkin(),
            state: .idle,
            capturesRoot: tmpDir
        )) { err in
            guard case OwoCtlError.symlinkRefused = err else {
                return XCTFail("expected symlinkRefused, got \(err)")
            }
        }
    }

    func testInjectedKeyTapTogglesOnCmdShiftDAndIgnoresCmdO() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-inj-keys-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)

        let clock = ManualSpeakClock(initialMs: 1_000)
        let hardMute = HardMuteCoordinator(broker: NoopOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(
            rootDirectory: tmpDir.appendingPathComponent("vault", isDirectory: true),
            encrypt: false,
            keyStore: InMemoryKeyStore()
        )
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: hardMute,
            audioSource: audio,
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        let injector = SpeakInputInjector(
            controller: controller,
            skinRegistry: SpeakSkinRegistry(initialSkin: "native-minimal"),
            fixtureAudio: audio,
            manualClock: clock
        )

        let commandOReport = try injector.inject(batch: SpeakInjectBatchParams(events: [
            .keyTap(key: "o", modifiers: ["cmd"], count: 2),
        ]))
        XCTAssertEqual(commandOReport.state, "idle")

        let commandShiftDReport = try injector.inject(batch: SpeakInjectBatchParams(events: [
            .keyTap(key: "d", modifiers: ["cmd", "shift"], count: 1),
        ]))
        XCTAssertEqual(commandShiftDReport.state, "listening")
    }

    func testHeadlessSpeakInjectWavFixtureClockAndHitTestZeroTCC() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-inj-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)

        let samples = (0..<1_600).map { Float(sin(Double($0) * 0.12) * 0.55) }
        let wavData = WavFixtureLoader.encodePCM16(samples: samples, sampleRateHz: 16_000)
        let wavURL = tmpDir.appendingPathComponent("fixture.wav")
        try wavData.write(to: wavURL)

        let clock = ManualSpeakClock(initialMs: 1_000)
        let broker = NoopOverlayBroker()
        let hardMute = HardMuteCoordinator(broker: broker, clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(
            rootDirectory: tmpDir.appendingPathComponent("vault", isDirectory: true),
            encrypt: false,
            keyStore: InMemoryKeyStore()
        )
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: hardMute,
            audioSource: audio,
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        let skinRegistry = SpeakSkinRegistry(initialSkin: "native-minimal")
        let injector = SpeakInputInjector(
            controller: controller,
            skinRegistry: skinRegistry,
            fixtureAudio: audio,
            manualClock: clock
        )

        // Reject unknown target_id and foreign surface fail-closed.
        XCTAssertThrowsError(try injector.inject(batch: SpeakInjectBatchParams(surface: "mux", events: [.advanceMs(10)])))
        XCTAssertThrowsError(try injector.inject(batch: SpeakInjectBatchParams(events: [
            .pointerClick(x: 0, y: 0, button: "left", count: 1, targetId: "nonexistent_target"),
        ])))

        let idleCap = try SpeakOffscreenRenderer.capture(
            request: CaptureRequest(surface: "speak"),
            skin: skinRegistry.currentSkin,
            state: controller.currentState,
            capturesRoot: tmpDir.appendingPathComponent("caps", isDirectory: true)
        )

        let listenReport = try injector.inject(batch: SpeakInjectBatchParams(events: [
            .audioFixture(path: wavURL.path),
            .advanceMs(1_500),
        ]))
        XCTAssertEqual(listenReport.state, "listening")
        XCTAssertTrue(listenReport.hardMuted)
        XCTAssertEqual(listenReport.endClockMs, 2_500)

        let listeningCap = try SpeakOffscreenRenderer.capture(
            request: CaptureRequest(surface: "speak"),
            skin: skinRegistry.currentSkin,
            state: controller.currentState,
            capturesRoot: tmpDir.appendingPathComponent("caps", isDirectory: true)
        )
        XCTAssertNotEqual(listeningCap.sha256, idleCap.sha256)

        let cancelReport = try injector.inject(batch: SpeakInjectBatchParams(events: [
            .pointerClick(x: 0, y: 0, button: "left", count: 1, targetId: "cancel_button"),
        ]))
        XCTAssertEqual(cancelReport.state, "idle")
        XCTAssertFalse(cancelReport.hardMuted)

        let hwReport = try injector.inject(batch: SpeakInjectBatchParams(events: [
            .hardwareKey(keyId: "k1", pressed: true),
            .audioFixture(path: wavURL.path),
            .advanceMs(600),
            .hardwareKey(keyId: "k1", pressed: false),
        ]))
        XCTAssertEqual(hwReport.state, "done")
        XCTAssertFalse(hwReport.hardMuted)
        let savedID = try XCTUnwrap(hwReport.lastRecordID)
        let saved = try vault.readRecord(id: savedID, kind: .dictation)
        XCTAssertFalse(saved.text.isEmpty)
    }

    func testServiceDispatcherOverRealUnixSocket() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-disp-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let sockPath = tmpDir.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let clock = ManualSpeakClock(initialMs: 1_000)
        let hardMute = HardMuteCoordinator(broker: NoopOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(
            rootDirectory: tmpDir.appendingPathComponent("vault", isDirectory: true),
            encrypt: false,
            keyStore: InMemoryKeyStore()
        )
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: hardMute,
            audioSource: audio,
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        let skinRegistry = SpeakSkinRegistry(initialSkin: "native-minimal")
        let injector = SpeakInputInjector(
            controller: controller,
            skinRegistry: skinRegistry,
            fixtureAudio: audio,
            manualClock: clock
        )
        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: skinRegistry,
            injector: injector,
            capturesRoot: tmpDir.appendingPathComponent("caps", isDirectory: true)
        )

        let peerDone = expectation(description: "peer completed service.call + stream.open shm over real Unix socket")
        let peerCapturedPath = LockedStringBox()
        let peerErr = LockedStringBox()

        DispatchQueue.global().async {
            do {
                let conn = try server.acceptVerified()
                defer { conn.close() }

                try Self.writeEnvelope(.req(
                    id: 10,
                    method: "service.call",
                    params: [
                        "service_id": .string("speak"),
                        "action": .string("skin_set"),
                        "arguments": .object(["skin": .string("pixel-biome")]),
                    ]
                ), to: conn)
                let res1 = try Self.readEnvelope(from: conn)
                guard case .resOk(let id1, _) = res1, id1 == 10 else {
                    throw OwoCtlError.invalidFrame("skin_set failed")
                }

                try Self.writeEnvelope(.req(
                    id: 12,
                    method: "service.call",
                    params: [
                        "service_id": .string("speak"),
                        "action": .string("capture"),
                        "arguments": .object(["include_layout_rects": .bool(true)]),
                    ]
                ), to: conn)
                let res2 = try Self.readEnvelope(from: conn)
                guard case .resOk(let id2, let capObj) = res2, id2 == 12,
                      let pngPath = capObj["png_path"]?.stringValue
                else {
                    throw OwoCtlError.invalidFrame("capture failed")
                }
                peerCapturedPath.set(pngPath)

                // Open rms.f32x32.v1 shm slot via stream.open + SCM_RIGHTS!
                try Self.writeEnvelope(.req(
                    id: 14,
                    method: "stream.open",
                    params: [
                        "service_id": .string("speak"),
                        "kind": .string("shm"),
                        "format": .string("rms.f32x32.v1"),
                    ]
                ), to: conn)
                let resStream = try Self.readEnvelope(from: conn)
                guard case .resOk(let id3, let streamObj) = resStream,
                      id3 == 14,
                      streamObj["kind"]?.stringValue == "shm",
                      streamObj["format"]?.stringValue == "rms.f32x32.v1",
                      streamObj["shm_bytes"]?.uint64Value == 4_096,
                      let sid = streamObj["stream_id"]?.uint64Value
                else {
                    throw OwoCtlError.invalidFrame("stream.open failed: \(resStream)")
                }
                let (tagID, shmFD) = try StreamFDTransfer.recv(sockFD: conn.fd, expectedKind: .shm)
                guard UInt64(tagID) == sid else {
                    throw OwoCtlError.invalidFrame("stream_id mismatch on SCM_RIGHTS tag")
                }
                let mappedReader = try RmsShmSlot.mapFromFD(shmFD.fd, writable: false)
                guard mappedReader.mappedBytes == 4_096 else {
                    throw OwoCtlError.invalidFrame("unexpected shm size \(mappedReader.mappedBytes)")
                }

                try Self.writeEnvelope(.ping(tsMs: 999), to: conn)
                let res4 = try Self.readEnvelope(from: conn)
                guard case .pong(let ts) = res4, ts == 999 else {
                    throw OwoCtlError.invalidFrame("pong mismatch")
                }
            } catch {
                peerErr.set(String(describing: error))
            }
            peerDone.fulfill()
        }

        let session = try OwoSpeakCtlSession<UnixSocketStream>.connect(path: sockPath)
        defer { session.close() }
        try dispatcher.serve(on: session, maxRequests: 4)

        wait(for: [peerDone], timeout: 5.0)
        XCTAssertNil(peerErr.get())
        let captured = try XCTUnwrap(peerCapturedPath.get())
        XCTAssertTrue(FileManager.default.fileExists(atPath: captured))
        XCTAssertEqual(controller.attachedRmsStreamCount, 1)
    }

    func testCLIOptionsParsesWindowAndFlags() throws {
        let defaultOpts = try SpeakCLIOptions.parse(["owo-speak"])
        XCTAssertEqual(defaultOpts.mode, .headless)
        XCTAssertEqual(defaultOpts.skin, "native-minimal")
        XCTAssertEqual(defaultOpts.state, "idle")
        XCTAssertFalse(defaultOpts.nativeMinimalOnly)
        XCTAssertFalse(defaultOpts.useLiveAudio)
        XCTAssertFalse(defaultOpts.useFixtureAudio)
        XCTAssertFalse(defaultOpts.useXpcAsr)

        // --window defaults to live on-device audio without needing --live-audio.
        let bareWindowOpts = try SpeakCLIOptions.parse(["owo-speak", "--window"])
        XCTAssertEqual(bareWindowOpts.mode, .window)
        XCTAssertTrue(bareWindowOpts.useLiveAudio)
        XCTAssertFalse(bareWindowOpts.useFixtureAudio)
        XCTAssertFalse(bareWindowOpts.useXpcAsr)

        // --window with --fixture-audio or --xpc-asr disables live-audio default for CI/XPC testing.
        let windowFixtureOpts = try SpeakCLIOptions.parse(["owo-speak", "--window", "--fixture-audio"])
        XCTAssertEqual(windowFixtureOpts.mode, .window)
        XCTAssertFalse(windowFixtureOpts.useLiveAudio)
        XCTAssertTrue(windowFixtureOpts.useFixtureAudio)

        let windowXpcOpts = try SpeakCLIOptions.parse(["owo-speak", "--window", "--xpc-asr"])
        XCTAssertEqual(windowXpcOpts.mode, .window)
        XCTAssertFalse(windowXpcOpts.useLiveAudio)
        XCTAssertTrue(windowXpcOpts.useXpcAsr)

        // Launching inside a .app bundle with no mode flag defaults to --window + live audio.
        let appBundleOpts = try SpeakCLIOptions.parse([
            "/Applications/OwO Speak.app/Contents/MacOS/owo-speak",
            "-psn_0_12345",
        ])
        XCTAssertEqual(appBundleOpts.mode, .window)
        XCTAssertTrue(appBundleOpts.useLiveAudio)

        // Explicit --headless inside a .app bundle stays deterministic on fixture audio.
        let appHeadlessOpts = try SpeakCLIOptions.parse([
            "/Applications/OwO Speak.app/Contents/MacOS/owo-speak",
            "--headless",
        ])
        XCTAssertEqual(appHeadlessOpts.mode, .headless)
        XCTAssertFalse(appHeadlessOpts.useLiveAudio)

        let windowOpts = try SpeakCLIOptions.parse([
            "owo-speak",
            "--window",
            "--skin", "pixel-biome",
            "--native-minimal-only",
            "--live-audio",
        ])
        XCTAssertEqual(windowOpts.mode, .window)
        XCTAssertEqual(windowOpts.skin, "pixel-biome")
        XCTAssertTrue(windowOpts.nativeMinimalOnly)
        XCTAssertTrue(windowOpts.useLiveAudio)

        let captureOpts = try SpeakCLIOptions.parse([
            "owo-speak",
            "--self-capture", "/tmp/pill.png",
            "--state", "listening",
        ])
        XCTAssertEqual(captureOpts.mode, .selfCapture)
        XCTAssertEqual(captureOpts.outPath, "/tmp/pill.png")
        XCTAssertEqual(captureOpts.state, "listening")

        XCTAssertThrowsError(try SpeakCLIOptions.parse(["owo-speak", "--bogus"])) { err in
            guard case SpeakCLIParseError.usage = err else {
                return XCTFail("expected SpeakCLIParseError.usage, got \(err)")
            }
        }
        XCTAssertThrowsError(try SpeakCLIOptions.parse(["owo-speak", "--window", "--skin"])) { err in
            guard case SpeakCLIParseError.usage = err else {
                return XCTFail("expected SpeakCLIParseError.usage, got \(err)")
            }
        }
    }

    @MainActor
    func testPanelHostTopCenterFrameAndLiveTwoWaySync() async throws {
        let layout = SpeakSkinLayout()
        let frame = SpeakPanelHost.topCenterFrame(
            for: layout,
            in: NSRect(x: 100, y: 50, width: 1440, height: 875),
            topMargin: 24
        )
        XCTAssertEqual(frame.origin.x, 660)
        XCTAssertEqual(frame.origin.y, 837)
        XCTAssertEqual(frame.size.width, 320)
        XCTAssertEqual(frame.size.height, 64)

        let clamped = SpeakPanelHost.topCenterFrame(
            for: layout,
            in: NSRect(x: 0, y: 0, width: 400, height: 80),
            topMargin: 24
        )
        XCTAssertEqual(clamped.origin.y, 0)

        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-panel-sync-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)

        let clock = ManualSpeakClock(initialMs: 1_000)
        let hardMute = HardMuteCoordinator(broker: NoopOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(
            rootDirectory: tmpDir.appendingPathComponent("vault", isDirectory: true),
            encrypt: false,
            keyStore: InMemoryKeyStore()
        )
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: hardMute,
            audioSource: audio,
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        let skinRegistry = SpeakSkinRegistry(initialSkin: "native-minimal")
        let injector = SpeakInputInjector(
            controller: controller,
            skinRegistry: skinRegistry,
            fixtureAudio: audio,
            manualClock: clock
        )
        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: skinRegistry,
            injector: injector
        )

        let panelHost = SpeakPanelHost(
            skin: skinRegistry.currentSkin,
            layout: layout,
            onCancelTap: {
                controller.cancelDictation()
            },
            onStatusTap: {
                _ = try? controller.toggleDictation(activeTarget: "pill:status_badge")
            }
        )

        let listeningApplied = expectation(description: "panelHost applied listening state")
        let doneApplied = expectation(description: "panelHost applied done state")
        let idleApplied = expectation(description: "panelHost applied idle state")
        let skinApplied = expectation(description: "panelHost applied pixel-biome skin")

        controller.onStateChange = { nextState in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    panelHost.apply(state: controller.currentState)
                    switch nextState {
                    case .listening:
                        listeningApplied.fulfill()
                    case .done:
                        doneApplied.fulfill()
                    case .idle:
                        idleApplied.fulfill()
                    case .transcribing, .error:
                        break
                    }
                }
            }
        }
        dispatcher.onSkinChange = { _ in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    panelHost.apply(skin: skinRegistry.currentSkin)
                    skinApplied.fulfill()
                }
            }
        }

        panelHost.onStatusTap()
        await fulfillment(of: [listeningApplied], timeout: 2.0)
        XCTAssertTrue(panelHost.appliedState.isListening)
        XCTAssertTrue(controller.currentState.isListening)

        _ = try dispatcher.dispatchRequest(
            method: "service.call",
            params: [
                "service_id": .string("speak"),
                "action": .string("skin_set"),
                "arguments": .object(["skin": .string("pixel-biome")]),
            ]
        )
        await fulfillment(of: [skinApplied], timeout: 2.0)
        let expectedSkin: SpeakSkinID = SpeakSkinGuard.isCompileTimeNativeMinimalOnly ? .nativeMinimal : .pixelBiome
        XCTAssertEqual(panelHost.appliedSkinID, expectedSkin)

        panelHost.onCancelTap()
        await fulfillment(of: [idleApplied], timeout: 2.0)
        XCTAssertEqual(panelHost.appliedState, .idle)
        XCTAssertEqual(controller.currentState, .idle)

        // Exercise toggleDictation -> listening -> audio RMS update -> toggleDictation -> done,
        // and verify concurrent audio frame + cancelDictation always converges panelHost to .idle.
        let listeningAgain = expectation(description: "panelHost applied second listening state")
        let rmsUpdated = expectation(description: "panelHost applied live audio RMS bands")
        controller.onStateChange = { nextState in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    panelHost.apply(state: controller.currentState)
                    switch nextState {
                    case .listening(let bands, _, _):
                        if bands.contains(where: { $0 > 0.01 }) {
                            rmsUpdated.fulfill()
                        } else {
                            listeningAgain.fulfill()
                        }
                    case .done:
                        doneApplied.fulfill()
                    case .idle, .transcribing, .error:
                        break
                    }
                }
            }
        }
        panelHost.onStatusTap()
        await fulfillment(of: [listeningAgain], timeout: 2.0)
        audio.feed(frame: AudioFrame(samples: [0.2, 0.4, -0.3, 0.5, 0.2, -0.4, 0.3, 0.6], sampleRateHz: 16_000))
        await fulfillment(of: [rmsUpdated], timeout: 2.0)
        panelHost.onStatusTap()
        await fulfillment(of: [doneApplied], timeout: 2.0)
        if case .done = panelHost.appliedState {
            // expected
        } else {
            XCTFail("expected .done state on panelHost, got \(panelHost.appliedState)")
        }

        let convergedIdle = expectation(description: "panelHost converged to idle after concurrent audio + cancel")
        convergedIdle.assertForOverFulfill = false
        controller.onStateChange = { _ in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    panelHost.apply(state: controller.currentState)
                    if controller.currentState == .idle {
                        convergedIdle.fulfill()
                    }
                }
            }
        }
        try controller.toggleDictation(activeTarget: "pill:race_test")
        audio.feed(frame: AudioFrame(samples: [0.3, 0.5, 0.7, 0.2], sampleRateHz: 16_000))
        controller.cancelDictation()
        await fulfillment(of: [convergedIdle], timeout: 2.0)
        XCTAssertEqual(panelHost.appliedState, .idle)
    }

    func testLiveHotkeyStateMachineFnHoldCmdShiftDToggleDoubleTapEscAndCmdOPassthrough() {
        var machine = LiveHotkeyStateMachine(minHoldDurationMs: 180, doubleTapWindowMs: 350)

        // 1. Fn hold >= 180ms starts on press and stops on release.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 1_000),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 1_250),
            .stopDictation
        )

        // 2. Short accidental Fn tap (< 180ms) holds pending for doubleTapWindowMs, then cancels on timeout.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 2_000),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 2_090),
            .none
        )
        XCTAssertTrue(machine.isPendingFnDoubleTap)
        XCTAssertEqual(machine.handlePendingFnDoubleTapTimeout(nowMs: 2_300), .none)
        XCTAssertTrue(machine.isPendingFnDoubleTap)
        XCTAssertEqual(machine.handlePendingFnDoubleTapTimeout(nowMs: 2_440), .cancelDictation)
        XCTAssertFalse(machine.isPendingFnDoubleTap)

        // 3. Releasing `.function` on an overlapping modifier event still exits hold cleanly instead of wedging.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 2_500),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: 56, modifiers: [], nowMs: 2_800),
            .stopDictation
        )

        // 4. Plain 'd' and any other D chord MUST NEVER be intercepted or consumed.
        for mods in [NSEvent.ModifierFlags([]), [.shift], [.option], [.control], [.command], [.command, .option], [.command, .shift, .option]] {
            let decision = machine.evaluateKeyDown(
                keyCode: LiveHotkeyStateMachine.dictationKeyCode,
                modifiers: mods,
                isRepeat: false,
                nowMs: 3_000
            )
            XCTAssertEqual(decision, LiveHotkeyDecision(action: .none, shouldConsume: false))
        }

        // 4b. ⌘O and ⌘O ×2 belong to OwO Macros, and ⌘⇧O is not ours: Speak neither swallows nor acts on them.
        for (offsetMs, mods) in [(UInt64(0), NSEvent.ModifierFlags([.command])), (150, [.command]), (300, [.command, .shift])] {
            XCTAssertEqual(
                machine.evaluateKeyDown(keyCode: Self.oKeyCode, modifiers: mods, isRepeat: false, nowMs: 3_010 + offsetMs),
                LiveHotkeyDecision(action: .none, shouldConsume: false)
            )
        }

        // 5. Single ⌘⇧D starts immediately (zero lag), consumes key repeats, and stops after > 350ms.
        let singleStart = machine.evaluateKeyDown(
            keyCode: LiveHotkeyStateMachine.dictationKeyCode,
            modifiers: [.command, .shift],
            isRepeat: false,
            nowMs: 3_100
        )
        XCTAssertEqual(singleStart, LiveHotkeyDecision(action: .startDictation(trigger: "hotkey:cmd_shift_d"), shouldConsume: true))
        XCTAssertFalse(machine.isLockedHandsFree)
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: Self.oKeyCode, modifiers: [.command], isRepeat: false, nowMs: 3_150),
            LiveHotkeyDecision(action: .none, shouldConsume: false)
        )
        XCTAssertFalse(machine.isLockedHandsFree)

        let repeatDecision = machine.evaluateKeyDown(
            keyCode: LiveHotkeyStateMachine.dictationKeyCode,
            modifiers: [.command, .shift],
            isRepeat: true,
            nowMs: 3_200
        )
        XCTAssertEqual(repeatDecision, LiveHotkeyDecision(action: .none, shouldConsume: true))

        let singleStop = machine.evaluateKeyDown(
            keyCode: LiveHotkeyStateMachine.dictationKeyCode,
            modifiers: [.command, .shift],
            isRepeat: false,
            nowMs: 4_000
        )
        XCTAssertEqual(singleStop, LiveHotkeyDecision(action: .stopDictation, shouldConsume: true))

        // 6. Double-tap ⌘⇧D while holding ⌘ (⌘⇧D, D within 350ms) starts on 1st tap, locks hands-free on 2nd tap (consumed!),
        //    and stops on subsequent ⌘⇧D after > 350ms.
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift], isRepeat: false, nowMs: 5_000),
            LiveHotkeyDecision(action: .startDictation(trigger: "hotkey:cmd_shift_d"), shouldConsume: true)
        )
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift], isRepeat: false, nowMs: 5_180),
            LiveHotkeyDecision(action: .none, shouldConsume: true)
        )
        XCTAssertTrue(machine.isLockedHandsFree)
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift], isRepeat: false, nowMs: 6_200),
            LiveHotkeyDecision(action: .stopDictation, shouldConsume: true)
        )
        XCTAssertFalse(machine.isLockedHandsFree)

        // 7. Double-tap ⌘⇧D releasing ⌘ between taps (⌘⇧D, release ⌘, ⌘⇧D within 350ms) also locks hands-free cleanly.
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift], isRepeat: false, nowMs: 7_000),
            LiveHotkeyDecision(action: .startDictation(trigger: "hotkey:cmd_shift_d"), shouldConsume: true)
        )
        XCTAssertEqual(machine.handleFlagsChanged(keyCode: 55, modifiers: [.shift], nowMs: 7_090), .none)
        XCTAssertEqual(machine.handleFlagsChanged(keyCode: 55, modifiers: [.command, .shift], nowMs: 7_200), .none)
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift], isRepeat: false, nowMs: 7_300),
            LiveHotkeyDecision(action: .none, shouldConsume: true)
        )
        XCTAssertTrue(machine.isLockedHandsFree)
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift], isRepeat: false, nowMs: 8_500),
            LiveHotkeyDecision(action: .stopDictation, shouldConsume: true)
        )

        // 8. Esc cancels active dictation (both ⌘⇧D and Fn hold) and consumes Esc, but passes through when idle!
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.escKeyCode, modifiers: [], isRepeat: false, nowMs: 9_000),
            LiveHotkeyDecision(action: .none, shouldConsume: false)
        )
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift], isRepeat: false, nowMs: 9_100),
            LiveHotkeyDecision(action: .startDictation(trigger: "hotkey:cmd_shift_d"), shouldConsume: true)
        )
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.escKeyCode, modifiers: [], isRepeat: false, nowMs: 9_300),
            LiveHotkeyDecision(action: .cancelDictation, shouldConsume: true)
        )
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.escKeyCode, modifiers: [], isRepeat: false, nowMs: 9_400),
            LiveHotkeyDecision(action: .none, shouldConsume: false)
        )

        // ⌘⇧D during Fn hold promotes to a locked toggle; ⌘O during the hold still passes through.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 9_500),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: Self.oKeyCode, modifiers: [.command, .function], isRepeat: false, nowMs: 9_550),
            LiveHotkeyDecision(action: .none, shouldConsume: false)
        )
        XCTAssertEqual(
            machine.evaluateKeyDown(
                keyCode: LiveHotkeyStateMachine.dictationKeyCode,
                modifiers: [.command, .shift, .function],
                isRepeat: false,
                nowMs: 9_600
            ),
            LiveHotkeyDecision(action: .none, shouldConsume: true)
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 9_700),
            .none
        )
        XCTAssertTrue(machine.isLockedHandsFree)
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift], isRepeat: false, nowMs: 9_800),
            LiveHotkeyDecision(action: .stopDictation, shouldConsume: true)
        )

        // Esc during Fn hold cancels and prevents Fn release from double-stopping.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 10_000),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.escKeyCode, modifiers: [], isRepeat: false, nowMs: 10_200),
            LiveHotkeyDecision(action: .cancelDictation, shouldConsume: true)
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 10_500),
            .none
        )

        // 9. Legacy Right Option (keyCode 61) and Option+Space (keyCode 49) MUST return .none and not consume!
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: 61, modifiers: [.option], nowMs: 11_000),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: 61, modifiers: [], nowMs: 11_300),
            .none
        )
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: 49, modifiers: [.option], isRepeat: false, nowMs: 11_400),
            LiveHotkeyDecision(action: .none, shouldConsume: false)
        )

        // 10. External cancel resets active state cleanly; external pill start lets ⌘⇧D stop immediately.
        XCTAssertEqual(
            machine.handleKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift], isRepeat: false, nowMs: 12_000),
            .startDictation(trigger: "hotkey:cmd_shift_d")
        )
        machine.reset()
        XCTAssertEqual(
            machine.handleKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift], isRepeat: false, nowMs: 12_100),
            .startDictation(trigger: "hotkey:cmd_shift_d")
        )
        machine.syncExternalState(isListening: false)
        machine.syncExternalState(isListening: true)
        XCTAssertEqual(
            machine.handleKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift], isRepeat: false, nowMs: 12_150),
            .stopDictation
        )

        // 11. CGEventFlags -> NSEvent.ModifierFlags mapping preserves Command/Shift/Option/Control/Fn cleanly.
        let cgMods = LiveHotkeyStateMachine.modifierFlags(from: [.maskCommand, .maskSecondaryFn])
        XCTAssertEqual(cgMods, [.command, .function])

        // 12. The pill's default hint names the ⌘⇧D shortcut.
        XCTAssertEqual(SpeakCollapsedSpec(idleMotif: "waveform").hintText, "⌘⇧D")
    }

    func testLiveHotkeyStateMachineFnDoubleTapHandsFree() {
        var machine = LiveHotkeyStateMachine(minHoldDurationMs: 180, doubleTapWindowMs: 350)

        // 1. Short Fn tap holds pill up in `.pendingFnDoubleTap` (no cancel bounce),
        //    survives `syncExternalState(isListening: true)`, and 2nd Fn press within window
        //    promotes seamlessly to locked hands-free mode returning `.none` (zero audio restart).
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 1_000),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 1_080),
            .none
        )
        XCTAssertTrue(machine.isPendingFnDoubleTap)
        XCTAssertFalse(machine.isLockedHandsFree)
        XCTAssertEqual(machine.pendingFnDoubleTapRemainingMs(nowMs: 1_180), 250)

        // External listening confirmation must keep `.pendingFnDoubleTap` intact.
        machine.syncExternalState(isListening: true)
        XCTAssertTrue(machine.isPendingFnDoubleTap)
        XCTAssertFalse(machine.isLockedHandsFree)

        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 1_250),
            .none
        )
        XCTAssertFalse(machine.isPendingFnDoubleTap)
        XCTAssertTrue(machine.isLockedHandsFree)
        XCTAssertNil(machine.pendingFnDoubleTapRemainingMs(nowMs: 1_500))

        // Releasing Fn does NOT stop hands-free dictation.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 1_320),
            .none
        )
        XCTAssertTrue(machine.isLockedHandsFree)

        // Pressing Fn again stops hands-free dictation; releasing it afterwards is a no-op.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 2_500),
            .stopDictation
        )
        XCTAssertFalse(machine.isLockedHandsFree)
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 2_560),
            .none
        )

        // 2. Exact boundary (`nowMs - releasedAtMs == doubleTapWindowMs`) still locks seamlessly,
        //    and hands-free via Fn double-tap can be stopped by ⌘⇧D.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 4_000),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 4_060),
            .none
        )
        XCTAssertTrue(machine.isPendingFnDoubleTap)
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 4_410),
            .none
        )
        XCTAssertFalse(machine.isPendingFnDoubleTap)
        XCTAssertTrue(machine.isLockedHandsFree)
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 4_470),
            .none
        )
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift], isRepeat: false, nowMs: 5_000),
            LiveHotkeyDecision(action: .stopDictation, shouldConsume: true)
        )
        XCTAssertFalse(machine.isLockedHandsFree)

        // 3. Hands-free via Fn double-tap can be canceled by Esc.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 6_000),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 6_070),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 6_200),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 6_250),
            .none
        )
        XCTAssertTrue(machine.isLockedHandsFree)
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.escKeyCode, modifiers: [], isRepeat: false, nowMs: 6_500),
            LiveHotkeyDecision(action: .cancelDictation, shouldConsume: true)
        )
        XCTAssertFalse(machine.isLockedHandsFree)

        // 4. Second Fn press after doubleTapWindowMs expires (before timeout fired)
        //    seamlessly enters `.holdFn` returning `.none`, then stops on long hold release.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 8_000),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 8_050),
            .none
        )
        XCTAssertTrue(machine.isPendingFnDoubleTap)
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 8_500),
            .none
        )
        XCTAssertFalse(machine.isPendingFnDoubleTap)
        XCTAssertFalse(machine.isLockedHandsFree)
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 8_800),
            .stopDictation
        )

        // 5. Esc during `.pendingFnDoubleTap` cancels immediately and consumes Esc.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 9_000),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 9_060),
            .none
        )
        XCTAssertTrue(machine.isPendingFnDoubleTap)
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.escKeyCode, modifiers: [], isRepeat: false, nowMs: 9_120),
            LiveHotkeyDecision(action: .cancelDictation, shouldConsume: true)
        )
        XCTAssertFalse(machine.isPendingFnDoubleTap)
        XCTAssertEqual(machine.handlePendingFnDoubleTapTimeout(nowMs: 9_600), .none)

        // 6. ⌘⇧D during `.pendingFnDoubleTap` promotes to locked hands-free and consumes the chord.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 10_000),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 10_060),
            .none
        )
        XCTAssertTrue(machine.isPendingFnDoubleTap)
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift], isRepeat: false, nowMs: 10_150),
            LiveHotkeyDecision(action: .none, shouldConsume: true)
        )
        XCTAssertFalse(machine.isPendingFnDoubleTap)
        XCTAssertTrue(machine.isLockedHandsFree)
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift], isRepeat: false, nowMs: 10_800),
            LiveHotkeyDecision(action: .stopDictation, shouldConsume: true)
        )
        XCTAssertFalse(machine.isLockedHandsFree)

        // 7. External non-listening sync resets `.pendingFnDoubleTap` to `.idle`.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 11_000),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 11_050),
            .none
        )
        XCTAssertTrue(machine.isPendingFnDoubleTap)
        machine.syncExternalState(isListening: false)
        XCTAssertFalse(machine.isPendingFnDoubleTap)
        XCTAssertEqual(machine.handlePendingFnDoubleTapTimeout(nowMs: 11_500), .none)

        // 8. Zero doubleTapWindowMs short-circuits short Fn release to immediate `.cancelDictation`.
        var zeroWindowMachine = LiveHotkeyStateMachine(minHoldDurationMs: 180, doubleTapWindowMs: 0)
        XCTAssertEqual(
            zeroWindowMachine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 1_000),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            zeroWindowMachine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 1_050),
            .cancelDictation
        )
        XCTAssertFalse(zeroWindowMachine.isPendingFnDoubleTap)
    }

    @MainActor
    func testLiveHotkeyMonitorPendingFnDoubleTapTimerLifecycle() {
        var scheduledDelays: [TimeInterval] = []
        var scheduledCallbacks: [@MainActor () -> Void] = []
        var cancelCount = 0

        let monitor = LiveHotkeyMonitor(
            trustChecker: { true },
            eventTapInstaller: { true },
            timerFactory: { delay, action in
                scheduledDelays.append(delay)
                scheduledCallbacks.append(action)
                return {
                    cancelCount += 1
                }
            }
        )

        let clock = ManualSpeakClock(initialMs: 1_000)
        var actions: [LiveHotkeyAction] = []
        XCTAssertTrue(monitor.start(clock: clock, onAction: { actions.append($0) }))

        // 1. Short Fn tap holds pill up and schedules a 350ms timer; unrelated modifier events do not reset it;
        //    early timer fire reschedules for remaining window; full timeout cancels cleanly.
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        XCTAssertEqual(actions, [.startDictation(trigger: "hotkey:fn_hold")])
        XCTAssertFalse(monitor.isPendingFnDoubleTap)
        XCTAssertFalse(monitor.hasPendingFnDoubleTapTimer)

        clock.advance(byMs: 80)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        XCTAssertEqual(actions, [.startDictation(trigger: "hotkey:fn_hold")])
        XCTAssertTrue(monitor.isPendingFnDoubleTap)
        XCTAssertTrue(monitor.hasPendingFnDoubleTapTimer)
        XCTAssertEqual(scheduledDelays.count, 1)
        XCTAssertEqual(scheduledDelays[0], 0.35, accuracy: 0.0001)

        // Unrelated Shift modifier change during pending window must neither cancel nor reschedule timer.
        clock.advance(byMs: 50)
        monitor.handleFlagsChanged(keyCode: 56, modifiers: [.shift])
        XCTAssertTrue(monitor.isPendingFnDoubleTap)
        XCTAssertEqual(scheduledDelays.count, 1)
        XCTAssertEqual(cancelCount, 0)

        // Sub-ms/early timer fire before 350ms elapsed must not emit cancel and must reschedule remaining window.
        clock.advance(byMs: 50) // 100ms elapsed since release, 250ms remaining
        scheduledCallbacks[0]()
        XCTAssertEqual(actions, [.startDictation(trigger: "hotkey:fn_hold")])
        XCTAssertTrue(monitor.isPendingFnDoubleTap)
        XCTAssertTrue(monitor.hasPendingFnDoubleTapTimer)
        XCTAssertEqual(scheduledDelays.count, 2)
        XCTAssertEqual(scheduledDelays[1], 0.25, accuracy: 0.0001)

        // Once remaining window elapses, firing the rescheduled timer emits `.cancelDictation`.
        clock.advance(byMs: 250)
        scheduledCallbacks[1]()
        XCTAssertEqual(actions, [.startDictation(trigger: "hotkey:fn_hold"), .cancelDictation])
        XCTAssertFalse(monitor.isPendingFnDoubleTap)
        XCTAssertFalse(monitor.hasPendingFnDoubleTapTimer)

        // 2. Seamless double-tap Fn within window cancels pending timer with zero bounce/restart;
        //    stale timer callback firing later is a no-op.
        actions.removeAll()
        let cancelsBeforeDoubleTap = cancelCount
        clock.advance(byMs: 500)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        clock.advance(byMs: 70)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        XCTAssertTrue(monitor.isPendingFnDoubleTap)
        XCTAssertTrue(monitor.hasPendingFnDoubleTapTimer)
        let doubleTapTimerIdx = scheduledCallbacks.count - 1

        clock.advance(byMs: 120)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        XCTAssertEqual(actions, [.startDictation(trigger: "hotkey:fn_hold")])
        XCTAssertFalse(monitor.isPendingFnDoubleTap)
        XCTAssertTrue(monitor.isLockedHandsFree)
        XCTAssertFalse(monitor.hasPendingFnDoubleTapTimer)
        XCTAssertEqual(cancelCount, cancelsBeforeDoubleTap + 1)

        // Stale timer callback firing after double-tap lock must be ignored.
        clock.advance(byMs: 400)
        scheduledCallbacks[doubleTapTimerIdx]()
        XCTAssertEqual(actions, [.startDictation(trigger: "hotkey:fn_hold")])
        XCTAssertTrue(monitor.isLockedHandsFree)

        // Stop hands-free with Fn press.
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        clock.advance(byMs: 100)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        XCTAssertEqual(actions, [.startDictation(trigger: "hotkey:fn_hold"), .stopDictation])
        XCTAssertFalse(monitor.isLockedHandsFree)

        // 3. Esc during pending window cancels immediately, consumes Esc, and cancels pending timer.
        actions.removeAll()
        clock.advance(byMs: 500)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        clock.advance(byMs: 60)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        let escTimerIdx = scheduledCallbacks.count - 1
        let cancelsBeforeEsc = cancelCount
        clock.advance(byMs: 50)
        let consumedEsc = monitor.handleKeyDown(keyCode: LiveHotkeyStateMachine.escKeyCode, modifiers: [], isRepeat: false)
        XCTAssertTrue(consumedEsc)
        XCTAssertEqual(actions, [.startDictation(trigger: "hotkey:fn_hold"), .cancelDictation])
        XCTAssertFalse(monitor.isPendingFnDoubleTap)
        XCTAssertFalse(monitor.hasPendingFnDoubleTapTimer)
        XCTAssertEqual(cancelCount, cancelsBeforeEsc + 1)
        clock.advance(byMs: 400)
        scheduledCallbacks[escTimerIdx]()
        XCTAssertEqual(actions.count, 2)

        // 4. ⌘⇧D during pending window promotes to locked hands-free, consumes chord, and cancels pending timer.
        actions.removeAll()
        clock.advance(byMs: 500)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        clock.advance(byMs: 60)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        let chordTimerIdx = scheduledCallbacks.count - 1
        let cancelsBeforeChord = cancelCount
        clock.advance(byMs: 50)
        let consumedChord = monitor.handleKeyDown(
            keyCode: LiveHotkeyStateMachine.dictationKeyCode,
            modifiers: [.command, .shift],
            isRepeat: false
        )
        XCTAssertTrue(consumedChord)
        XCTAssertEqual(actions, [.startDictation(trigger: "hotkey:fn_hold")])
        XCTAssertFalse(monitor.isPendingFnDoubleTap)
        XCTAssertTrue(monitor.isLockedHandsFree)
        XCTAssertFalse(monitor.hasPendingFnDoubleTapTimer)
        XCTAssertEqual(cancelCount, cancelsBeforeChord + 1)
        clock.advance(byMs: 400)
        scheduledCallbacks[chordTimerIdx]()
        XCTAssertTrue(monitor.isLockedHandsFree)
        monitor.syncState(.idle)
        XCTAssertFalse(monitor.isLockedHandsFree)

        // 5. `syncState(.listening)` preserves pending timer; `syncState(.idle)` cancels it.
        actions.removeAll()
        clock.advance(byMs: 500)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        clock.advance(byMs: 60)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        let syncTimerIdx = scheduledCallbacks.count - 1
        monitor.syncState(.listening(rmsBands: [], elapsedMs: 60, activeTarget: "hotkey:fn_hold"))
        XCTAssertTrue(monitor.isPendingFnDoubleTap)
        XCTAssertTrue(monitor.hasPendingFnDoubleTapTimer)

        let cancelsBeforeSyncIdle = cancelCount
        monitor.syncState(.idle)
        XCTAssertFalse(monitor.isPendingFnDoubleTap)
        XCTAssertFalse(monitor.hasPendingFnDoubleTapTimer)
        XCTAssertEqual(cancelCount, cancelsBeforeSyncIdle + 1)
        clock.advance(byMs: 400)
        scheduledCallbacks[syncTimerIdx]()
        XCTAssertEqual(actions, [.startDictation(trigger: "hotkey:fn_hold")])

        // 6. Long Fn hold (>= 180ms) immediately emits `.stopDictation` with no timer scheduled.
        actions.removeAll()
        let scheduledBeforeLongHold = scheduledDelays.count
        clock.advance(byMs: 500)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        clock.advance(byMs: 250)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        XCTAssertEqual(actions, [.startDictation(trigger: "hotkey:fn_hold"), .stopDictation])
        XCTAssertFalse(monitor.isPendingFnDoubleTap)
        XCTAssertFalse(monitor.hasPendingFnDoubleTapTimer)
        XCTAssertEqual(scheduledDelays.count, scheduledBeforeLongHold)

        // 7. `finishStart(isListening: false)` cancels pending timer when start fails.
        actions.removeAll()
        clock.advance(byMs: 500)
        monitor.beginStart()
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        clock.advance(byMs: 60)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        let failStartTimerIdx = scheduledCallbacks.count - 1
        let cancelsBeforeFailStart = cancelCount
        monitor.finishStart(isListening: false)
        XCTAssertFalse(monitor.isPendingFnDoubleTap)
        XCTAssertFalse(monitor.hasPendingFnDoubleTapTimer)
        XCTAssertEqual(cancelCount, cancelsBeforeFailStart + 1)
        clock.advance(byMs: 400)
        scheduledCallbacks[failStartTimerIdx]()
        XCTAssertEqual(actions, [.startDictation(trigger: "hotkey:fn_hold")])

        // 8. `stop()` cancels any pending timer and prevents stale callbacks from firing.
        actions.removeAll()
        clock.advance(byMs: 500)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        clock.advance(byMs: 60)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        let stopTimerIdx = scheduledCallbacks.count - 1
        let cancelsBeforeStop = cancelCount
        monitor.stop()
        XCTAssertFalse(monitor.isPendingFnDoubleTap)
        XCTAssertFalse(monitor.hasPendingFnDoubleTapTimer)
        XCTAssertEqual(cancelCount, cancelsBeforeStop + 1)
        clock.advance(byMs: 400)
        scheduledCallbacks[stopTimerIdx]()
        XCTAssertEqual(actions, [.startDictation(trigger: "hotkey:fn_hold")])

        // 9. Synchronous timerFactory firing does not leave a stale cancel handle behind.
        var syncActions: [LiveHotkeyAction] = []
        var syncCancelCount = 0
        let syncClock = ManualSpeakClock(initialMs: 1_000)
        let syncMonitor = LiveHotkeyMonitor(
            trustChecker: { true },
            eventTapInstaller: { true },
            timerFactory: { _, action in
                syncClock.advance(byMs: 350)
                action()
                return { syncCancelCount += 1 }
            }
        )
        XCTAssertTrue(syncMonitor.start(clock: syncClock, onAction: { syncActions.append($0) }))
        syncMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        syncClock.advance(byMs: 60)
        syncMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        XCTAssertEqual(syncActions, [.startDictation(trigger: "hotkey:fn_hold"), .cancelDictation])
        XCTAssertFalse(syncMonitor.isPendingFnDoubleTap)
        XCTAssertFalse(syncMonitor.hasPendingFnDoubleTapTimer)
        XCTAssertEqual(syncCancelCount, 1)
        syncMonitor.stop()
    }

    func testLiveHotkeyStateMachineTripleFnMeetingToggleAndProtection() {
        var machine = LiveHotkeyStateMachine(minHoldDurationMs: 180, doubleTapWindowMs: 350)

        // 1. Idle -> 3x short Fn starts meeting and ignores Tap 3 release.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 1_000),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 1_070),
            .none
        )
        XCTAssertTrue(machine.isPendingFnDoubleTap)
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 1_170),
            .none
        )
        XCTAssertTrue(machine.isLockedHandsFree)
        XCTAssertFalse(machine.isMeetingActive)

        // Periodic external listening sync must not wipe tap-2 hold or triple-tap eligibility.
        machine.syncExternalState(isListening: true, isMeetingActive: false)
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 1_240),
            .none
        )
        machine.syncExternalState(isListening: true, isMeetingActive: false)
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 1_350),
            .toggleMeeting(trigger: "hotkey:fn_triple")
        )
        XCTAssertTrue(machine.isMeetingActive)
        XCTAssertFalse(machine.isLockedHandsFree)

        // Releasing Tap 3 does not count as the first stop tap.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 1_410),
            .none
        )
        XCTAssertTrue(machine.isMeetingActive)

        // 2. Single Fn, Cmd+Shift+D, Esc, and modifier chords are ignored while meeting is active (Esc not swallowed).
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 2_000),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 2_060),
            .none
        )
        XCTAssertTrue(machine.isMeetingActive)

        XCTAssertEqual(
            machine.evaluateKeyDown(
                keyCode: LiveHotkeyStateMachine.escKeyCode,
                modifiers: [],
                isRepeat: false,
                nowMs: 2_100
            ),
            LiveHotkeyDecision(action: .none, shouldConsume: false)
        )
        XCTAssertEqual(
            machine.evaluateKeyDown(
                keyCode: LiveHotkeyStateMachine.dictationKeyCode,
                modifiers: [.command, .shift],
                isRepeat: false,
                nowMs: 2_150
            ),
            LiveHotkeyDecision(action: .none, shouldConsume: false)
        )
        XCTAssertTrue(machine.isMeetingActive)

        // 3. Stale gap (>350ms) and long hold (>=180ms) reset meeting tap count.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 4_000),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 4_060),
            .none
        )
        // Gap 440ms (>350ms) resets previous tap; this becomes tap 1 of a fresh sequence.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 4_500),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 4_560),
            .none
        )
        // Tap 2 of the fresh sequence must not stop the meeting.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 4_660),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 4_720),
            .none
        )
        // Long hold (200ms >= 180ms) on tap 3 resets progress instead of stopping.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 4_820),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 5_020),
            .none
        )
        XCTAssertTrue(machine.isMeetingActive)

        // 4. Meeting active -> 3x short Fn (including exact 350ms gap and periodic 50ms sync ticks) stops meeting.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 6_000),
            .none
        )
        machine.syncExternalState(isListening: true, isMeetingActive: true)
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 6_060),
            .none
        )
        machine.syncExternalState(isListening: true, isMeetingActive: true)
        // Exact boundary: 6_410 - 6_060 == 350ms.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 6_410),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 6_470),
            .none
        )
        machine.syncExternalState(isListening: true, isMeetingActive: true)
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 6_600),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 6_660),
            .toggleMeeting(trigger: "hotkey:fn_triple")
        )
        XCTAssertFalse(machine.isMeetingActive)

        // 5. Double-Fn where Tap 2 is held >= 180ms (400ms) does NOT arm triple-tap; 3rd tap stops dictation.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 7_000),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 7_060),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 7_160),
            .none
        )
        XCTAssertTrue(machine.isLockedHandsFree)
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 7_560),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 7_660),
            .stopDictation
        )
        XCTAssertFalse(machine.isLockedHandsFree)
        XCTAssertFalse(machine.isMeetingActive)

        // 6. Double-Fn short Tap 2 followed by stale Tap 3 (>350ms) stops dictation instead of starting meeting.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 8_000),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 8_060),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 8_160),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 8_220),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 8_600),
            .stopDictation
        )
        XCTAssertFalse(machine.isMeetingActive)

        // 6b. Interleaved keyDown or non-Fn modifier after Tap 2 clears triple-tap eligibility (3rd Fn stops dictation).
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 8_700),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 8_750),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 8_820),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 8_870),
            .none
        )
        XCTAssertEqual(
            machine.evaluateKeyDown(keyCode: 49, modifiers: [], isRepeat: false, nowMs: 8_910),
            LiveHotkeyDecision(action: .none, shouldConsume: false)
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 8_950),
            .stopDictation
        )
        XCTAssertFalse(machine.isMeetingActive)

        // 7. External state sync transitions cleanly into and out of meeting mode.
        machine.syncExternalState(isListening: true, isMeetingActive: true)
        XCTAssertTrue(machine.isMeetingActive)
        // Standalone modifier between meeting taps resets in-progress tap count.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 8_960),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 8_970),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: 56, modifiers: [.shift], nowMs: 8_980),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 8_985),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 8_990),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 8_992),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 8_995),
            .none
        )
        XCTAssertTrue(machine.isMeetingActive)
        XCTAssertEqual(
            machine.evaluateKeyDown(
                keyCode: LiveHotkeyStateMachine.escKeyCode,
                modifiers: [],
                isRepeat: false,
                nowMs: 9_000
            ),
            LiveHotkeyDecision(action: .none, shouldConsume: false)
        )
        machine.syncExternalState(isListening: true, isMeetingActive: false)
        XCTAssertFalse(machine.isMeetingActive)
        XCTAssertTrue(machine.isLockedHandsFree)
        machine.syncExternalState(isListening: false, isMeetingActive: false)
        XCTAssertFalse(machine.isLockedHandsFree)
        XCTAssertFalse(machine.isMeetingActive)
    }

    @MainActor
    func testLiveHotkeyMonitorTripleFnMeetingAndControlPromotion() throws {
        var cancelCount = 0
        let monitor = LiveHotkeyMonitor(
            trustChecker: { true },
            eventTapInstaller: { true },
            timerFactory: { _, _ in
                return { cancelCount += 1 }
            }
        )
        let clock = ManualSpeakClock(initialMs: 1_000)
        var actions: [LiveHotkeyAction] = []
        XCTAssertTrue(monitor.start(clock: clock, onAction: { actions.append($0) }))

        // Idle -> 3x short Fn starts meeting and cancels the pending double-tap timer.
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        clock.advance(byMs: 60)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        XCTAssertTrue(monitor.hasPendingFnDoubleTapTimer)
        clock.advance(byMs: 100)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        XCTAssertFalse(monitor.hasPendingFnDoubleTapTimer)
        XCTAssertEqual(cancelCount, 1)
        clock.advance(byMs: 60)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        clock.advance(byMs: 100)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        XCTAssertEqual(
            actions,
            [.startDictation(trigger: "hotkey:fn_hold"), .toggleMeeting(trigger: "hotkey:fn_triple")]
        )
        XCTAssertTrue(monitor.isMeetingActive)

        // In-flight meeting toggle ignores intermediate dictation syncState / failed startDictation until finishMeetingToggle reconciles.
        monitor.beginStart()
        monitor.beginMeetingToggle()
        monitor.syncState(.listening(rmsBands: [], elapsedMs: 50, activeTarget: "hotkey:fn_hold"), isMeetingActive: false)
        XCTAssertTrue(monitor.isMeetingActive)
        monitor.finishStart(isListening: false)
        XCTAssertTrue(monitor.isMeetingActive)
        monitor.finishMeetingToggle(isListening: true, isMeetingActive: true)
        XCTAssertTrue(monitor.isMeetingActive)

        // Tap 3 release + external meeting state sync + Esc/Cmd+Shift+D ignored without consuming.
        clock.advance(byMs: 60)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        monitor.syncState(.listening(rmsBands: [], elapsedMs: 100, activeTarget: "meeting:Local Meeting"), isMeetingActive: true)
        XCTAssertFalse(monitor.handleKeyDown(keyCode: LiveHotkeyStateMachine.escKeyCode, modifiers: [], isRepeat: false))
        XCTAssertFalse(monitor.handleKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift], isRepeat: false))
        XCTAssertEqual(actions.count, 2)

        // Meeting -> 3x short Fn stops meeting cleanly even across periodic syncState ticks,
        // and in-flight meeting stop resists stale meeting ticks until finishMeetingToggle reconciles.
        actions.removeAll()
        for _ in 0..<3 {
            clock.advance(byMs: 100)
            monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
            monitor.syncState(.listening(rmsBands: [], elapsedMs: 500, activeTarget: "meeting:Local Meeting"), isMeetingActive: true)
            clock.advance(byMs: 60)
            monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        }
        XCTAssertEqual(actions, [.toggleMeeting(trigger: "hotkey:fn_triple")])
        XCTAssertFalse(monitor.isMeetingActive)
        monitor.beginMeetingToggle()
        monitor.syncState(.listening(rmsBands: [], elapsedMs: 550, activeTarget: "meeting:Local Meeting"), isMeetingActive: true)
        XCTAssertFalse(monitor.isMeetingActive)
        monitor.finishMeetingToggle(isListening: false, isMeetingActive: false)
        XCTAssertFalse(monitor.isMeetingActive)

        // Syncing into meeting mode while pending Fn double-tap cancels pending timer.
        clock.advance(byMs: 500)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        clock.advance(byMs: 60)
        monitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        XCTAssertTrue(monitor.hasPendingFnDoubleTapTimer)
        monitor.syncState(.listening(rmsBands: [], elapsedMs: 0, activeTarget: "meeting:Local Meeting"), isMeetingActive: true)
        XCTAssertTrue(monitor.isMeetingActive)
        XCTAssertFalse(monitor.hasPendingFnDoubleTapTimer)
        monitor.stop()

        // Verify Tier 5 Control action reuse: speculative dictation -> speak.meeting_start promotion -> speak.meeting_stop
        // saves one meeting record, leaks zero dictation records, and keeps hard-mute continuous until stop.
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-triple-fn-mtg-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)

        let ctrlClock = ManualSpeakClock(initialMs: 1_000)
        let hardMute = HardMuteCoordinator(broker: NoopOverlayBroker(), clock: ctrlClock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(
            rootDirectory: tmpDir.appendingPathComponent("vault", isDirectory: true),
            encrypt: false,
            keyStore: InMemoryKeyStore()
        )
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: hardMute,
            audioSource: audio,
            asrEngine: FixtureASREngine(),
            clock: ctrlClock
        )
        _ = try controller.handleServiceCall(
            command: "speak.dictation_start",
            arguments: ["active_target": .string("hotkey:fn_hold"), "language": .string("en")]
        )
        XCTAssertTrue(controller.currentState.isListening)
        XCTAssertNil(controller.currentMeeting)
        XCTAssertTrue(hardMute.snapshot.isMuted)

        _ = try controller.handleServiceCall(
            command: "speak.meeting_start",
            arguments: ["title": .string("Local Meeting"), "language": .string("en")]
        )
        XCTAssertTrue(controller.currentState.isListening)
        XCTAssertNotNil(controller.currentMeeting)
        XCTAssertTrue(hardMute.snapshot.isMuted)
        XCTAssertEqual(vault.countRecords(kind: .dictation), 0)

        audio.feed(frame: AudioFrame(samples: [0.2, -0.3, 0.4, -0.2], sampleRateHz: 16_000))
        _ = try controller.handleServiceCall(command: "speak.meeting_stop", arguments: [:])
        XCTAssertNil(controller.currentMeeting)
        XCTAssertFalse(hardMute.snapshot.isMuted)
        XCTAssertEqual(vault.countRecords(kind: .dictation), 0)
        XCTAssertEqual(vault.countRecords(kind: .meeting), 1)
    }

    @MainActor
    func testDoneAutoResetSchedulerAndCopiedLabelRendering() {
        var scheduledDelays: [TimeInterval] = []
        var scheduledActions: [@MainActor () -> Void] = []
        var cancelCount = 0

        let scheduler = DoneAutoResetScheduler(delaySeconds: 1.8) { delay, action in
            scheduledDelays.append(delay)
            scheduledActions.append(action)
            return {
                cancelCount += 1
            }
        }

        var resetCount = 0
        scheduler.handleStateChange(.idle) { resetCount += 1 }
        scheduler.handleStateChange(.listening(rmsBands: [], elapsedMs: 100, activeTarget: nil)) { resetCount += 1 }
        XCTAssertFalse(scheduler.hasPendingReset)
        XCTAssertTrue(scheduledDelays.isEmpty)

        scheduler.handleStateChange(.done(charCount: 24, inserted: true)) { resetCount += 1 }
        XCTAssertTrue(scheduler.hasPendingReset)
        XCTAssertEqual(scheduledDelays, [1.8])
        scheduledActions[0]()
        XCTAssertEqual(resetCount, 1)
        XCTAssertFalse(scheduler.hasPendingReset)

        // Entering .done then starting .listening cancels the pending reset (even if stale timer fires).
        scheduler.handleStateChange(.done(charCount: 10, inserted: false)) { resetCount += 1 }
        XCTAssertTrue(scheduler.hasPendingReset)
        scheduler.handleStateChange(.listening(rmsBands: [], elapsedMs: 0, activeTarget: nil)) { resetCount += 1 }
        XCTAssertFalse(scheduler.hasPendingReset)
        XCTAssertGreaterThanOrEqual(cancelCount, 1)
        scheduledActions[1]()
        XCTAssertEqual(resetCount, 1)

        // Copied fallback label appears when inserted == false and charCount > 0.
        let layout = SpeakSkinLayout()
        let minimalCopied = NativeMinimalSkin().renderPrimitives(state: .done(charCount: 12, inserted: false), layout: layout)
        XCTAssertTrue(minimalCopied.contains {
            if case .text(_, _, _, _, let content, _, _, _, _, _) = $0 { return content == "Copied!" }
            return false
        })
        let minimalInserted = NativeMinimalSkin().renderPrimitives(state: .done(charCount: 12, inserted: true), layout: layout)
        XCTAssertTrue(minimalInserted.contains {
            if case .text(_, _, _, _, let content, _, _, _, _, _) = $0 { return content == "12 chars" }
            return false
        })
        let biomeCopied = PixelBiomeSkin().renderPrimitives(state: .done(charCount: 12, inserted: false), layout: layout)
        XCTAssertTrue(biomeCopied.contains {
            if case .text(_, _, _, _, let content, _, _, _, _, _) = $0 { return content == "COPIED!" }
            return false
        })
    }

    func testConfigHydrationAndLiveConfigChangedHotReloadOverRealUnixSocket() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-reload-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let sockPath = tmpDir.appendingPathComponent("owod.sock").path
        let vaultRoot = tmpDir.appendingPathComponent("products/speak", isDirectory: true)
        let lkgURL = vaultRoot.appendingPathComponent("lkg-config.json")

        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let configState = LockedConfigSnapshot(
            displayBiome: "ancient-temple",
            encrypt: true,
            computeUnits: "cpuAndNeuralEngine",
            overlayTTLMs: 20_000,
            nativeMinimalOnly: false
        )
        let serverErr = LockedStringBox()
        let serverDone = expectation(description: "mock owod handled startup hydration + config.changed hot reload")
        let inboundReady = DispatchSemaphore(value: 0)
        let outboundReady = DispatchSemaphore(value: 0)
        let stopOutbound = DispatchSemaphore(value: 0)

        // Connection 1 (inbound): hello -> config.get -> events.subscribe -> service.register -> push config.changed + events.event -> ping
        // Connection 2 (outbound): hello -> serve config.get hot-reload requests
        DispatchQueue.global().async {
            do {
                let inConn = try server.acceptVerified(timeoutMs: 5_000)
                defer { inConn.close() }

                // 1. inbound hello
                let env1 = try Self.readEnvelope(from: inConn)
                guard case .req(let id1, "hello", _) = env1 else {
                    throw OwoCtlError.invalidFrame("expected inbound hello")
                }
                try Self.writeEnvelope(.resOk(id: id1, result: Self.helloResultPayload(sessionId: "ses_0000000000000001")), to: inConn)

                // 2. inbound config.get (startup hydration)
                let env2 = try Self.readEnvelope(from: inConn)
                guard case .req(let id2, "config.get", _) = env2 else {
                    throw OwoCtlError.invalidFrame("expected startup config.get")
                }
                try Self.writeEnvelope(.resOk(id: id2, result: configState.wireResult()), to: inConn)

                // 3. inbound events.subscribe (config.changed)
                let env3 = try Self.readEnvelope(from: inConn)
                guard case .req(let id3, "events.subscribe", let p3) = env3,
                      case .array(let topics)? = p3["topics"],
                      topics.compactMap(\.stringValue).contains("config.changed")
                else {
                    throw OwoCtlError.invalidFrame("expected events.subscribe for config.changed")
                }
                try Self.writeEnvelope(.resOk(id: id3, result: [
                    "subscribed": .array([.string("config.changed")]),
                ]), to: inConn)

                // 4. inbound service.register
                let env4 = try Self.readEnvelope(from: inConn)
                guard case .req(let id4, "service.register", _) = env4 else {
                    throw OwoCtlError.invalidFrame("expected service.register")
                }
                try Self.writeEnvelope(.resOk(id: id4, result: [
                    "registered": .bool(true),
                    "service_id": .string("speak"),
                    "registry_rev": .int(1),
                ]), to: inConn)

                // Accept connection 2 (outbound) inside its own worker queue so UnixSocketStream never crosses closures.
                let outGroup = DispatchGroup()
                outGroup.enter()
                DispatchQueue.global().async {
                    defer { outGroup.leave() }
                    do {
                        let outConn = try server.acceptVerified(timeoutMs: 5_000)
                        defer { outConn.close() }
                        let outHello = try Self.readEnvelope(from: outConn)
                        guard case .req(let oid, "hello", _) = outHello else {
                            throw OwoCtlError.invalidFrame("expected outbound hello")
                        }
                        try Self.writeEnvelope(.resOk(id: oid, result: Self.helloResultPayload(sessionId: "ses_0000000000000002")), to: outConn)
                        outboundReady.signal()

                        // Handle two config.get hot-reload requests from outbound transport.
                        for _ in 0..<2 {
                            let req = try Self.readEnvelope(from: outConn)
                            guard case .req(let rid, "config.get", _) = req else {
                                throw OwoCtlError.invalidFrame("expected outbound config.get, got \(req)")
                            }
                            try Self.writeEnvelope(.resOk(id: rid, result: configState.wireResult()), to: outConn)
                        }
                        _ = stopOutbound.wait(timeout: .now() + 5.0)
                    } catch {
                        serverErr.set("outbound: \(error)")
                    }
                }

                _ = outboundReady.wait(timeout: .now() + 5.0)
                inboundReady.signal()

                func awaitStatus(reqID: UInt64) throws -> [String: JSONValue] {
                    for _ in 0..<16 {
                        let env = try Self.readEnvelope(from: inConn)
                        switch env {
                        case .resOk(let id, let result) where id == reqID:
                            return result
                        case .req(let pubID, "state.publish", _):
                            try Self.writeEnvelope(.resOk(id: pubID, result: ["ok": .bool(true)]), to: inConn)
                        default:
                            throw OwoCtlError.invalidFrame("expected resOk(\(reqID)), got \(env)")
                        }
                    }
                    throw OwoCtlError.invalidFrame("timed out awaiting resOk(\(reqID))")
                }

                // Mutate config #1: toggle encrypt=false, display.biome=slate-dark, overlay_ttl_ms=12000; push direct config.changed notify.
                configState.update(displayBiome: "slate-dark", encrypt: false, computeUnits: "cpuAndGPU", overlayTTLMs: 12_000, nativeMinimalOnly: false)
                try Self.writeEnvelope(.notify(
                    method: "config.changed",
                    seq: 1,
                    tsMs: 1_000,
                    params: ["changed_keys": .array([.string("speak.encrypt"), .string("display.biome")])]
                ), to: inConn)
                // FIFO barrier: speak.status must observe hot-reloaded encrypt=false & skin=native-minimal.
                try Self.writeEnvelope(.req(
                    id: 10,
                    method: "service.call",
                    params: ["service_id": .string("speak"), "action": .string("status"), "arguments": .object([:])]
                ), to: inConn)
                let status1 = try awaitStatus(reqID: 10)
                guard status1["encrypt"]?.boolValue == false, status1["skin"]?.stringValue == "native-minimal" else {
                    throw OwoCtlError.invalidFrame("unexpected status1 after config.changed: \(status1)")
                }

                // Mutate config #2: toggle encrypt=true, display.biome=cyber-arcade; push events.event notify with topic=config.changed.
                configState.update(displayBiome: "cyber-arcade", encrypt: true, computeUnits: "cpuAndNeuralEngine", overlayTTLMs: 25_000, nativeMinimalOnly: false)
                try Self.writeEnvelope(.notify(
                    method: "events.event",
                    seq: 2,
                    tsMs: 2_000,
                    params: [
                        "topic": .string("config.changed"),
                        "payload": .object(["changed_keys": .array([.string("speak.encrypt"), .string("display.biome")])]),
                    ]
                ), to: inConn)
                // FIFO barrier: speak.status must observe hot-reloaded encrypt=true.
                try Self.writeEnvelope(.req(
                    id: 12,
                    method: "service.call",
                    params: ["service_id": .string("speak"), "action": .string("status"), "arguments": .object([:])]
                ), to: inConn)
                let status2 = try awaitStatus(reqID: 12)
                guard status2["encrypt"]?.boolValue == true else {
                    throw OwoCtlError.invalidFrame("unexpected status2 after events.event config.changed: \(status2)")
                }

                stopOutbound.signal()
                outGroup.wait()
            } catch {
                serverErr.set("inbound: \(error)")
            }
            serverDone.fulfill()
        }

        let stack = try SpeakDaemonBootstrap.build(
            options: SpeakCLIOptions(),
            socketPath: sockPath,
            vaultRoot: vaultRoot,
            lkgConfigURL: lkgURL,
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmpDir.path]
        )
        defer { stack.close() }

        XCTAssertFalse(stack.isStandalone)
        // Verify runtime bootstrap selected live XPC helper (`SpeakXPCClient(mode: .liveXPC(...))`), NOT `.inProcess`!
        let xpcASR = try XCTUnwrap(stack.controller.asrEngine as? SpeakXPCClient)
        XCTAssertTrue(xpcASR.isLiveXPC)
        XCTAssertEqual(xpcASR.liveServiceName, SpeakXPCClient.defaultServiceName)
        XCTAssertEqual(stack.rmsShmSlot.mappedBytes, 4_096)

        // Startup hydration applied speak.encrypt=true, display.biome=ancient-temple (subject to compile-time guard), overlay_ttl_ms=20000.
        XCTAssertTrue(stack.controller.vault.isEncryptionEnabled)
        let expectedInitialSkin: SpeakSkinID = SpeakSkinGuard.isCompileTimeNativeMinimalOnly ? .nativeMinimal : .pixelBiome
        XCTAssertEqual(stack.skinRegistry.currentSkin.id, expectedInitialSkin)
        XCTAssertEqual(stack.controller.hardMute.currentLeaseConfig.ttlMs, 20_000)

        // Startup wrote 0600 LKG file.
        var lkgStat = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(lkgURL.path, &lkgStat), 0)
        XCTAssertEqual(lkgStat.st_mode & 0o777, 0o600)
        let initialLKG = try XCTUnwrap(try SpeakRuntimeConfig.loadLKG(from: lkgURL))
        XCTAssertTrue(initialLKG.encrypt)
        XCTAssertEqual(initialLKG.skin, "pixel-biome")

        let skinChanges = LockedSkinIDList()
        stack.dispatcher.onSkinChange = { skin in
            skinChanges.append(skin.id)
        }

        _ = inboundReady.wait(timeout: .now() + 5.0)
        let inbound = try XCTUnwrap(stack.inboundSession)
        try stack.dispatcher.serve(on: inbound, maxRequests: 2)

        wait(for: [serverDone], timeout: 5.0)
        XCTAssertNil(serverErr.get())

        XCTAssertEqual(skinChanges.items, [.nativeMinimal, expectedInitialSkin])
        XCTAssertTrue(stack.controller.vault.isEncryptionEnabled)
        XCTAssertEqual(stack.skinRegistry.currentSkin.id, expectedInitialSkin)
        XCTAssertEqual(stack.controller.hardMute.currentLeaseConfig.ttlMs, 25_000)

        let updatedLKG = try XCTUnwrap(try SpeakRuntimeConfig.loadLKG(from: lkgURL))
        XCTAssertTrue(updatedLKG.encrypt)
        XCTAssertEqual(updatedLKG.overlayTTLMs, 25_000)
        XCTAssertEqual(updatedLKG.skin, "pixel-biome")
    }

    func testBootstrapAutoHealsStaleSpeakSkinOnConnectAndSyncsDisplayBiomeOverControlPlane() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-stale-heal-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])

        let vaultRoot = tmpDir.appendingPathComponent("products/speak", isDirectory: true)
        let lkgURL = vaultRoot.appendingPathComponent("lkg-config.json")
        let sockPath = tmpDir.appendingPathComponent("owod.sock").path

        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let configState = LockedConfigSnapshot(
            displayBiome: "nord-clean",
            staleSpeakSkin: "pixel-biome",
            encrypt: false,
            computeUnits: "cpuAndNeuralEngine",
            overlayTTLMs: 20_000,
            nativeMinimalOnly: false
        )
        let healedEntries = LockedStringList()
        let outboundGlobalWrites = LockedStringList()
        let serverErr = LockedStringBox()
        let serverDone = expectation(description: "mock owod handled stale speak.skin auto-heal + display.biome sync")
        let inboundReady = DispatchSemaphore(value: 0)
        let outboundReady = DispatchSemaphore(value: 0)
        let stopOutbound = DispatchSemaphore(value: 0)

        DispatchQueue.global().async {
            do {
                let inConn = try server.acceptVerified(timeoutMs: 5_000)
                defer { inConn.close() }

                // 1. hello
                guard case .req(let id1, "hello", _) = try Self.readEnvelope(from: inConn) else {
                    throw OwoCtlError.invalidFrame("expected inbound hello")
                }
                try Self.writeEnvelope(.resOk(id: id1, result: Self.helloResultPayload(sessionId: "ses_0000000000000091")), to: inConn)

                // 2. config.get (returns display.biome="nord-clean" + stale speak.skin="pixel-biome")
                guard case .req(let id2, "config.get", _) = try Self.readEnvelope(from: inConn) else {
                    throw OwoCtlError.invalidFrame("expected startup config.get")
                }
                try Self.writeEnvelope(.resOk(id: id2, result: configState.wireResult()), to: inConn)

                // 3. events.subscribe
                guard case .req(let id3, "events.subscribe", _) = try Self.readEnvelope(from: inConn) else {
                    throw OwoCtlError.invalidFrame("expected events.subscribe")
                }
                try Self.writeEnvelope(.resOk(id: id3, result: ["subscribed": .array([.string("config.changed")])]), to: inConn)

                // 4. service.register
                guard case .req(let id4, "service.register", _) = try Self.readEnvelope(from: inConn) else {
                    throw OwoCtlError.invalidFrame("expected service.register")
                }
                try Self.writeEnvelope(.resOk(id: id4, result: [
                    "registered": .bool(true),
                    "service_id": .string("speak"),
                    "registry_rev": .int(1),
                ]), to: inConn)

                // 5. Auto-heal config.set clearing stale speak.skin -> "auto" after service.register!
                guard case .req(let id5, "config.set", let p5) = try Self.readEnvelope(from: inConn),
                      case .array(let entries)? = p5["entries"]
                else {
                    throw OwoCtlError.invalidFrame("expected stale speak.skin auto-heal config.set after service.register")
                }
                for item in entries {
                    if let key = item.objectValue?["key"]?.stringValue,
                       let val = item.objectValue?["value"]?.stringValue {
                        healedEntries.append("\(key)=\(val)")
                    }
                }
                configState.clearStaleSpeakSkin()
                try Self.writeEnvelope(.resOk(id: id5, result: ["ok": .bool(true)]), to: inConn)

                let outGroup = DispatchGroup()
                outGroup.enter()
                DispatchQueue.global().async {
                    defer { outGroup.leave() }
                    do {
                        let outConn = try server.acceptVerified(timeoutMs: 5_000)
                        defer { outConn.close() }
                        guard case .req(let oid, "hello", _) = try Self.readEnvelope(from: outConn) else {
                            throw OwoCtlError.invalidFrame("expected outbound hello")
                        }
                        try Self.writeEnvelope(.resOk(id: oid, result: Self.helloResultPayload(sessionId: "ses_0000000000000092")), to: outConn)
                        outboundReady.signal()

                        // Expect config.get (config.changed -> cyber-arcade), then outbound config.set from speak.skin_set("native-minimal").
                        for _ in 0..<2 {
                            let req = try Self.readEnvelope(from: outConn)
                            switch req {
                            case .req(let rid, "config.get", _):
                                try Self.writeEnvelope(.resOk(id: rid, result: configState.wireResult()), to: outConn)
                            case .req(let rid, "config.set", let cp):
                                if case .array(let setEntries)? = cp["entries"] {
                                    for item in setEntries {
                                        if let key = item.objectValue?["key"]?.stringValue,
                                           let val = item.objectValue?["value"]?.stringValue {
                                            outboundGlobalWrites.append("\(key)=\(val)")
                                        }
                                    }
                                }
                                try Self.writeEnvelope(.resOk(id: rid, result: ["ok": .bool(true)]), to: outConn)
                            default:
                                throw OwoCtlError.invalidFrame("unexpected outbound request: \(req)")
                            }
                        }
                        _ = stopOutbound.wait(timeout: .now() + 5.0)
                    } catch {
                        serverErr.set("outbound: \(error)")
                    }
                }

                _ = outboundReady.wait(timeout: .now() + 5.0)
                inboundReady.signal()

                func awaitReply(reqID: UInt64) throws -> [String: JSONValue] {
                    for _ in 0..<16 {
                        let env = try Self.readEnvelope(from: inConn)
                        switch env {
                        case .resOk(let id, let result) where id == reqID:
                            return result
                        case .req(let pubID, "state.publish", _):
                            try Self.writeEnvelope(.resOk(id: pubID, result: ["ok": .bool(true)]), to: inConn)
                        default:
                            throw OwoCtlError.invalidFrame("expected resOk(\(reqID)), got \(env)")
                        }
                    }
                    throw OwoCtlError.invalidFrame("timed out awaiting resOk(\(reqID))")
                }

                // Trigger config.changed switching global display.biome -> "cyber-arcade".
                configState.update(displayBiome: "cyber-arcade", encrypt: false, computeUnits: "cpuAndNeuralEngine", overlayTTLMs: 20_000, nativeMinimalOnly: false)
                try Self.writeEnvelope(.notify(
                    method: "config.changed",
                    seq: 1,
                    tsMs: 1_500,
                    params: ["changed_keys": .array([.string("display.biome")])]
                ), to: inConn)

                // Control-plane RPC speak.skin_set("native-minimal") must write global display.biome="slate-dark".
                try Self.writeEnvelope(.req(
                    id: 20,
                    method: "service.call",
                    params: [
                        "service_id": .string("speak"),
                        "action": .string("skin_set"),
                        "arguments": .object(["skin": .string("native-minimal")]),
                    ]
                ), to: inConn)
                let skinReply = try awaitReply(reqID: 20)
                guard skinReply["skin"]?.stringValue == "native-minimal",
                      skinReply["display_biome"]?.stringValue == "slate-dark"
                else {
                    throw OwoCtlError.invalidFrame("unexpected speak.skin_set reply: \(skinReply)")
                }

                stopOutbound.signal()
                outGroup.wait()
            } catch {
                serverErr.set("inbound: \(error)")
            }
            serverDone.fulfill()
        }

        let stack = try SpeakDaemonBootstrap.build(
            options: SpeakCLIOptions(),
            socketPath: sockPath,
            vaultRoot: vaultRoot,
            lkgConfigURL: lkgURL,
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmpDir.path]
        )
        defer { stack.close() }

        // Even though owod started with stale speak.skin="pixel-biome", global display.biome="nord-clean" won immediately!
        XCTAssertEqual(stack.skinRegistry.currentSkin.id, .nativeMinimal)
        XCTAssertEqual(stack.skinRegistry.currentPalette, .nordClean)
        XCTAssertEqual(stack.initialConfig.displayBiome, "nord-clean")
        XCTAssertNil(stack.initialConfig.skinOverride, "connect auto-heal cleared stale speak.skin")
        XCTAssertEqual(healedEntries.items, ["speak.skin=auto"])

        let savedLKG = try XCTUnwrap(try SpeakRuntimeConfig.loadLKG(from: lkgURL))
        XCTAssertNil(savedLKG.skinOverride)
        XCTAssertEqual(savedLKG.skin, "native-minimal")

        _ = inboundReady.wait(timeout: .now() + 5.0)
        let inbound = try XCTUnwrap(stack.inboundSession)
        try stack.dispatcher.serve(on: inbound, maxRequests: 1)

        wait(for: [serverDone], timeout: 5.0)
        XCTAssertNil(serverErr.get())
        XCTAssertEqual(outboundGlobalWrites.items, ["display.biome=slate-dark"])
        XCTAssertEqual(stack.skinRegistry.currentSkin.id, .nativeMinimal)
    }

    func testReconnectAutoHealsStaleSpeakSkinRecoversRemoteErrorAndFailsClosedOnTransportDrop() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-reconnect-heal-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])

        let vaultRoot = tmpDir.appendingPathComponent("products/speak", isDirectory: true)
        let lkgURL = vaultRoot.appendingPathComponent("lkg-config.json")
        let sockPath = tmpDir.appendingPathComponent("owod.sock").path

        // Start standalone with a dirty standalone setting (`speak.position=top`) before owod comes up.
        let initialDirty = try SpeakRuntimeConfig.defaultConfig.updatingSpeakSetting(
            key: "speak.position",
            value: .string("top"),
            markStandaloneDirty: true
        )
        try SpeakRuntimeConfig.saveLKG(initialDirty, to: lkgURL)

        let warnings = LockedStringList()
        let stack = try SpeakDaemonBootstrap.build(
            options: SpeakCLIOptions(),
            socketPath: sockPath,
            vaultRoot: vaultRoot,
            lkgConfigURL: lkgURL,
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmpDir.path],
            onStartupWarning: { warnings.append($0) }
        )
        defer { stack.close() }
        XCTAssertTrue(stack.isStandalone)

        // Bring up mock owod:
        // Round 1 (reconnect): accepts standalone seed (`speak.position=top`), rejects `speak.skin=auto` with remoteError -> recovers cleanly!
        // Round 2 (reconnect after detach): accepts `speak.skin=auto` -> heals cleanly, then Studio `applyGlobalDisplayBiome("paper-light")` writes over outbound!
        // Round 3 (reconnect after detach): drops inbound socket (EOF) during `speak.skin=auto` heal -> connectSessions fails closed (does NOT swallow transport error)!
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let seededKeys = LockedStringList()
        let healedWrites = LockedStringList()
        let outboundWrites = LockedStringList()
        let serverErr = LockedStringBox()
        let serverDone = expectation(description: "mock owod handled 3 reconnect rounds")

        let configState = LockedConfigSnapshot(
            displayBiome: "nord-clean",
            staleSpeakSkin: "pixel-biome",
            encrypt: false,
            computeUnits: "cpuAndNeuralEngine",
            overlayTTLMs: 20_000,
            nativeMinimalOnly: false
        )

        DispatchQueue.global().async {
            do {
                func handshakeInbound(conn: UnixSocketStream, sessionID: String) throws {
                    guard case .req(let id1, "hello", _) = try Self.readEnvelope(from: conn) else {
                        throw OwoCtlError.invalidFrame("expected hello")
                    }
                    try Self.writeEnvelope(.resOk(id: id1, result: Self.helloResultPayload(sessionId: sessionID)), to: conn)
                    guard case .req(let id2, "config.get", _) = try Self.readEnvelope(from: conn) else {
                        throw OwoCtlError.invalidFrame("expected config.get")
                    }
                    try Self.writeEnvelope(.resOk(id: id2, result: configState.wireResult()), to: conn)
                    guard case .req(let id3, "events.subscribe", _) = try Self.readEnvelope(from: conn) else {
                        throw OwoCtlError.invalidFrame("expected events.subscribe")
                    }
                    try Self.writeEnvelope(.resOk(id: id3, result: ["subscribed": .array([.string("config.changed")])]), to: conn)
                    guard case .req(let id4, "service.register", _) = try Self.readEnvelope(from: conn) else {
                        throw OwoCtlError.invalidFrame("expected service.register")
                    }
                    try Self.writeEnvelope(.resOk(id: id4, result: [
                        "registered": .bool(true),
                        "service_id": .string("speak"),
                        "registry_rev": .int(1),
                    ]), to: conn)
                }

                // --- Round 1: seed succeeds, separate stale speak.skin heal gets remoteError (must NOT lose seed!) ---
                let in1 = try server.acceptVerified(timeoutMs: 5_000)
                try handshakeInbound(conn: in1, sessionID: "ses_0000000000000101")
                guard case .req(let s1, "config.set", let sp1) = try Self.readEnvelope(from: in1),
                      case .array(let seedArr)? = sp1["entries"]
                else {
                    throw OwoCtlError.invalidFrame("expected standalone seed config.set")
                }
                for item in seedArr {
                    if let k = item.objectValue?["key"]?.stringValue, let v = item.objectValue?["value"]?.stringValue {
                        seededKeys.append("\(k)=\(v)")
                    }
                }
                try Self.writeEnvelope(.resOk(id: s1, result: ["ok": .bool(true)]), to: in1)

                guard case .req(let h1, "config.set", _) = try Self.readEnvelope(from: in1) else {
                    throw OwoCtlError.invalidFrame("expected separate stale speak.skin heal config.set")
                }
                try Self.writeEnvelope(.resErr(
                    id: h1,
                    error: ErrorObject(code: .invalidParams, message: "deprecated speak.skin rejected", retryable: false)
                ), to: in1)

                let out1 = try server.acceptVerified(timeoutMs: 5_000)
                guard case .req(let o1, "hello", _) = try Self.readEnvelope(from: out1) else {
                    throw OwoCtlError.invalidFrame("expected outbound hello 1")
                }
                try Self.writeEnvelope(.resOk(id: o1, result: Self.helloResultPayload(sessionId: "ses_0000000000000102")), to: out1)
                in1.close()
                out1.close()

                // --- Round 2: reconnect auto-heals speak.skin=auto cleanly, then accepts outbound display.biome write ---
                let in2 = try server.acceptVerified(timeoutMs: 5_000)
                defer { in2.close() }
                try handshakeInbound(conn: in2, sessionID: "ses_0000000000000103")
                guard case .req(let h2, "config.set", let hp2) = try Self.readEnvelope(from: in2),
                      case .array(let healArr)? = hp2["entries"]
                else {
                    throw OwoCtlError.invalidFrame("expected round 2 speak.skin heal config.set")
                }
                for item in healArr {
                    if let k = item.objectValue?["key"]?.stringValue, let v = item.objectValue?["value"]?.stringValue {
                        healedWrites.append("\(k)=\(v)")
                    }
                }
                configState.clearStaleSpeakSkin()
                try Self.writeEnvelope(.resOk(id: h2, result: ["ok": .bool(true)]), to: in2)

                let out2 = try server.acceptVerified(timeoutMs: 5_000)
                defer { out2.close() }
                guard case .req(let o2, "hello", _) = try Self.readEnvelope(from: out2) else {
                    throw OwoCtlError.invalidFrame("expected outbound hello 2")
                }
                try Self.writeEnvelope(.resOk(id: o2, result: Self.helloResultPayload(sessionId: "ses_0000000000000104")), to: out2)
                guard case .req(let m2, "config.set", let mp2) = try Self.readEnvelope(from: out2),
                      case .array(let modeArr)? = mp2["entries"]
                else {
                    throw OwoCtlError.invalidFrame("expected outbound display.biome config.set")
                }
                for item in modeArr {
                    if let k = item.objectValue?["key"]?.stringValue, let v = item.objectValue?["value"]?.stringValue {
                        outboundWrites.append("\(k)=\(v)")
                    }
                }
                try Self.writeEnvelope(.resOk(id: m2, result: ["ok": .bool(true)]), to: out2)

                // --- Round 3: transport EOF during stale speak.skin heal must fail closed ---
                let in3 = try server.acceptVerified(timeoutMs: 5_000)
                // Re-introduce stale speak.skin for round 3 transport-failure verification.
                let staleState3 = LockedConfigSnapshot(
                    displayBiome: "slate-dark",
                    staleSpeakSkin: "pixel-biome",
                    encrypt: false,
                    computeUnits: "cpuAndNeuralEngine",
                    overlayTTLMs: 20_000,
                    nativeMinimalOnly: false
                )
                guard case .req(let r3_1, "hello", _) = try Self.readEnvelope(from: in3) else {
                    throw OwoCtlError.invalidFrame("expected round 3 hello")
                }
                try Self.writeEnvelope(.resOk(id: r3_1, result: Self.helloResultPayload(sessionId: "ses_0000000000000105")), to: in3)
                guard case .req(let r3_2, "config.get", _) = try Self.readEnvelope(from: in3) else {
                    throw OwoCtlError.invalidFrame("expected round 3 config.get")
                }
                try Self.writeEnvelope(.resOk(id: r3_2, result: staleState3.wireResult()), to: in3)
                guard case .req(let r3_3, "events.subscribe", _) = try Self.readEnvelope(from: in3) else {
                    throw OwoCtlError.invalidFrame("expected round 3 events.subscribe")
                }
                try Self.writeEnvelope(.resOk(id: r3_3, result: ["subscribed": .array([.string("config.changed")])]), to: in3)
                guard case .req(let r3_4, "service.register", _) = try Self.readEnvelope(from: in3) else {
                    throw OwoCtlError.invalidFrame("expected round 3 service.register")
                }
                try Self.writeEnvelope(.resOk(id: r3_4, result: [
                    "registered": .bool(true),
                    "service_id": .string("speak"),
                    "registry_rev": .int(1),
                ]), to: in3)
                _ = try Self.readEnvelope(from: in3) // read heal config.set, then drop connection (EOF)!
                in3.close()
            } catch {
                serverErr.set("server: \(error)")
            }
            serverDone.fulfill()
        }

        // Round 1: reconnect succeeds despite remoteError on speak.skin heal, AND standalone seed succeeded!
        var machine = ReconnectMachine(seed: 1)
        _ = try stack.reconnectToOwod(machine: &machine)
        XCTAssertEqual(seededKeys.items, ["speak.position=top"])
        XCTAssertEqual(stack.dispatcher.latestConfig.skin, "native-minimal")
        XCTAssertEqual(stack.dispatcher.latestConfig.skinOverride, "pixel-biome")
        XCTAssertTrue(warnings.items.contains { $0.contains("clear stale speak.skin") })

        // Round 2: detach + reconnect auto-heals speak.skin=auto cleanly, and Studio applyGlobalDisplayBiome writes over outbound!
        stack.detachSessions()
        XCTAssertTrue(stack.isStandalone)
        _ = try stack.reconnectToOwod(machine: &machine)
        XCTAssertEqual(healedWrites.items, ["speak.skin=auto"])
        XCTAssertNil(stack.dispatcher.latestConfig.skinOverride)
        _ = try stack.dispatcher.applyGlobalDisplayBiome("paper-light")
        XCTAssertEqual(outboundWrites.items, ["display.biome=paper-light"])

        // Round 3: detach + reconnect fails closed on transport EOF during heal (does NOT return a dead inbound socket).
        stack.detachSessions()
        XCTAssertThrowsError(try stack.reconnectToOwod(machine: &machine)) { err in
            guard case OwoCtlError.invalidFrame(let msg) = err else {
                XCTFail("expected OwoCtlError.invalidFrame(EOF) on dropped heal socket, got \(err)")
                return
            }
            XCTAssertTrue(msg.contains("EOF"))
        }
        XCTAssertTrue(stack.isStandalone, "failed reconnect must keep stack detached")

        wait(for: [serverDone], timeout: 5.0)
        XCTAssertNil(serverErr.get())
    }

    func testStandaloneLKGFallbackAndFailClosedSocketTamperGuard() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-lkg-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])

        let vaultRoot = tmpDir.appendingPathComponent("products/speak", isDirectory: true)
        let lkgURL = vaultRoot.appendingPathComponent("lkg-config.json")
        let missingSockPath = tmpDir.appendingPathComponent("run/owod.sock").path

        // Seed verified 0600 LKG config.
        let seeded = SpeakRuntimeConfig(
            skin: "pixel-biome",
            encrypt: true,
            computeUnits: "cpuAndGPU",
            overlayTTLMs: 18_000,
            nativeMinimalOnly: false
        )
        try SpeakRuntimeConfig.saveLKG(seeded, to: lkgURL)

        // 1. Missing owod.sock (ENOENT) -> standalone fallback loads verified 0600 LKG without failing!
        let standalone = try SpeakDaemonBootstrap.build(
            options: SpeakCLIOptions(),
            socketPath: missingSockPath,
            vaultRoot: vaultRoot,
            lkgConfigURL: lkgURL,
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmpDir.path]
        )
        defer { standalone.close() }

        XCTAssertTrue(standalone.isStandalone)
        XCTAssertNil(standalone.inboundSession)
        XCTAssertNil(standalone.outboundSession)
        // Verify standalone runtime stack ALSO defaults to `.liveXPC` (with `.inProcess` reserved for explicit test injection).
        let standaloneXPC = try XCTUnwrap(standalone.controller.asrEngine as? SpeakXPCClient)
        XCTAssertTrue(standaloneXPC.isLiveXPC)
        XCTAssertEqual(standaloneXPC.liveServiceName, SpeakXPCClient.defaultServiceName)
        XCTAssertTrue(standalone.controller.vault.isEncryptionEnabled)
        let expectedSkin: SpeakSkinID = SpeakSkinGuard.isCompileTimeNativeMinimalOnly ? .nativeMinimal : .pixelBiome
        XCTAssertEqual(standalone.skinRegistry.currentSkin.id, expectedSkin)
        XCTAssertEqual(standalone.controller.hardMute.currentLeaseConfig.ttlMs, 18_000)

        // Explicit test injection via `asrEngineFactory` permits `.inProcess` for deterministic unit tests.
        let injectedStack = try SpeakDaemonBootstrap.build(
            options: SpeakCLIOptions(),
            socketPath: missingSockPath,
            vaultRoot: vaultRoot,
            lkgConfigURL: lkgURL,
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmpDir.path],
            asrEngineFactory: { cfg in
                SpeakXPCClient(
                    mode: .inProcess(SpeakXPCWorker(engine: FixtureASREngine(computeUnitsName: cfg.computeUnits))),
                    computeUnitsName: cfg.computeUnits
                )
            }
        )
        defer { injectedStack.close() }
        let injectedXPC = try XCTUnwrap(injectedStack.controller.asrEngine as? SpeakXPCClient)
        XCTAssertFalse(injectedXPC.isLiveXPC)

        // Standalone broker permits local dictation lifecycle cleanly without owod.
        let lease = try standalone.controller.startDictation(activeTarget: "standalone:test")
        XCTAssertEqual(lease.tier, 3)
        XCTAssertEqual(lease.ttlMs, 18_000)
        standalone.controller.cancelDictation()

        // 2. Fail-closed tamper guard: symlinked owod.sock MUST throw OwoCtlError.symlinkRefused (NOT fallback).
        let runDir = tmpDir.appendingPathComponent("run", isDirectory: true)
        try FileManager.default.createDirectory(at: runDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        let symlinkSock = runDir.appendingPathComponent("owod.sock").path
        try FileManager.default.createSymbolicLink(atPath: symlinkSock, withDestinationPath: "/tmp/evil.sock")
        XCTAssertThrowsError(try SpeakDaemonBootstrap.build(
            options: SpeakCLIOptions(),
            socketPath: symlinkSock,
            vaultRoot: vaultRoot,
            lkgConfigURL: lkgURL,
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmpDir.path]
        )) { err in
            guard case OwoCtlError.symlinkRefused = err else {
                return XCTFail("expected symlinkRefused for symlinked owod.sock, got \(err)")
            }
        }
        try FileManager.default.removeItem(atPath: symlinkSock)

        // 3. Fail-closed tamper guard: mode 0666 owod.sock MUST throw OwoCtlError.insecurePermissions (NOT fallback).
        let badServer = try UnixSocketListener.bind(path: symlinkSock)
        defer { badServer.close() }
        XCTAssertEqual(Darwin.chmod(symlinkSock, 0o666), 0)
        XCTAssertThrowsError(try SpeakDaemonBootstrap.build(
            options: SpeakCLIOptions(),
            socketPath: symlinkSock,
            vaultRoot: vaultRoot,
            lkgConfigURL: lkgURL,
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmpDir.path]
        )) { err in
            guard case OwoCtlError.insecurePermissions = err else {
                return XCTFail("expected insecurePermissions for 0666 owod.sock, got \(err)")
            }
        }
    }

    func testWindowModeDefaultsToLiveAudioAndReconnectMachineRecoversAndHaltsOnSecurityError() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-reconn-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])

        let vaultRoot = tmpDir.appendingPathComponent("products/speak", isDirectory: true)
        let lkgURL = vaultRoot.appendingPathComponent("lkg-config.json")
        let sockPath = tmpDir.appendingPathComponent("run/owod.sock").path

        // 1. Bare `--window` defaults to AVAudioEngineCaptureSource + AppleOnDeviceASREngine.
        let windowOpts = try SpeakCLIOptions.parse(["owo-speak", "--window"])
        let windowStack = try SpeakDaemonBootstrap.build(
            options: windowOpts,
            socketPath: sockPath,
            vaultRoot: vaultRoot,
            lkgConfigURL: lkgURL,
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmpDir.path]
        )
        defer { windowStack.close() }
        XCTAssertTrue(windowStack.controller.audioSource is AVAudioEngineCaptureSource)
        XCTAssertTrue(windowStack.controller.asrEngine is AppleOnDeviceASREngine)

        // `--window --fixture-audio` switches back to deterministic FixtureAudioCaptureSource + SpeakXPCClient.
        let fixtureOpts = try SpeakCLIOptions.parse(["owo-speak", "--window", "--fixture-audio"])
        let fixtureStack = try SpeakDaemonBootstrap.build(
            options: fixtureOpts,
            socketPath: sockPath,
            vaultRoot: vaultRoot,
            lkgConfigURL: lkgURL,
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmpDir.path]
        )
        defer { fixtureStack.close() }
        XCTAssertTrue(fixtureStack.controller.audioSource is FixtureAudioCaptureSource)
        XCTAssertTrue(fixtureStack.controller.asrEngine is SpeakXPCClient)

        // 2. ReconnectMachine reconnects when owod restarts on the same socket path.
        func runMockOwodOneShot(sessionId: String, rev: Int64, done: XCTestExpectation, errBox: LockedStringBox) throws -> UnixSocketListener {
            let listener = try UnixSocketListener.bind(path: sockPath)
            DispatchQueue.global().async {
                do {
                    let inConn = try listener.acceptVerified(timeoutMs: 5_000)
                    defer { inConn.close() }
                    let env1 = try Self.readEnvelope(from: inConn)
                    guard case .req(let id1, "hello", _) = env1 else { throw OwoCtlError.invalidFrame("expected hello") }
                    try Self.writeEnvelope(.resOk(id: id1, result: Self.helloResultPayload(sessionId: sessionId)), to: inConn)

                    let env2 = try Self.readEnvelope(from: inConn)
                    guard case .req(let id2, "config.get", _) = env2 else { throw OwoCtlError.invalidFrame("expected config.get") }
                    try Self.writeEnvelope(.resOk(id: id2, result: [
                        "config_rev": .int(rev),
                        "file": .string("config"),
                        "config": .object([:]),
                    ]), to: inConn)

                    let env3 = try Self.readEnvelope(from: inConn)
                    guard case .req(let id3, "events.subscribe", _) = env3 else { throw OwoCtlError.invalidFrame("expected events.subscribe") }
                    try Self.writeEnvelope(.resOk(id: id3, result: ["subscribed": .array([.string("config.changed")])]), to: inConn)

                    let env4 = try Self.readEnvelope(from: inConn)
                    guard case .req(let id4, "service.register", _) = env4 else { throw OwoCtlError.invalidFrame("expected service.register") }
                    try Self.writeEnvelope(.resOk(id: id4, result: [
                        "registered": .bool(true),
                        "service_id": .string("speak"),
                        "registry_rev": .int(rev),
                    ]), to: inConn)

                    let outConn = try listener.acceptVerified(timeoutMs: 5_000)
                    defer { outConn.close() }
                    let outHello = try Self.readEnvelope(from: outConn)
                    guard case .req(let oid, "hello", _) = outHello else { throw OwoCtlError.invalidFrame("expected outbound hello") }
                    try Self.writeEnvelope(.resOk(id: oid, result: Self.helloResultPayload(sessionId: "ses_00000000000000ff")), to: outConn)
                    let ui = try listener.acceptVerified(timeoutMs: 5_000)
                    defer { ui.close() }
                    guard case .req(let helloID, "hello", let hello) = try Self.readEnvelope(from: ui),
                          hello["role"] == .string("client") else {
                        throw OwoCtlError.invalidFrame("expected independent UI client")
                    }
                    try Self.writeEnvelope(.resOk(id: helloID, result: Self.helloResultPayload(sessionId: "ses_00000000000000fe")), to: ui)
                    guard case .req(let callID, "service.call", let params) = try Self.readEnvelope(from: ui),
                          params["service_id"] == .string("speak"), params["action"] == .string("dictation_list") else {
                        throw OwoCtlError.invalidFrame("expected Speak list action")
                    }
                    try Self.writeEnvelope(.resOk(id: callID, result: ["records": .array([]), "revision": .int(rev)]), to: ui)

                } catch {
                    errBox.set(String(describing: error))
                }
                done.fulfill()
            }
            return listener
        }

        let err1 = LockedStringBox()
        let done1 = expectation(description: "mock owod #1 completed")
        let server1 = try runMockOwodOneShot(sessionId: "ses_0000000000000001", rev: 1, done: done1, errBox: err1)
        var machine = ReconnectMachine(config: BackoffConfig(initialMs: 10, maxMs: 50, jitterPct: 0), seed: 42)

        let actions = SpeakUIActions(stack: windowStack)
        let conn1 = try windowStack.reconnectToOwod(socketPath: sockPath, machine: &machine)
        XCTAssertEqual(conn1.hello.sessionId, "ses_0000000000000001")
        XCTAssertEqual(conn1.registration.registryRev, 1)
        XCTAssertEqual(machine.state, .connected)
        XCTAssertEqual(try actions.call("dictation_list")["revision"]?.intValue, 1)
        wait(for: [done1], timeout: 5.0)
        XCTAssertNil(err1.get())
        server1.close()
        windowStack.detachSessions()

        // Simulate disconnect failure -> backoff -> owod #2 comes back -> reconnects cleanly!
        let delayMs = machine.onFailure()
        XCTAssertEqual(delayMs, 10)
        if case .waitingBackoff(let attempt, _) = machine.state {
            XCTAssertEqual(attempt, 1)
        } else {
            XCTFail("expected waitingBackoff, got \(machine.state)")
        }

        let err2 = LockedStringBox()
        let done2 = expectation(description: "mock owod #2 completed")
        let server2 = try runMockOwodOneShot(sessionId: "ses_0000000000000002", rev: 2, done: done2, errBox: err2)
        defer { server2.close() }
        let conn2 = try windowStack.reconnectToOwod(socketPath: sockPath, machine: &machine)
        XCTAssertEqual(conn2.hello.sessionId, "ses_0000000000000002")
        XCTAssertEqual(conn2.registration.registryRev, 2)
        XCTAssertEqual(machine.state, .connected)
        XCTAssertEqual(machine.attempt, 0)
        XCTAssertEqual(try actions.call("dictation_list")["revision"]?.intValue, 2)
        wait(for: [done2], timeout: 5.0)
        XCTAssertNil(err2.get())

        // 3. Security violation (0666 socket) transitions ReconnectMachine into terminal `.securityHalted` (zero retry).
        windowStack.detachSessions()
        XCTAssertEqual(Darwin.chmod(sockPath, 0o666), 0)
        XCTAssertThrowsError(try windowStack.reconnectToOwod(socketPath: sockPath, machine: &machine))
        XCTAssertTrue(machine.isSecurityHalted)
    }

    func testDetachedDispatchFromMainActorAvoidsSwift6MainActorTrap() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-detached-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let clock = ManualSpeakClock(initialMs: 1_000)
        let hardMute = HardMuteCoordinator(broker: NoopOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(
            rootDirectory: tmpDir.appendingPathComponent("vault", isDirectory: true),
            encrypt: false,
            keyStore: InMemoryKeyStore()
        )
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: hardMute,
            audioSource: audio,
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        let skinRegistry = SpeakSkinRegistry(initialSkin: "native-minimal")
        let injector = SpeakInputInjector(controller: controller, skinRegistry: skinRegistry, fixtureAudio: audio, manualClock: clock)
        let dispatcher = SpeakServiceDispatcher(controller: controller, skinRegistry: skinRegistry, injector: injector)

        let actionQueue = DispatchQueue(label: "dev.owo-workshop.owo-speak.test-detached-actions")
        let tickExpectation = expectation(description: "non-main repeating timer fires without SIGTRAP")
        let actionExpectation = expectation(description: "non-main async action runs off main thread")
        let threadExpectation = expectation(description: "detached thread runs off main thread")
        let stateBridgeExpectation = expectation(description: "background state callback bridges to MainActor")
        let skinBridgeExpectation = expectation(description: "background skin callback bridges to MainActor")

        let offMainFlags = LockedBoolFlags()
        let mainActorFlags = LockedBoolFlags()
        let actionError = LockedStringBox()
        var timer: DispatchSourceTimer?
        defer { timer?.cancel() }

        MainActor.assumeIsolated {
            timer = SpeakDetachedDispatch.makeRepeatingTimer(on: actionQueue, intervalMs: 10) {
                offMainFlags.record(key: "timer", value: !Thread.isMainThread)
                if offMainFlags.markOnce(key: "timerFulfilled") {
                    tickExpectation.fulfill()
                }
            }

            controller.onStateChange = SpeakDetachedDispatch.bridgeToMainActor {
                mainActorFlags.record(key: "state", value: Thread.isMainThread)
                if mainActorFlags.markOnce(key: "stateFulfilled") {
                    stateBridgeExpectation.fulfill()
                }
            }

            dispatcher.onSkinChange = SpeakDetachedDispatch.bridgeToMainActor {
                mainActorFlags.record(key: "skin", value: Thread.isMainThread)
                skinBridgeExpectation.fulfill()
            }

            SpeakDetachedDispatch.async(on: actionQueue) {
                offMainFlags.record(key: "async", value: !Thread.isMainThread)
                do {
                    _ = try controller.startDictation(activeTarget: "test:detached")
                    controller.cancelDictation()
                    _ = try dispatcher.dispatchRequest(method: "speak.skin_set", params: ["skin": .string("native-minimal")])
                } catch {
                    actionError.set(String(describing: error))
                }
                actionExpectation.fulfill()
            }

            SpeakDetachedDispatch.startThread(name: "dev.owo-workshop.owo-speak.test-detached-thread") {
                offMainFlags.record(key: "thread", value: !Thread.isMainThread)
                threadExpectation.fulfill()
            }
        }

        wait(
            for: [tickExpectation, actionExpectation, threadExpectation, stateBridgeExpectation, skinBridgeExpectation],
            timeout: 5.0
        )
        timer?.cancel()
        actionQueue.sync {}
        controller.onStateChange = nil
        dispatcher.onSkinChange = nil

        XCTAssertNil(actionError.get())
        XCTAssertEqual(offMainFlags.value(for: "timer"), true)
        XCTAssertEqual(offMainFlags.value(for: "async"), true)
        XCTAssertEqual(offMainFlags.value(for: "thread"), true)
        XCTAssertEqual(mainActorFlags.value(for: "state"), true)
        XCTAssertEqual(mainActorFlags.value(for: "skin"), true)
    }

    func testAll10FunBiomesAnd4BoringPalettesTokensLayoutInvariantAndCenteredGlyphs() throws {
        XCTAssertEqual(SpeakBiomeID.allCases.count, 10)
        XCTAssertEqual(SpeakBoringPaletteID.allCases.count, 4)

        // Verify exact RGB parity with owo-core/crates/owo-mux/src/palette.rs.
        let temple = SpeakThemeTokens.fun(.ancientTemple)
        XCTAssertEqual(temple.panel, RGBA8Color(r: 0x1F, g: 0x19, b: 0x15))
        XCTAssertEqual(temple.accent, RGBA8Color(r: 0xFF, g: 0x9F, b: 0x1C))
        XCTAssertEqual(temple.accent2, RGBA8Color(r: 0x84, g: 0xCC, b: 0x16))

        let sakura = SpeakThemeTokens.fun(.sakuraShrine)
        XCTAssertEqual(sakura.panel, RGBA8Color(r: 0x24, g: 0x14, b: 0x1B))
        XCTAssertEqual(sakura.accent, RGBA8Color(r: 0xF4, g: 0x72, b: 0xB6))

        let arcade = SpeakThemeTokens.fun(.cyberArcade)
        XCTAssertEqual(arcade.borderPx, 3.0)
        XCTAssertEqual(arcade.accent, RGBA8Color(r: 0xE8, g: 0x79, b: 0xF9))

        let paper = SpeakThemeTokens.boring(.paperLight)
        XCTAssertEqual(paper.panel, RGBA8Color(r: 0xFF, g: 0xFF, b: 0xFF))
        XCTAssertEqual(paper.accent, RGBA8Color(r: 0x25, g: 0x63, b: 0xEB))
        XCTAssertTrue(paper.isLight)

        let canonicalLayout = SpeakSkinLayout()
        let listening = SpeakState.listening(
            rmsBands: [0.22, 0.48, 0.76, 0.92, 0.68, 0.54, 0.36, 0.20],
            elapsedMs: 1_800,
            activeTarget: "OwO Mux"
        )

        var funHashes = Set<String>()
        for biome in SpeakBiomeID.allCases {
            let skin = PixelBiomeSkin(biome: biome)
            let (png, layout, _) = try SpeakOffscreenRenderer.renderPNGBytes(skin: skin, state: listening)
            XCTAssertEqual(layout.allRects, canonicalLayout.allRects)
            let hash = SHA256.hash(data: png).map { String(format: "%02x", $0) }.joined()
            funHashes.insert(hash)

            let prims = skin.renderPrimitives(state: listening, layout: layout, phaseMs: 0)
            XCTAssertTrue(prims.contains {
                if case .text(_, _, _, _, "X", _, true, true, .center, _) = $0 { return true }
                return false
            }, "PixelBiomeSkin(\(biome.rawValue)) must center cancel 'X' glyph")
        }
        XCTAssertEqual(funHashes.count, 10, "All 10 Fun biomes must produce distinct rendered PNGs")

        var boringHashes = Set<String>()
        for palette in SpeakBoringPaletteID.allCases {
            let skin = NativeMinimalSkin(palette: palette)
            let (png, layout, _) = try SpeakOffscreenRenderer.renderPNGBytes(skin: skin, state: listening)
            XCTAssertEqual(layout.allRects, canonicalLayout.allRects)
            let hash = SHA256.hash(data: png).map { String(format: "%02x", $0) }.joined()
            boringHashes.insert(hash)

            let prims = skin.renderPrimitives(state: listening, layout: layout, phaseMs: 0)
            XCTAssertTrue(prims.contains {
                if case .text(_, _, _, _, "×", _, false, _, .center, _) = $0 { return true }
                return false
            }, "NativeMinimalSkin(\(palette.rawValue)) must center cancel '×' glyph")
        }
        XCTAssertEqual(boringHashes.count, 4, "All 4 Boring palettes must produce distinct rendered PNGs")
    }

    func testPhaseMsAnimationsAndReduceMotionFreeze() {
        let layout = SpeakSkinLayout()
        let states: [SpeakState] = [
            .idle,
            .listening(rmsBands: [0.2, 0.5, 0.8, 0.6, 0.4, 0.7, 0.5, 0.3], elapsedMs: 1_200, activeTarget: "OwO Mux"),
            .transcribing(progressHint: 0.5),
            .done(charCount: 42, inserted: true),
            .error(code: .hardMuteUnavailable, plainMessage: "err"),
        ]

        let minimalLive = NativeMinimalSkin(palette: .slateDark, reduceMotion: false)
        let minimalFrozen = NativeMinimalSkin(palette: .slateDark, reduceMotion: true)
        let biomeLive = PixelBiomeSkin(biome: .ancientTemple, reduceMotion: false)
        let biomeFrozen = PixelBiomeSkin(biome: .ancientTemple, reduceMotion: true)

        for state in states {
            // Non-reduced motion animates across phaseMs timestamps.
            let m0 = minimalLive.renderPrimitives(state: state, layout: layout, phaseMs: 0)
            let m1 = minimalLive.renderPrimitives(state: state, layout: layout, phaseMs: 420)
            XCTAssertNotEqual(m0, m1, "NativeMinimalSkin must animate in state \(state.kindName)")

            let b0 = biomeLive.renderPrimitives(state: state, layout: layout, phaseMs: 0)
            let b1 = biomeLive.renderPrimitives(state: state, layout: layout, phaseMs: 3_100)
            let b2 = biomeLive.renderPrimitives(state: state, layout: layout, phaseMs: 420)
            XCTAssertTrue(b0 != b1 || b0 != b2, "PixelBiomeSkin must animate in state \(state.kindName)")

            // reduceMotion == true freezes every state identically across phaseMs.
            XCTAssertEqual(
                minimalFrozen.renderPrimitives(state: state, layout: layout, phaseMs: 0),
                minimalFrozen.renderPrimitives(state: state, layout: layout, phaseMs: 1_350),
                "NativeMinimalSkin must freeze when reduceMotion=true in \(state.kindName)"
            )
            XCTAssertEqual(
                biomeFrozen.renderPrimitives(state: state, layout: layout, phaseMs: 0),
                biomeFrozen.renderPrimitives(state: state, layout: layout, phaseMs: 3_100),
                "PixelBiomeSkin must freeze when reduceMotion=true in \(state.kindName)"
            )
        }
    }

    func testDisplayBiomeAndReduceMotionHotReloadAndAllFourNativeMinimalOnlyGuards() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-biome-sync-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)

        let clock = ManualSpeakClock(initialMs: 1_000)
        let hardMute = HardMuteCoordinator(broker: NoopOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(
            rootDirectory: tmpDir.appendingPathComponent("vault", isDirectory: true),
            encrypt: false,
            keyStore: InMemoryKeyStore()
        )
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: hardMute,
            audioSource: audio,
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        let registry = SpeakSkinRegistry(initialSkin: "native-minimal")
        let injector = SpeakInputInjector(controller: controller, skinRegistry: registry, fixtureAudio: audio, manualClock: clock)
        let dispatcher = SpeakServiceDispatcher(controller: controller, skinRegistry: registry, injector: injector)

        // Pixel biome + reduce_motion=true resolves pixel-biome (unless compile-time NATIVE_MINIMAL_ONLY).
        let funConfig = SpeakRuntimeConfig(
            skinOverride: nil,
            displayBiome: "sakura-shrine",
            displayPalette: "nord-clean",
            reduceMotion: true
        )
        dispatcher.applyRuntimeConfig(funConfig)
        let expectedFunSkin: SpeakSkinID = SpeakSkinGuard.isCompileTimeNativeMinimalOnly ? .nativeMinimal : .pixelBiome
        XCTAssertEqual(registry.currentSkin.id, expectedFunSkin)
        XCTAssertEqual(registry.currentBiome, .sakuraShrine)
        XCTAssertEqual(registry.currentPalette, .nordClean)
        XCTAssertTrue(registry.isReduceMotionEnabled)
        XCTAssertTrue(registry.currentSkin.reduceMotion)

        // Minimal BiomePack ("paper-light") resolves native-minimal with light appearance.
        let minimalConfig = SpeakRuntimeConfig(
            skinOverride: nil,
            displayBiome: "paper-light",
            reduceMotion: false
        )
        dispatcher.applyRuntimeConfig(minimalConfig)
        XCTAssertEqual(registry.currentSkin.id, .nativeMinimal)
        XCTAssertEqual(registry.currentPalette, .paperLight)
        XCTAssertEqual(registry.currentDisplayBiome, "paper-light")
        XCTAssertTrue(registry.currentSkin.isLightAppearance)
        XCTAssertFalse(registry.isReduceMotionEnabled)

        // CLI --biome works cleanly across both minimal and pixel packs under SpeakDaemonBootstrap.build,
        // and OWO_SPEAK_NATIVE_MINIMAL_ONLY / --native-minimal-only clamp pixel biomes while preserving minimal packs.
        let missingSock = tmpDir.appendingPathComponent("missing/owod.sock").path
        let minimalOpts = try SpeakCLIOptions.parse(["owo-speak", "--headless", "--biome", "paper-light"])
        let minimalStack = try SpeakDaemonBootstrap.build(
            options: minimalOpts,
            socketPath: missingSock,
            vaultRoot: tmpDir.appendingPathComponent("v-min", isDirectory: true),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmpDir.path]
        )
        defer { minimalStack.close() }
        XCTAssertEqual(minimalStack.skinRegistry.currentSkin.id, .nativeMinimal)
        XCTAssertEqual(minimalStack.skinRegistry.currentPalette, .paperLight)

        let pixelCliOpts = try SpeakCLIOptions.parse(["owo-speak", "--headless", "--biome", "cyber-arcade", "--native-minimal-only"])
        let cliGuardedStack = try SpeakDaemonBootstrap.build(
            options: pixelCliOpts,
            socketPath: missingSock,
            vaultRoot: tmpDir.appendingPathComponent("v-cli", isDirectory: true),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmpDir.path]
        )
        defer { cliGuardedStack.close() }
        XCTAssertTrue(cliGuardedStack.skinRegistry.isNativeMinimalOnlyEnforced)
        XCTAssertEqual(cliGuardedStack.skinRegistry.currentSkin.id, .nativeMinimal)

        let envGuardedOpts = try SpeakCLIOptions.parse(["owo-speak", "--headless", "--biome", "cyber-arcade"])
        let envGuardedStack = try SpeakDaemonBootstrap.build(
            options: envGuardedOpts,
            socketPath: missingSock,
            vaultRoot: tmpDir.appendingPathComponent("v-env", isDirectory: true),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmpDir.path, "OWO_SPEAK_NATIVE_MINIMAL_ONLY": "1"]
        )
        defer { envGuardedStack.close() }
        XCTAssertTrue(envGuardedStack.skinRegistry.isNativeMinimalOnlyEnforced)
        XCTAssertEqual(envGuardedStack.skinRegistry.currentSkin.id, .nativeMinimal)
        XCTAssertEqual(envGuardedStack.skinRegistry.currentDisplayBiome, "slate-dark")

        // SpeakSkinRegistry(initialSkin: "<biome>") and selectSkin keep currentDisplayBiome and overlayAppearanceSnapshot consistent.
        let directMinimalReg = SpeakSkinRegistry(initialSkin: "nord-clean")
        XCTAssertEqual(directMinimalReg.currentSkin.id, .nativeMinimal)
        XCTAssertEqual(directMinimalReg.currentPalette, .nordClean)
        XCTAssertEqual(directMinimalReg.currentDisplayBiome, "nord-clean")

        let directPixelReg = SpeakSkinRegistry(initialSkin: "cyber-arcade")
        if SpeakSkinGuard.isCompileTimeNativeMinimalOnly {
            XCTAssertEqual(directPixelReg.currentSkin.id, .nativeMinimal)
            XCTAssertEqual(directPixelReg.currentDisplayBiome, "slate-dark")
        } else {
            XCTAssertEqual(directPixelReg.currentSkin.id, .pixelBiome)
            XCTAssertEqual(directPixelReg.currentBiome, .cyberArcade)
            XCTAssertEqual(directPixelReg.currentDisplayBiome, "cyber-arcade")
            _ = directPixelReg.selectSkin("native-minimal")
            XCTAssertEqual(directPixelReg.currentDisplayBiome, "slate-dark")
            _ = directPixelReg.selectSkin("pixel-biome")
            XCTAssertEqual(directPixelReg.currentDisplayBiome, "cyber-arcade")
        }
    }

    @MainActor
    func testPanelHostAnimationTimerWaveformSmootherAndVibrancyFraming() {
        var smoother = WaveformBandSmoother(attack: 0.55, release: 0.18)
        let risen = smoother.step(toward: [Float](repeating: 1.0, count: 8))
        XCTAssertEqual(risen[0], 0.55, accuracy: 0.001)
        let decayed = smoother.step(toward: [Float](repeating: 0.0, count: 8))
        XCTAssertEqual(decayed[0], 0.55 * (1.0 - 0.18), accuracy: 0.001)

        let layout = SpeakSkinLayout()
        let host = SpeakPanelHost(skin: NativeMinimalSkin(palette: .slateDark, reduceMotion: false), layout: layout)
        XCTAssertEqual(host.panelFrame.size.width, SpeakPanelHost.envelopeWidth, accuracy: 0.01)
        XCTAssertEqual(host.panelFrame.size.height, SpeakPanelHost.envelopeHeight, accuracy: 0.01)
        XCTAssertEqual(host.vibrancyFrame.origin.x, SpeakPanelHost.canvasInsetX + layout.pillContainer.x, accuracy: 0.01)
        XCTAssertEqual(host.vibrancyFrame.origin.y, SpeakPanelHost.canvasInsetY + layout.pillContainer.y, accuracy: 0.01)
        XCTAssertEqual(host.vibrancyFrame.size.width, layout.pillContainer.width, accuracy: 0.01)
        XCTAssertEqual(host.vibrancyFrame.size.height, layout.pillContainer.height, accuracy: 0.01)
        XCTAssertEqual(host.vibrancyCornerRadius, 26.0, accuracy: 0.01)
        XCTAssertFalse(host.isAnimationTimerRunning)

        host.show()
        // Idle pill does not spin an animation timer when no morph or meeting is active.
        XCTAssertFalse(host.isAnimationTimerRunning)
        XCTAssertNil(host.activeAnimationIntervalMs)

        host.apply(state: .listening(rmsBands: [0.8, 0.7, 0.6, 0.5, 0.4, 0.3, 0.2, 0.1], elapsedMs: 250, activeTarget: nil))
        // Immediately during active morph transition timer runs at 60fps (16ms), then settles to 33ms active cadence.
        XCTAssertEqual(host.activeAnimationIntervalMs, SpeakPanelHost.morphFrameIntervalMs)
        host.advanceMorph(toUptimeMs: host.lastMorphTimestampMs + SpeakPillMorphAnimator.expandMorphDurationMs)
        XCTAssertEqual(host.activeAnimationIntervalMs, 33)

        // Returning to idle stops the animation timer once the collapse morph settles.
        host.apply(state: .idle)
        XCTAssertEqual(host.activeAnimationIntervalMs, SpeakPanelHost.morphFrameIntervalMs)
        host.advanceMorph(toUptimeMs: host.lastMorphTimestampMs + SpeakPillMorphAnimator.expandMorphDurationMs)
        XCTAssertFalse(host.isAnimationTimerRunning)
        XCTAssertNil(host.activeAnimationIntervalMs)

        // Switching to reduceMotion stops the timer cleanly during active states.
        host.apply(state: .listening(rmsBands: [0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5], elapsedMs: 100, activeTarget: nil))
        host.apply(skin: PixelBiomeSkin(biome: .space, reduceMotion: true))
        XCTAssertFalse(host.isAnimationTimerRunning)
        XCTAssertEqual(host.appliedSkinID, .pixelBiome)

        // Re-enabling motion restarts timer in active state; hide stops it cleanly.
        host.apply(skin: PixelBiomeSkin(biome: .space, reduceMotion: false))
        XCTAssertTrue(host.isAnimationTimerRunning)
        host.hide()
        XCTAssertFalse(host.isAnimationTimerRunning)
    }

    func testCLIOptionsParsesBiomePaletteAndPhaseMs() throws {
        let opts = try SpeakCLIOptions.parse([
            "owo-speak",
            "--self-capture", "/tmp/sakura.png",
            "--biome", "sakura-shrine",
            "--palette", "nord-clean",
            "--phase-ms", "450",
            "--state", "transcribing",
        ])
        XCTAssertEqual(opts.mode, .selfCapture)
        XCTAssertEqual(opts.biome, "sakura-shrine")
        XCTAssertEqual(opts.palette, "nord-clean")
        XCTAssertEqual(opts.phaseMs, 450)
        XCTAssertEqual(opts.state, "transcribing")

        XCTAssertThrowsError(try SpeakCLIOptions.parse(["owo-speak", "--self-capture", "--phase-ms", "not-a-number"])) { err in
            guard case SpeakCLIParseError.usage = err else {
                return XCTFail("expected SpeakCLIParseError.usage, got \(err)")
            }
        }
    }

    @MainActor
    func testBottomCenterFrameAndPanelPositionSwitching() {
        let layout = SpeakSkinLayout()
        let frame = SpeakPanelHost.bottomCenterFrame(
            for: layout,
            in: NSRect(x: 100, y: 50, width: 1440, height: 875)
        )
        XCTAssertEqual(frame.origin.x, 660)
        XCTAssertEqual(frame.origin.y, 64)
        XCTAssertEqual(frame.size.width, 320)
        XCTAssertEqual(frame.size.height, 64)

        let shortClamped = SpeakPanelHost.bottomCenterFrame(
            for: layout,
            in: NSRect(x: 0, y: 0, width: 400, height: 70),
            bottomMargin: 14
        )
        XCTAssertEqual(shortClamped.origin.y, 6)

        let tinyClamped = SpeakPanelHost.bottomCenterFrame(
            for: layout,
            in: NSRect(x: 0, y: 12, width: 400, height: 50),
            bottomMargin: 14
        )
        XCTAssertEqual(tinyClamped.origin.y, 12)

        let negativeMargin = SpeakPanelHost.bottomCenterFrame(
            for: layout,
            in: NSRect(x: 0, y: 30, width: 400, height: 200),
            bottomMargin: -20
        )
        XCTAssertEqual(negativeMargin.origin.y, 30)

        XCTAssertEqual(SpeakPanelPosition.resolve(nil), .bottom)
        XCTAssertEqual(SpeakPanelPosition.resolve("bottom"), .bottom)
        XCTAssertEqual(SpeakPanelPosition.resolve("  TOP  "), .top)
        XCTAssertEqual(SpeakPanelPosition.resolve("side"), .bottom)

        let host = SpeakPanelHost(skin: NativeMinimalSkin(), layout: layout)
        XCTAssertEqual(host.appliedPosition, .bottom)
        host.applyPosition(.top)
        XCTAssertEqual(host.appliedPosition, .top)
        host.positionBottomCenter()
        XCTAssertEqual(host.appliedPosition, .bottom)
        host.positionTopCenter()
        XCTAssertEqual(host.appliedPosition, .top)
    }

    @MainActor
    func testTargetPanelAlphaAndHoverReduceMotionSync() {
        XCTAssertEqual(SpeakPanelHost.targetPanelAlpha(state: .idle, isHovered: false), 0.72, accuracy: 0.001)
        XCTAssertEqual(SpeakPanelHost.targetPanelAlpha(state: .idle, isHovered: true), 1.0, accuracy: 0.001)
        XCTAssertEqual(
            SpeakPanelHost.targetPanelAlpha(state: .listening(rmsBands: [], elapsedMs: 100, activeTarget: nil), isHovered: false),
            1.0,
            accuracy: 0.001
        )
        XCTAssertEqual(
            SpeakPanelHost.targetPanelAlpha(state: .transcribing(progressHint: 0.5), isHovered: false),
            1.0,
            accuracy: 0.001
        )
        XCTAssertEqual(
            SpeakPanelHost.targetPanelAlpha(state: .done(charCount: 12, inserted: true), isHovered: false),
            1.0,
            accuracy: 0.001
        )
        XCTAssertEqual(
            SpeakPanelHost.targetPanelAlpha(state: .error(code: .hardMuteUnavailable, plainMessage: "err"), isHovered: false),
            1.0,
            accuracy: 0.001
        )

        let host = SpeakPanelHost(skin: NativeMinimalSkin(reduceMotion: true))
        XCTAssertEqual(host.currentPanelAlpha, 0.72, accuracy: 0.001)
        XCTAssertFalse(host.isHovered)

        host.show()
        XCTAssertEqual(host.currentPanelAlpha, 0.72, accuracy: 0.001)

        host.setHovered(true)
        XCTAssertTrue(host.isHovered)
        XCTAssertEqual(host.currentPanelAlpha, 1.0, accuracy: 0.001)

        host.setHovered(false)
        XCTAssertFalse(host.isHovered)
        XCTAssertEqual(host.currentPanelAlpha, 0.72, accuracy: 0.001)

        host.apply(state: .listening(rmsBands: [0.3], elapsedMs: 250, activeTarget: nil))
        XCTAssertEqual(host.currentPanelAlpha, 1.0, accuracy: 0.001)

        host.apply(state: .idle)
        XCTAssertEqual(host.currentPanelAlpha, 0.72, accuracy: 0.001)

        host.setHovered(true)
        host.hide()
        XCTAssertFalse(host.isHovered)
        XCTAssertEqual(host.currentPanelAlpha, 0.72, accuracy: 0.001)
    }

    @MainActor
    func testPillDragThresholdAndHotReloadPositionConfig() throws {
        XCTAssertFalse(SpeakPanelHost.exceedsDragThreshold(from: NSPoint(x: 100, y: 100), to: NSPoint(x: 103.9, y: 100)))
        XCTAssertFalse(SpeakPanelHost.exceedsDragThreshold(from: NSPoint(x: 100, y: 100), to: NSPoint(x: 102.8, y: 102.8)))
        XCTAssertTrue(SpeakPanelHost.exceedsDragThreshold(from: NSPoint(x: 100, y: 100), to: NSPoint(x: 104.0, y: 100)))
        XCTAssertTrue(SpeakPanelHost.exceedsDragThreshold(from: NSPoint(x: 100, y: 100), to: NSPoint(x: 103.0, y: 103.0)))

        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-pos-reload-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])

        let clock = ManualSpeakClock(initialMs: 1_000)
        let hardMute = HardMuteCoordinator(broker: NoopOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(
            rootDirectory: tmpDir.appendingPathComponent("vault", isDirectory: true),
            encrypt: false,
            keyStore: InMemoryKeyStore()
        )
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: hardMute,
            audioSource: audio,
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        let skinRegistry = SpeakSkinRegistry(initialSkin: "native-minimal")
        let injector = SpeakInputInjector(controller: controller, skinRegistry: skinRegistry, fixtureAudio: audio, manualClock: clock)
        let lkgURL = tmpDir.appendingPathComponent("lkg-config.json")
        let nextPosition = LockedStringBox()
        nextPosition.set("top")

        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: skinRegistry,
            injector: injector,
            lkgConfigURL: lkgURL,
            configRefresher: {
                SpeakRuntimeConfig(panelPosition: nextPosition.get() ?? "bottom")
            }
        )
        XCTAssertEqual(dispatcher.latestConfig.panelPosition, "bottom")

        let appliedPos = LockedStringBox()
        dispatcher.onConfigApplied = { cfg in
            appliedPos.set(cfg.panelPosition)
        }

        _ = dispatcher.handleEnvelope(.notify(method: "config.changed", seq: nil, tsMs: nil, params: [:]))
        XCTAssertEqual(dispatcher.latestConfig.panelPosition, "top")
        XCTAssertEqual(appliedPos.get(), "top")
        XCTAssertEqual(try SpeakRuntimeConfig.loadLKG(from: lkgURL)?.panelPosition, "top")

        // Verify strict 320x64 12-LayoutRect invariant remains untouched.
        let layout = SpeakSkinLayout()
        XCTAssertEqual(layout.width, 320)
        XCTAssertEqual(layout.height, 64)
        XCTAssertEqual(layout.allRects.count, 12)
    }

    func testAllTenFunBiomesAndFourBoringPalettesDefineDistinctVisualSpecsAndCollapsedVsFullRender() throws {
        let layout = SpeakSkinLayout()
        XCTAssertEqual(SpeakBiomeID.allCases.count, 10)
        XCTAssertEqual(SpeakBoringPaletteID.allCases.count, 4)

        var idleMotifs = Set<String>()
        var cornerStyles = Set<String>()
        var gettingReadyMotifs = Set<SpeakGettingReadyMotif>()
        var speakingMotifs = Set<SpeakSpeakingMotif>()
        var finishingMotifs = Set<SpeakFinishingMotif>()

        for biome in SpeakBiomeID.allCases {
            let spec = SpeakBiomeVisualSpec.fun(biome)
            XCTAssertEqual(spec.slug, biome.rawValue)
            XCTAssertEqual(spec.collapsed.width, SpeakSkinLayout.minimizedWidth, accuracy: 0.001)
            XCTAssertEqual(spec.collapsed.height, SpeakSkinLayout.minimizedHeight, accuracy: 0.001)
            XCTAssertLessThan(spec.collapsed.width, layout.pillContainer.width)
            XCTAssertLessThan(spec.collapsed.height, layout.pillContainer.height)
            XCTAssertFalse(spec.collapsed.idleMotif.isEmpty)
            XCTAssertFalse(spec.full.cornerStyle.isEmpty)

            idleMotifs.insert(spec.collapsed.idleMotif)
            cornerStyles.insert(spec.full.cornerStyle)
            gettingReadyMotifs.insert(spec.gettingReady)
            speakingMotifs.insert(spec.speaking)
            finishingMotifs.insert(spec.finishing)

            let skin = PixelBiomeSkin(biome: biome, reduceMotion: false)
            XCTAssertEqual(skin.visualSpec, spec)
            let minimized = skin.renderPrimitives(state: .idle, layout: layout, phaseMs: 120, mode: .minimized)
            let hoverActions = skin.renderPrimitives(state: .idle, layout: layout, phaseMs: 120, mode: .hoverActions)
            let expanded = skin.renderPrimitives(state: .idle, layout: layout, phaseMs: 120, mode: .expanded)
            XCTAssertNotEqual(minimized, hoverActions, "Biome \(biome.rawValue) minimized idle must differ from hoverActions")
            XCTAssertNotEqual(hoverActions, expanded, "Biome \(biome.rawValue) hoverActions must differ from expanded")
            XCTAssertNotEqual(minimized, expanded, "Biome \(biome.rawValue) minimized idle must differ from expanded")

            let wake = skin.renderPrimitives(state: .listening(rmsBands: [], elapsedMs: 60, activeTarget: nil), layout: layout, phaseMs: 100, presentation: .full)
            let steady = skin.renderPrimitives(state: .listening(rmsBands: [], elapsedMs: 60, activeTarget: nil), layout: layout, phaseMs: 600, presentation: .full)
            XCTAssertNotEqual(wake, steady, "Biome \(biome.rawValue) getting-ready (100ms) must differ from steady listening (600ms)")

            let finishBurst = skin.renderPrimitives(state: .done(charCount: 24, inserted: true), layout: layout, phaseMs: 100, presentation: .full)
            let finishSettled = skin.renderPrimitives(state: .done(charCount: 24, inserted: true), layout: layout, phaseMs: 600, presentation: .full)
            XCTAssertNotEqual(finishBurst, finishSettled, "Biome \(biome.rawValue) done burst (100ms) must differ from settled done (600ms)")

            let frozen = PixelBiomeSkin(biome: biome, reduceMotion: true)
            XCTAssertEqual(
                frozen.renderPrimitives(state: .idle, layout: layout, phaseMs: 0, mode: .minimized),
                frozen.renderPrimitives(state: .idle, layout: layout, phaseMs: 900, mode: .minimized),
                "Biome \(biome.rawValue) minimized idle must freeze under reduceMotion"
            )
        }

        XCTAssertEqual(idleMotifs.count, 10)
        XCTAssertEqual(cornerStyles.count, 10)
        XCTAssertEqual(gettingReadyMotifs.count, 10)
        XCTAssertEqual(speakingMotifs.count, 10)
        XCTAssertEqual(finishingMotifs.count, 10)

        for palette in SpeakBoringPaletteID.allCases {
            let spec = SpeakBiomeVisualSpec.boring(palette)
            XCTAssertEqual(spec.slug, palette.rawValue)
            let skin = NativeMinimalSkin(palette: palette, reduceMotion: false)
            XCTAssertEqual(skin.visualSpec, spec)
            let minimized = skin.renderPrimitives(state: .idle, layout: layout, phaseMs: 0, mode: .minimized)
            let hoverActions = skin.renderPrimitives(state: .idle, layout: layout, phaseMs: 0, mode: .hoverActions)
            let expanded = skin.renderPrimitives(state: .idle, layout: layout, phaseMs: 0, mode: .expanded)
            XCTAssertNotEqual(minimized, hoverActions)
            XCTAssertNotEqual(hoverActions, expanded)
            XCTAssertNotEqual(minimized, expanded)
        }

        let opts = try SpeakCLIOptions.parse(["owo-speak", "--self-capture", "--collapsed", "--biome", "sakura-shrine"])
        XCTAssertTrue(opts.collapsed)
        let hoverOpts = try SpeakCLIOptions.parse(["owo-speak", "--self-capture", "--pill-mode", "hover_actions"])
        XCTAssertEqual(hoverOpts.pillMode, "hover_actions")
    }

    @MainActor
    func testStateTransitionTimingLiftOffsetAndReduceMotionSnap() {
        XCTAssertEqual(
            SpeakPanelHost.alphaTransitionDuration(from: .idle, to: .listening(rmsBands: [], elapsedMs: 0, activeTarget: nil), isHovered: false),
            0.18,
            accuracy: 0.001
        )
        XCTAssertEqual(
            SpeakPanelHost.alphaTransitionDuration(from: .done(charCount: 10, inserted: true), to: .idle, isHovered: false),
            0.35,
            accuracy: 0.001
        )
        XCTAssertEqual(SpeakPanelHost.targetPresentationMode(state: .idle, isMeetingActive: false, isHovered: false), .minimized)
        XCTAssertEqual(SpeakPanelHost.targetPresentationMode(state: .idle, isMeetingActive: false, isHovered: true), .hoverActions)
        XCTAssertEqual(SpeakPanelHost.targetPresentationMode(state: .idle, isMeetingActive: true, isHovered: false), .expanded)
        XCTAssertEqual(
            SpeakPanelHost.targetPresentationMode(state: .listening(rmsBands: [], elapsedMs: 0, activeTarget: nil), isMeetingActive: false, isHovered: false),
            .expanded
        )

        XCTAssertEqual(SpeakPanelHost.targetLiftOffsetY(for: .listening(rmsBands: [], elapsedMs: 0, activeTarget: nil), reduceMotion: false), 4.0, accuracy: 0.001)
        XCTAssertEqual(SpeakPanelHost.targetLiftOffsetY(for: .listening(rmsBands: [], elapsedMs: 0, activeTarget: nil), reduceMotion: true), 0.0, accuracy: 0.001)
        XCTAssertEqual(SpeakPanelHost.targetLiftOffsetY(for: .idle, reduceMotion: false), 0.0, accuracy: 0.001)

        // Entry progress & warm-up / ripple curves honor reduceMotion.
        XCTAssertNotNil(SpeakBiomeVisualSpec.entryProgress(phaseMs: 120, durationMs: 300, reduceMotion: false))
        XCTAssertNil(SpeakBiomeVisualSpec.entryProgress(phaseMs: 300, durationMs: 300, reduceMotion: false))
        XCTAssertNil(SpeakBiomeVisualSpec.entryProgress(phaseMs: 120, durationMs: 300, reduceMotion: true))
        XCTAssertGreaterThan(SpeakBiomeVisualSpec.listeningWarmupBand(index: 4, phaseMs: 90, reduceMotion: false), 0.4)
        XCTAssertEqual(SpeakBiomeVisualSpec.listeningWarmupBand(index: 4, phaseMs: 90, reduceMotion: true), 0.0)
        XCTAssertGreaterThan(SpeakBiomeVisualSpec.doneRippleBoost(index: 1, phaseMs: 110, reduceMotion: false), 0.1)
        XCTAssertEqual(SpeakBiomeVisualSpec.doneRippleBoost(index: 1, phaseMs: 110, reduceMotion: true), 0.0)

        let host = SpeakPanelHost(skin: NativeMinimalSkin(reduceMotion: false))
        let restingY = host.panelFrame.origin.y
        host.show()
        XCTAssertEqual(host.appliedPresentationMode, .minimized)
        XCTAssertEqual(host.appliedPresentation, .collapsed)
        XCTAssertEqual(host.appliedLiftOffset, 0.0, accuracy: 0.001)

        host.setHovered(true)
        XCTAssertEqual(host.appliedPresentationMode, .hoverActions)

        host.setHovered(false)
        XCTAssertEqual(host.appliedPresentationMode, .minimized)

        host.apply(state: .listening(rmsBands: [0.4], elapsedMs: 80, activeTarget: nil))
        XCTAssertEqual(host.appliedPresentationMode, .expanded)
        XCTAssertEqual(host.appliedPresentation, .full)
        XCTAssertEqual(host.appliedLiftOffset, 4.0, accuracy: 0.001)

        // Switching to reduceMotion snaps lift offset back to 0 cleanly.
        host.apply(skin: NativeMinimalSkin(reduceMotion: true))
        XCTAssertEqual(host.appliedLiftOffset, 0.0, accuracy: 0.001)
        XCTAssertEqual(host.panelFrame.origin.y, restingY, accuracy: 0.01)

        host.apply(state: .done(charCount: 18, inserted: true))
        XCTAssertEqual(host.appliedPresentationMode, .expanded)
        XCTAssertEqual(host.currentPanelAlpha, 1.0, accuracy: 0.001)

        host.apply(state: .idle)
        XCTAssertEqual(host.appliedPresentationMode, .minimized)
        XCTAssertEqual(host.currentPanelAlpha, 0.72, accuracy: 0.001)
        host.hide()
    }

    func testThreeStatePillStrictLayoutInvariantAcrossBoringAndFunSkins() {
        let layout = SpeakSkinLayout()

        // Verify exact canonical target sizes for all 3 states.
        XCTAssertEqual(SpeakSkinLayout.targetSize(for: .minimized).width, 76.0, accuracy: 0.001)
        XCTAssertEqual(SpeakSkinLayout.targetSize(for: .minimized).height, 10.0, accuracy: 0.001)
        XCTAssertEqual(SpeakSkinLayout.targetSize(for: .hoverActions).width, 204.0, accuracy: 0.001)
        XCTAssertEqual(SpeakSkinLayout.targetSize(for: .hoverActions).height, 32.0, accuracy: 0.001)
        XCTAssertEqual(SpeakSkinLayout.targetSize(for: .expanded).width, 320.0, accuracy: 0.001)
        XCTAssertEqual(SpeakSkinLayout.targetSize(for: .expanded).height, 64.0, accuracy: 0.001)

        // Verify exact corner radii for Boring vs Fun.
        XCTAssertEqual(SpeakSkinLayout.cornerRadius(for: .minimized, isFun: false), 5.0, accuracy: 0.001)
        XCTAssertEqual(SpeakSkinLayout.cornerRadius(for: .minimized, isFun: true), 2.0, accuracy: 0.001)

        for anchor in [SpeakPanelPosition.bottom, SpeakPanelPosition.top] {
            let minRect = layout.pillRect(for: .minimized, anchor: anchor)
            let hoverRect = layout.pillRect(for: .hoverActions, anchor: anchor)
            let expRect = layout.pillRect(for: .expanded, anchor: anchor)
            XCTAssertEqual(minRect.width, 76.0, accuracy: 0.001)
            XCTAssertEqual(minRect.height, 10.0, accuracy: 0.001)
            XCTAssertEqual(hoverRect.width, 204.0, accuracy: 0.001)
            XCTAssertEqual(hoverRect.height, 32.0, accuracy: 0.001)
            XCTAssertEqual(expRect, layout.pillContainer)

            // Horizontal centering & exact edge pinning across all 3 states.
            XCTAssertEqual(minRect.centerX, layout.width / 2.0, accuracy: 0.5)
            XCTAssertEqual(hoverRect.centerX, layout.width / 2.0, accuracy: 0.5)
            if anchor == .bottom {
                let bottomEdge = layout.pillContainer.y + layout.pillContainer.height
                XCTAssertEqual(minRect.y + minRect.height, bottomEdge, accuracy: 0.001)
                XCTAssertEqual(hoverRect.y + hoverRect.height, bottomEdge, accuracy: 0.001)
            } else {
                let topEdge = layout.pillContainer.y
                XCTAssertEqual(minRect.y, topEdge, accuracy: 0.001)
                XCTAssertEqual(hoverRect.y, topEdge, accuracy: 0.001)
            }

            // Generous minimized hover trigger strip (`100 × 24`) encloses the `76 × 10` bar.
            let minTrigger = layout.hoverTriggerRect(for: .minimized, anchor: anchor)
            XCTAssertEqual(minTrigger.width, 100.0, accuracy: 0.001)
            XCTAssertEqual(minTrigger.height, 24.0, accuracy: 0.001)
            XCTAssertTrue(minTrigger.contains(x: minRect.centerX, y: minRect.centerY))

            // Identical Dictate & Meeting button hit targets.
            let buttons = layout.hoverActionButtons(anchor: anchor)
            XCTAssertEqual(buttons.dictate.id, SpeakSkinLayout.hoverDictateButtonID)
            XCTAssertEqual(buttons.meeting.id, SpeakSkinLayout.hoverMeetingButtonID)
            XCTAssertEqual(layout.hitTest(x: buttons.dictate.centerX, y: buttons.dictate.centerY, mode: .hoverActions, anchor: anchor)?.id, "hover_dictate_btn")
            XCTAssertEqual(layout.hitTest(x: buttons.meeting.centerX, y: buttons.meeting.centerY, mode: .hoverActions, anchor: anchor)?.id, "hover_meeting_btn")
            XCTAssertNil(layout.hitTest(x: 2.0, y: 2.0, mode: .hoverActions, anchor: anchor))
            XCTAssertNil(layout.hitTest(x: 2.0, y: 2.0, mode: .minimized, anchor: anchor))
        }

        // Strict Layout Invariant + zero text clutter in .minimized + exact 2 buttons in .hoverActions across ALL skins.
        let allSkins: [any SpeakSkin] = SpeakBoringPaletteID.allCases.map { NativeMinimalSkin(palette: $0) }
            + SpeakBiomeID.allCases.map { PixelBiomeSkin(biome: $0) }
        for skin in allSkins {
            let minPrims = skin.renderPrimitives(state: .idle, layout: layout, phaseMs: 0, mode: .minimized)
            let hasMinText = minPrims.contains {
                if case .text = $0 { return true }
                return false
            }
            XCTAssertFalse(hasMinText, "Minimized state must have zero text clutter for \(skin.id.rawValue)")

            let hoverPrims = skin.renderPrimitives(state: .idle, layout: layout, phaseMs: 0, mode: .hoverActions)
            let hoverTexts: [String] = hoverPrims.compactMap {
                if case .text(_, _, _, _, let content, _, _, _, _, _) = $0 { return content }
                return nil
            }
            XCTAssertEqual(hoverTexts, ["Dictate", "Meeting"], "Hover actions must show ONLY Dictate & Meeting buttons for \(skin.id.rawValue)")
        }
    }

    func testThreeStatePillMorphInterpolationAndReduceMotionInstantSnap() {
        var animator = SpeakPillMorphAnimator(initialMode: .minimized, isFun: false, anchor: .bottom, nowMs: 1_000)
        let start = animator.snapshot(at: 1_000)
        XCTAssertEqual(start.mode, .minimized)
        XCTAssertEqual(start.width, 76.0, accuracy: 0.001)
        XCTAssertEqual(start.height, 10.0, accuracy: 0.001)
        XCTAssertEqual(start.cornerRadius, 5.0, accuracy: 0.001)
        XCTAssertTrue(start.isSettled)

        // Morph .minimized -> .hoverActions over 180ms cubic ease-out.
        animator.transition(to: .hoverActions, nowMs: 1_000, reduceMotion: false)
        XCTAssertTrue(animator.isAnimating(at: 1_060))
        let midHover = animator.snapshot(at: 1_090)
        XCTAssertFalse(midHover.isSettled)
        XCTAssertGreaterThan(midHover.progress, 0.0)
        XCTAssertLessThan(midHover.progress, 1.0)
        // Ease-out cubic at u = 0.5 is 1 - 0.125 = 0.875.
        XCTAssertEqual(midHover.progress, 0.875, accuracy: 0.001)
        XCTAssertGreaterThan(midHover.width, 76.0)
        XCTAssertLessThan(midHover.width, 204.0)
        XCTAssertGreaterThan(midHover.height, 10.0)
        XCTAssertLessThan(midHover.height, 32.0)

        let endHover = animator.snapshot(at: 1_180)
        XCTAssertTrue(endHover.isSettled)
        XCTAssertFalse(animator.isAnimating(at: 1_180))
        XCTAssertEqual(endHover.width, 204.0, accuracy: 0.001)
        XCTAssertEqual(endHover.height, 32.0, accuracy: 0.001)
        XCTAssertEqual(endHover.contentAlpha, 1.0, accuracy: 0.001)

        // Morph .hoverActions -> .expanded over 200ms cubic ease-out.
        animator.transition(to: .expanded, nowMs: 2_000, reduceMotion: false)
        let midExpand = animator.snapshot(at: 2_050)
        XCTAssertFalse(midExpand.isSettled)
        XCTAssertGreaterThan(midExpand.width, 204.0)
        XCTAssertLessThan(midExpand.width, 320.0)
        XCTAssertGreaterThan(midExpand.height, 32.0)
        XCTAssertLessThan(midExpand.height, 64.0)

        let endExpand = animator.snapshot(at: 2_200)
        XCTAssertTrue(endExpand.isSettled)
        XCTAssertEqual(endExpand.width, 320.0, accuracy: 0.001)
        XCTAssertEqual(endExpand.height, 64.0, accuracy: 0.001)

        // Under reduce_motion == true: instant 0ms snap with zero intermediate frames!
        animator.transition(to: .minimized, nowMs: 3_000, reduceMotion: true)
        XCTAssertFalse(animator.isAnimating(at: 3_000))
        let snapped = animator.snapshot(at: 3_000)
        XCTAssertTrue(snapped.isSettled)
        XCTAssertEqual(snapped.width, 76.0, accuracy: 0.001)
        XCTAssertEqual(snapped.height, 10.0, accuracy: 0.001)
        XCTAssertEqual(snapped.contentAlpha, 1.0, accuracy: 0.001)
    }

    @MainActor
    func testThreeStatePillHoverHysteresisClickCallbacksAndActiveMeetingTransitions() {
        var pendingTimers: [(delay: TimeInterval, cancelled: Bool, action: @MainActor () -> Void)] = []
        let timerFactory: DoneAutoResetScheduler.TimerFactory = { delay, action in
            let index = pendingTimers.count
            pendingTimers.append((delay: delay, cancelled: false, action: action))
            return {
                pendingTimers[index].cancelled = true
            }
        }

        var dictateClicks = 0
        var meetingClicks = 0
        var cancelClicks = 0
        var statusClicks = 0
        let layout = SpeakSkinLayout()
        let host = SpeakPanelHost(
            skin: NativeMinimalSkin(palette: .slateDark, reduceMotion: false),
            layout: layout,
            position: .bottom,
            onCancelTap: { cancelClicks += 1 },
            onStatusTap: { statusClicks += 1 },
            onStartDictation: { dictateClicks += 1 },
            onStartMeeting: { meetingClicks += 1 },
            hoverExitTimerFactory: timerFactory
        )
        host.show()
        let fixedPanelSize = host.panelFrame.size
        XCTAssertEqual(fixedPanelSize.width, SpeakPanelHost.envelopeWidth, accuracy: 0.01)
        XCTAssertEqual(fixedPanelSize.height, SpeakPanelHost.envelopeHeight, accuracy: 0.01)
        XCTAssertEqual(host.appliedPresentationMode, .minimized)

        // 1. Hover entry immediately morphs into .hoverActions and arms the 2.0s inactivity collapse timer.
        XCTAssertEqual(SpeakPanelHost.hoverExitGraceDuration, 2.0, accuracy: 0.001)
        host.handlePointerHoverChanged(true)
        XCTAssertTrue(host.isHovered)
        XCTAssertTrue(host.hasPendingHoverExit)
        XCTAssertEqual(host.appliedPresentationMode, .hoverActions)
        XCTAssertEqual(host.panelFrame.size, fixedPanelSize)
        XCTAssertEqual(pendingTimers.count, 1)
        XCTAssertEqual(pendingTimers[0].delay, 2.0, accuracy: 0.001)

        // 2. Hover exit resets the 2.0s collapse timer — stays in .hoverActions until 2.0s elapses.
        host.handlePointerHoverChanged(false)
        XCTAssertTrue(host.hasPendingHoverExit)
        XCTAssertTrue(pendingTimers[0].cancelled)
        XCTAssertEqual(host.appliedPresentationMode, .hoverActions)
        XCTAssertEqual(pendingTimers.count, 2)
        XCTAssertEqual(pendingTimers[1].delay, SpeakPanelHost.hoverExitGraceDuration, accuracy: 0.001)

        // 3. Re-entering before 2.0s cancels the exit timer and arms a fresh 2.0s non-interaction timer.
        host.handlePointerHoverChanged(true)
        XCTAssertTrue(host.hasPendingHoverExit)
        XCTAssertTrue(pendingTimers[1].cancelled)
        XCTAssertEqual(pendingTimers.count, 3)
        XCTAssertEqual(host.appliedPresentationMode, .hoverActions)

        // 4. Clicking Dictate & Meeting buttons in .hoverActions invokes dedicated callbacks and resets the 2.0s timer; outside clicks pass through.
        let buttons = layout.hoverActionButtons(anchor: .bottom)
        XCTAssertEqual(host.handleClick(atCanvasPoint: CGPoint(x: buttons.dictate.centerX, y: buttons.dictate.centerY)), "hover_dictate_btn")
        XCTAssertEqual(dictateClicks, 1)
        XCTAssertEqual(meetingClicks, 0)
        XCTAssertTrue(pendingTimers[2].cancelled)
        XCTAssertEqual(pendingTimers.count, 4)

        XCTAssertEqual(host.handleClick(atCanvasPoint: CGPoint(x: buttons.meeting.centerX, y: buttons.meeting.centerY)), "hover_meeting_btn")
        XCTAssertEqual(meetingClicks, 1)
        XCTAssertEqual(dictateClicks, 1)
        XCTAssertTrue(pendingTimers[3].cancelled)
        XCTAssertEqual(pendingTimers.count, 5)

        XCTAssertNil(host.handleClick(atCanvasPoint: CGPoint(x: 4.0, y: 4.0)))
        XCTAssertEqual(pendingTimers.count, 5)
        XCTAssertEqual(cancelClicks, 0)
        XCTAssertEqual(statusClicks, 0)

        // 5. Exiting and letting the 2.0s timer fire transitions smoothly back to .minimized.
        host.handlePointerHoverChanged(false)
        XCTAssertEqual(pendingTimers.count, 6)
        XCTAssertTrue(pendingTimers[4].cancelled)
        XCTAssertFalse(pendingTimers[5].cancelled)
        pendingTimers[5].action()
        XCTAssertFalse(host.isHovered)
        XCTAssertFalse(host.hasPendingHoverExit)
        XCTAssertEqual(host.appliedPresentationMode, .minimized)

        // 6. Active meeting (even while idle) and listening expand to .expanded and cancel any pending collapse timer.
        host.apply(state: .idle, isMeetingActive: true)
        XCTAssertEqual(host.appliedPresentationMode, .expanded)
        XCTAssertFalse(host.hasPendingHoverExit)
        XCTAssertEqual(host.panelFrame.size, fixedPanelSize)

        host.apply(state: .listening(rmsBands: [0.5, 0.7], elapsedMs: 300, activeTarget: nil), isMeetingActive: false)
        XCTAssertEqual(host.appliedPresentationMode, .expanded)
        XCTAssertFalse(host.hasPendingHoverExit)

        // Returning to idle while hovered lands in .hoverActions with a fresh 2.0s inactivity timer; unhovered lands in .minimized.
        host.handlePointerHoverChanged(true)
        XCTAssertFalse(host.hasPendingHoverExit)
        host.apply(state: .idle, isMeetingActive: false)
        XCTAssertEqual(host.appliedPresentationMode, .hoverActions)
        XCTAssertTrue(host.hasPendingHoverExit)

        host.setHovered(false)
        XCTAssertFalse(host.hasPendingHoverExit)
        XCTAssertEqual(host.appliedPresentationMode, .minimized)
        XCTAssertEqual(host.panelFrame.size, fixedPanelSize)
        host.hide()
    }

    @MainActor
    func testHoverTwoSecondInactivityAutoCollapseResetsOnInteractionAndCancelsOnActiveState() {
        XCTAssertEqual(SpeakPanelHost.hoverExitGraceDuration, 2.0, accuracy: 0.001)

        var pendingTimers: [(delay: TimeInterval, cancelled: Bool, action: @MainActor () -> Void)] = []
        let timerFactory: DoneAutoResetScheduler.TimerFactory = { delay, action in
            let index = pendingTimers.count
            pendingTimers.append((delay: delay, cancelled: false, action: action))
            return {
                pendingTimers[index].cancelled = true
            }
        }

        let host = SpeakPanelHost(
            skin: NativeMinimalSkin(palette: .slateDark, reduceMotion: false),
            layout: SpeakSkinLayout(),
            position: .bottom,
            hoverExitTimerFactory: timerFactory
        )
        host.show()
        XCTAssertEqual(host.appliedPresentationMode, .minimized)
        XCTAssertFalse(host.hasPendingHoverExit)

        // 0. Pointer interaction while unhovered (.minimized) is a no-op and does not arm a collapse timer.
        host.handlePointerInteraction()
        XCTAssertFalse(host.isHovered)
        XCTAssertFalse(host.hasPendingHoverExit)
        XCTAssertEqual(host.appliedPresentationMode, .minimized)
        XCTAssertEqual(pendingTimers.count, 0)

        // 1. Hover enter arms the 2.0s non-interaction timer; firing it collapses .hoverActions -> .minimized even without mouseExited.
        host.handlePointerHoverChanged(true)
        XCTAssertTrue(host.isHovered)
        XCTAssertEqual(host.appliedPresentationMode, .hoverActions)
        XCTAssertTrue(host.hasPendingHoverExit)
        XCTAssertEqual(pendingTimers.count, 1)
        XCTAssertEqual(pendingTimers[0].delay, 2.0, accuracy: 0.001)

        pendingTimers[0].action()
        XCTAssertFalse(host.isHovered)
        XCTAssertFalse(host.hasPendingHoverExit)
        XCTAssertEqual(host.appliedPresentationMode, .minimized)

        // 2. Pointer movement / interaction resets the 2.0s timer, and stale generations cannot prematurely collapse.
        host.handlePointerHoverChanged(true)
        XCTAssertEqual(pendingTimers.count, 2)
        XCTAssertEqual(host.appliedPresentationMode, .hoverActions)

        host.handlePointerInteraction()
        XCTAssertEqual(pendingTimers.count, 3)
        XCTAssertTrue(pendingTimers[1].cancelled)
        XCTAssertFalse(pendingTimers[2].cancelled)
        XCTAssertEqual(pendingTimers[2].delay, 2.0, accuracy: 0.001)

        // Firing the stale timer from before interaction is a no-op.
        pendingTimers[1].action()
        XCTAssertTrue(host.isHovered)
        XCTAssertTrue(host.hasPendingHoverExit)
        XCTAssertEqual(host.appliedPresentationMode, .hoverActions)

        // Firing the current timer collapses cleanly to .minimized.
        pendingTimers[2].action()
        XCTAssertFalse(host.isHovered)
        XCTAssertFalse(host.hasPendingHoverExit)
        XCTAssertEqual(host.appliedPresentationMode, .minimized)

        // 3. Pointer exit schedules 2.0s collapse and firing it collapses to .minimized.
        host.handlePointerHoverChanged(true)
        XCTAssertEqual(pendingTimers.count, 4)
        host.handlePointerHoverChanged(false)
        XCTAssertEqual(pendingTimers.count, 5)
        XCTAssertTrue(pendingTimers[3].cancelled)
        XCTAssertFalse(pendingTimers[4].cancelled)
        XCTAssertEqual(pendingTimers[4].delay, 2.0, accuracy: 0.001)
        XCTAssertEqual(host.appliedPresentationMode, .hoverActions)

        pendingTimers[4].action()
        XCTAssertFalse(host.isHovered)
        XCTAssertEqual(host.appliedPresentationMode, .minimized)

        // 4. Entering .listening cancels any pending collapse timer immediately.
        host.handlePointerHoverChanged(true)
        XCTAssertEqual(pendingTimers.count, 6)
        XCTAssertTrue(host.hasPendingHoverExit)
        host.apply(state: .listening(rmsBands: [0.4], elapsedMs: 50, activeTarget: nil), isMeetingActive: false)
        XCTAssertTrue(pendingTimers[5].cancelled)
        XCTAssertFalse(host.hasPendingHoverExit)
        XCTAssertEqual(host.appliedPresentationMode, .expanded)

        // Stale timer closure fired during .listening does nothing.
        pendingTimers[5].action()
        XCTAssertEqual(host.appliedPresentationMode, .expanded)

        // Returning to .idle while hovered arms a fresh 2.0s timer.
        host.apply(state: .idle, isMeetingActive: false)
        XCTAssertEqual(host.appliedPresentationMode, .hoverActions)
        XCTAssertTrue(host.hasPendingHoverExit)
        XCTAssertEqual(pendingTimers.count, 7)

        // 5. Entering meetingActive cancels any pending collapse timer immediately.
        host.apply(state: .idle, isMeetingActive: true)
        XCTAssertTrue(pendingTimers[6].cancelled)
        XCTAssertFalse(host.hasPendingHoverExit)
        XCTAssertEqual(host.appliedPresentationMode, .expanded)

        // Pointer exit while active clears hover state without arming a stale collapse timer.
        host.handlePointerHoverChanged(false)
        XCTAssertFalse(host.isHovered)
        XCTAssertFalse(host.hasPendingHoverExit)
        XCTAssertEqual(pendingTimers.count, 7)

        host.apply(state: .idle, isMeetingActive: false)
        XCTAssertEqual(host.appliedPresentationMode, .minimized)
        XCTAssertFalse(host.hasPendingHoverExit)

        // 6. Entering .transcribing, .done, or .error also cancels any pending collapse timer immediately.
        let nonIdleStates: [SpeakState] = [
            .transcribing(progressHint: 0.5),
            .done(charCount: 12, inserted: true),
            .error(code: .audioCaptureFailed, plainMessage: "mic unavailable"),
        ]
        for activeState in nonIdleStates {
            host.handlePointerHoverChanged(true)
            let timerIndex = pendingTimers.count - 1
            XCTAssertTrue(host.hasPendingHoverExit)
            host.apply(state: activeState, isMeetingActive: false)
            XCTAssertTrue(pendingTimers[timerIndex].cancelled)
            XCTAssertFalse(host.hasPendingHoverExit)
            XCTAssertEqual(host.appliedPresentationMode, .expanded)
            host.setHovered(false)
            host.apply(state: .idle, isMeetingActive: false)
        }

        host.hide()
    }

    func testOffscreenRenderAllThreePillStatesAcrossBoringAndFunSkins() throws {
        let skins: [any SpeakSkin] = [
            NativeMinimalSkin(palette: .slateDark),
            PixelBiomeSkin(biome: .sakuraShrine),
        ]
        for skin in skins {
            let (minPng, minLayout, _) = try SpeakOffscreenRenderer.renderPNGBytes(skin: skin, state: .idle, mode: .minimized)
            let (hoverPng, hoverLayout, _) = try SpeakOffscreenRenderer.renderPNGBytes(skin: skin, state: .idle, mode: .hoverActions)
            let (expPng, expLayout, _) = try SpeakOffscreenRenderer.renderPNGBytes(
                skin: skin,
                state: .listening(rmsBands: [0.3, 0.6, 0.9, 0.7, 0.5, 0.4, 0.3, 0.2], elapsedMs: 1_200, activeTarget: nil),
                mode: .expanded
            )
            XCTAssertEqual(minLayout.allRects.count, 12)
            XCTAssertEqual(minLayout.allRects, hoverLayout.allRects)
            XCTAssertEqual(hoverLayout.allRects, expLayout.allRects)

            // Valid PNG magic header & distinct renders for all 3 states.
            let pngMagic = Data([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])
            XCTAssertEqual(minPng.prefix(8), pngMagic)
            XCTAssertEqual(hoverPng.prefix(8), pngMagic)
            XCTAssertEqual(expPng.prefix(8), pngMagic)
            XCTAssertNotEqual(minPng, hoverPng)
            XCTAssertNotEqual(hoverPng, expPng)
            XCTAssertNotEqual(minPng, expPng)
        }
    }

    func testPanelOpenCloseAndSnippetMeetingRPCsThroughServiceDispatcher() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-panel-rpc-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let clock = ManualSpeakClock(initialMs: 1_000)
        let hardMute = HardMuteCoordinator(broker: NoopOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpDir.appendingPathComponent("vault", isDirectory: true), encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(vault: vault, hardMute: hardMute, audioSource: audio, asrEngine: FixtureASREngine(), clock: clock)
        let skinRegistry = SpeakSkinRegistry(initialSkin: "native-minimal")
        let injector = SpeakInputInjector(controller: controller, skinRegistry: skinRegistry, fixtureAudio: audio, manualClock: clock)
        let dispatcher = SpeakServiceDispatcher(controller: controller, skinRegistry: skinRegistry, injector: injector)

        let openedTabs = LockedOptionalTabList()
        let closeCount = LockedCounter()
        dispatcher.onPanelOpen = { tab in openedTabs.append(tab) }
        dispatcher.onPanelClose = { closeCount.increment() }

        let openDefault = try dispatcher.dispatchRequest(
            method: "service.call",
            params: ["service_id": .string("speak"), "action": .string("panel_open"), "arguments": .object([:])]
        )
        XCTAssertEqual(openDefault["open"]?.boolValue, true)
        XCTAssertEqual(openDefault["tab"], .null)

        let openSnippets = try dispatcher.dispatchRequest(
            method: "service.call",
            params: ["service_id": .string("speak"), "action": .string("panel_open"), "arguments": .object(["tab": .string("snippets")])]
        )
        XCTAssertEqual(openSnippets["open"]?.boolValue, true)
        XCTAssertEqual(openSnippets["tab"]?.stringValue, "snippets")

        // Unknown tab fails closed.
        XCTAssertThrowsError(try dispatcher.dispatchRequest(
            method: "service.call",
            params: ["service_id": .string("speak"), "action": .string("panel_open"), "arguments": .object(["tab": .string("invalid")])]
        ))

        let closed = try dispatcher.dispatchRequest(
            method: "service.call",
            params: ["service_id": .string("speak"), "action": .string("panel_close"), "arguments": .object([:])]
        )
        XCTAssertEqual(closed["open"]?.boolValue, false)
        XCTAssertEqual(openedTabs.items, [nil, .snippets])
        XCTAssertEqual(closeCount.value, 1)

        // Snippet + meeting_delete round-trip through dispatcher service.call.
        let upserted = try dispatcher.dispatchRequest(
            method: "service.call",
            params: [
                "service_id": .string("speak"),
                "action": .string("snippet_upsert"),
                "arguments": .object(["id": .string("snip-disp"), "trigger": .string("omw"), "expansion": .string("on my way")]),
            ]
        )
        XCTAssertEqual(upserted["id"]?.stringValue, "snip-disp")
        let readRes = try dispatcher.dispatchRequest(
            method: "service.call",
            params: ["service_id": .string("speak"), "action": .string("snippet_read"), "arguments": .object(["id": .string("snip-disp")])]
        )
        XCTAssertEqual(readRes["expansion"]?.stringValue, "on my way")
        let listRes = try dispatcher.dispatchRequest(
            method: "service.call",
            params: ["service_id": .string("speak"), "action": .string("snippet_list"), "arguments": .object([:])]
        )
        XCTAssertEqual(listRes["snippets"]?.arrayValue?.count, 1)
        let delSnip = try dispatcher.dispatchRequest(
            method: "service.call",
            params: ["service_id": .string("speak"), "action": .string("snippet_delete"), "arguments": .object(["id": .string("snip-disp")])]
        )
        XCTAssertEqual(delSnip["deleted"]?.boolValue, true)

        let started = try dispatcher.dispatchRequest(
            method: "service.call",
            params: ["service_id": .string("speak"), "action": .string("meeting_start"), "arguments": .object(["title": .string("Retro")])]
        )
        let mtgID = try XCTUnwrap(started["id"]?.stringValue)
        _ = try dispatcher.dispatchRequest(
            method: "service.call",
            params: ["service_id": .string("speak"), "action": .string("meeting_stop"), "arguments": .object(["override_text": .string("notes")])]
        )
        let delMtg = try dispatcher.dispatchRequest(
            method: "service.call",
            params: ["service_id": .string("speak"), "action": .string("meeting_delete"), "arguments": .object(["id": .string(mtgID)])]
        )
        XCTAssertEqual(delMtg["deleted"]?.boolValue, true)
    }

    func testStandaloneLocalSettingSyncAndFirstConnectOwodReconciliation() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-sync-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let sockPath = tmpDir.appendingPathComponent("owod.sock").path
        let vaultRoot = tmpDir.appendingPathComponent("products/speak", isDirectory: true)
        let lkgURL = vaultRoot.appendingPathComponent("lkg-config.json")

        // 1. Start standalone (no owod.sock yet) and mutate local speak.* settings.
        let stack = try SpeakDaemonBootstrap.build(
            options: SpeakCLIOptions(),
            socketPath: sockPath,
            vaultRoot: vaultRoot,
            lkgConfigURL: lkgURL,
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmpDir.path]
        )
        defer { stack.close() }
        XCTAssertTrue(stack.isStandalone)

        // Writing display.* is refused cleanly even standalone.
        XCTAssertThrowsError(try stack.dispatcher.applyLocalUserSetting(key: "display.biome", value: .string("cyber-arcade")))

        let updated1 = try stack.dispatcher.applyLocalUserSetting(key: "speak.auto_paste", value: .bool(false))
        XCTAssertFalse(updated1.autoPaste)
        XCTAssertEqual(updated1.standaloneDirtyKeys, ["speak.auto_paste"])

        let updated2 = try stack.dispatcher.applyLocalUserSetting(key: "speak.language", value: .string("es-ES"))
        XCTAssertEqual(updated2.language, "es-ES")
        let updated3 = try stack.dispatcher.applyLocalUserSetting(key: "speak.encrypt", value: .bool(true))
        XCTAssertTrue(updated3.encrypt)
        XCTAssertTrue(stack.controller.vault.isEncryptionEnabled)

        let savedStandaloneLKG = try XCTUnwrap(try SpeakRuntimeConfig.loadLKG(from: lkgURL))
        XCTAssertEqual(savedStandaloneLKG.standaloneDirtyKeys, ["speak.auto_paste", "speak.encrypt", "speak.language"])

        // 2. Now start mock owod where speak.encrypt is explicitly false (owod wins!),
        //    while speak.auto_paste and speak.language are unset (must be seeded via registered config.set!).
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let seededKeysBox = LockedStringList()
        let liveSetKeysBox = LockedStringList()
        let serverErr = LockedStringBox()
        let serverDone = expectation(description: "mock owod handled first-connect reconciliation and live connected config.set")

        DispatchQueue.global().async {
            do {
                let inConn = try server.acceptVerified(timeoutMs: 5_000)
                defer { inConn.close() }

                // 1. hello
                guard case .req(let id1, "hello", _) = try Self.readEnvelope(from: inConn) else {
                    throw OwoCtlError.invalidFrame("expected hello")
                }
                try Self.writeEnvelope(.resOk(id: id1, result: Self.helloResultPayload(sessionId: "ses_0000000000000011")), to: inConn)

                // 2. config.get (explicitly sets speak.encrypt=false only)
                guard case .req(let id2, "config.get", _) = try Self.readEnvelope(from: inConn) else {
                    throw OwoCtlError.invalidFrame("expected config.get")
                }
                try Self.writeEnvelope(.resOk(id: id2, result: [
                    "config_rev": .int(2),
                    "file": .string("config"),
                    "config": .object([
                        "speak.encrypt": .bool(false),
                    ]),
                ]), to: inConn)

                // 3. events.subscribe
                guard case .req(let id3, "events.subscribe", _) = try Self.readEnvelope(from: inConn) else {
                    throw OwoCtlError.invalidFrame("expected events.subscribe")
                }
                try Self.writeEnvelope(.resOk(id: id3, result: ["subscribed": .array([.string("config.changed")])]), to: inConn)

                // 4. service.register (MUST occur before config.set for role=product!)
                guard case .req(let id4, "service.register", _) = try Self.readEnvelope(from: inConn) else {
                    throw OwoCtlError.invalidFrame("expected service.register")
                }
                try Self.writeEnvelope(.resOk(id: id4, result: [
                    "registered": .bool(true),
                    "service_id": .string("speak"),
                    "registry_rev": .int(1),
                ]), to: inConn)

                // 5. Reconciliation config.set on registered inbound session!
                guard case .req(let id5, "config.set", let p5) = try Self.readEnvelope(from: inConn),
                      let entries = p5["entries"]?.arrayValue
                else {
                    throw OwoCtlError.invalidFrame("expected reconciliation config.set after service.register")
                }
                for entry in entries {
                    if let key = entry.objectValue?["key"]?.stringValue {
                        seededKeysBox.append(key)
                    }
                }
                try Self.writeEnvelope(.resOk(id: id5, result: ["config_rev": .int(3), "ok": .bool(true)]), to: inConn)

                // 6. Accept dedicated role=client outbound write socket hello
                let outConn = try server.acceptVerified(timeoutMs: 5_000)
                defer { outConn.close() }
                guard case .req(let oid, "hello", let outHelloParams) = try Self.readEnvelope(from: outConn),
                      outHelloParams["role"]?.stringValue == "client"
                else {
                    throw OwoCtlError.invalidFrame("expected role=client outbound hello")
                }
                try Self.writeEnvelope(.resOk(id: oid, result: Self.helloResultPayload(sessionId: "ses_0000000000000012")), to: outConn)

                // 7. Handle live connected config.set on dedicated role=client outbound write socket (never touching inbound).
                var sawLiveConfigSet = false
                for _ in 0..<4 {
                    let nextEnv = try Self.readEnvelope(from: outConn)
                    switch nextEnv {
                    case .req(let cid, "config.set", let cp):
                        for entry in cp["entries"]?.arrayValue ?? [] {
                            if let key = entry.objectValue?["key"]?.stringValue {
                                liveSetKeysBox.append(key)
                            }
                        }
                        try Self.writeEnvelope(.resOk(id: cid, result: ["config_rev": .int(4), "ok": .bool(true)]), to: outConn)
                        sawLiveConfigSet = true
                    default:
                        throw OwoCtlError.invalidFrame("unexpected outbound envelope: \(nextEnv)")
                    }
                    if sawLiveConfigSet { break }
                }
                guard sawLiveConfigSet else {
                    throw OwoCtlError.invalidFrame("never received live connected config.set on outbound socket")
                }
            } catch {
                serverErr.set(String(describing: error))
            }
            serverDone.fulfill()
        }

        var machine = ReconnectMachine(seed: 42)
        _ = try stack.reconnectToOwod(socketPath: sockPath, machine: &machine)
        XCTAssertFalse(stack.isStandalone)

        // Reconciliation applied: owod won speak.encrypt=false, local seeded speak.auto_paste & speak.language, dirty keys cleared.
        XCTAssertEqual(seededKeysBox.items, ["speak.auto_paste", "speak.language"])
        XCTAssertFalse(stack.controller.vault.isEncryptionEnabled)
        XCTAssertFalse(stack.dispatcher.latestConfig.autoPaste)
        XCTAssertEqual(stack.dispatcher.latestConfig.language, "es-ES")
        XCTAssertEqual(stack.dispatcher.latestConfig.standaloneDirtyKeys, [])
        let reconciledLKG = try XCTUnwrap(try SpeakRuntimeConfig.loadLKG(from: lkgURL))
        XCTAssertEqual(reconciledLKG.standaloneDirtyKeys, [])
        XCTAssertFalse(reconciledLKG.encrypt)
        XCTAssertFalse(reconciledLKG.autoPaste)
        XCTAssertEqual(reconciledLKG.language, "es-ES")

        // 3. Connected local setting change refuses display.* and sends config.set for speak.* on registered session.
        XCTAssertThrowsError(try stack.dispatcher.applyLocalUserSetting(key: "display.biome", value: .string("space")))
        let liveUpdated = try stack.dispatcher.applyLocalUserSetting(key: "speak.language", value: .string("fr-FR"))
        XCTAssertEqual(liveUpdated.language, "fr-FR")
        XCTAssertEqual(liveUpdated.standaloneDirtyKeys, [])

        wait(for: [serverDone], timeout: 5.0)
        XCTAssertNil(serverErr.get())
        XCTAssertEqual(liveSetKeysBox.items, ["speak.language"])
    }

    private static func helloResultPayload(sessionId: String) -> [String: JSONValue] {
        [
            "protocol": .string("owo-ctl"),
            "negotiated_protocol_version": .string("2.0.0"),
            "server_protocol_version": .string("2.0.0"),
            "server_min_protocol_version": .string("2.0.0"),
            "daemon_version": .string("2.0.0"),
            "session_id": .string(sessionId),
            "max_frame_bytes": .int(262_144),
            "ping_interval_ms": .int(0),
            "idle_timeout_ms": .int(45_000),
            "capabilities": .array([.string("commands"), .string("state")]),
            "snapshot": .object(["theme_preset": .string("owo_brass"), "config_rev": .int(1)]),
            "features": .array([.string(FEATURE_INBAND_STREAMS), .string(FEATURE_RPC_CANCEL)]),
            "hub_epoch": .int(1),
        ]
    }

    private static func readEnvelope(from stream: UnixSocketStream) throws -> WireEnvelope {
        let hdr = try stream.readExact(count: FRAME_HEADER_LEN)
        let word = (UInt32(hdr[0]) << 24) | (UInt32(hdr[1]) << 16) | (UInt32(hdr[2]) << 8) | UInt32(hdr[3])
        guard case .json(let len) = try WireCodec.parseWireHeader(word) else {
            throw OwoCtlError.invalidFrame("expected JSON control frame")
        }
        let body = try stream.readExact(count: len)
        return try WireCodec.decodePayload(body)
    }

    private static func writeEnvelope(_ env: WireEnvelope, to stream: UnixSocketStream) throws {
        try stream.writeAll(try WireCodec.encodeEnvelope(env))
    }
}

private final class LockedSkinIDList: @unchecked Sendable {
    private let lock = NSLock()
    private var _items: [SpeakSkinID] = []
    var items: [SpeakSkinID] { lock.withLock { _items } }
    func append(_ id: SpeakSkinID) { lock.withLock { _items.append(id) } }
}

private final class LockedConfigSnapshot: @unchecked Sendable {
    private let lock = NSLock()
    private var displayBiome: String
    private var staleSpeakSkin: String?
    private var encrypt: Bool
    private var computeUnits: String
    private var overlayTTLMs: UInt64
    private var nativeMinimalOnly: Bool
    private var rev: Int64 = 1

    init(
        displayBiome: String = "slate-dark",
        staleSpeakSkin: String? = nil,
        encrypt: Bool,
        computeUnits: String,
        overlayTTLMs: UInt64,
        nativeMinimalOnly: Bool
    ) {
        self.displayBiome = displayBiome
        self.staleSpeakSkin = staleSpeakSkin
        self.encrypt = encrypt
        self.computeUnits = computeUnits
        self.overlayTTLMs = overlayTTLMs
        self.nativeMinimalOnly = nativeMinimalOnly
    }

    func update(displayBiome: String, encrypt: Bool, computeUnits: String, overlayTTLMs: UInt64, nativeMinimalOnly: Bool) {
        lock.withLock {
            self.displayBiome = displayBiome
            self.encrypt = encrypt
            self.computeUnits = computeUnits
            self.overlayTTLMs = overlayTTLMs
            self.nativeMinimalOnly = nativeMinimalOnly
            self.rev += 1
        }
    }

    func clearStaleSpeakSkin() {
        lock.withLock {
            self.staleSpeakSkin = "auto"
            self.rev += 1
        }
    }

    func wireResult() -> [String: JSONValue] {
        lock.withLock {
            var cfg: [String: JSONValue] = [
                "display.biome": .string(displayBiome),
                "speak.encrypt": .bool(encrypt),
                "speak.compute_units": .string(computeUnits),
                "speak.overlay_ttl_ms": JSONValue.fromUInt64(overlayTTLMs),
                "speak.native_minimal_only": .bool(nativeMinimalOnly),
            ]
            if let staleSpeakSkin {
                cfg["speak.skin"] = .string(staleSpeakSkin)
            }
            return [
                "config_rev": .int(rev),
                "file": .string("config"),
                "config": .object(cfg),
            ]
        }
    }
}

private final class LockedStringBox: @unchecked Sendable {
    private let lock = NSLock()
    private var value: String?

    func set(_ s: String) { lock.withLock { value = s } }
    func get() -> String? { lock.withLock { value } }
}

private final class LockedStringList: @unchecked Sendable {
    private let lock = NSLock()
    private var _items: [String] = []
    var items: [String] { lock.withLock { _items } }
    func append(_ s: String) { lock.withLock { _items.append(s) } }
}

private final class LockedOptionalTabList: @unchecked Sendable {
    private let lock = NSLock()
    private var _items: [SpeakPanelTab?] = []
    var items: [SpeakPanelTab?] { lock.withLock { _items } }
    func append(_ tab: SpeakPanelTab?) { lock.withLock { _items.append(tab) } }
}

private final class LockedCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var _value = 0
    var value: Int { lock.withLock { _value } }
    func increment() { lock.withLock { _value += 1 } }
}

private final class LockedBoolFlags: @unchecked Sendable {
    private let lock = NSLock()
    private var values: [String: Bool] = [:]
    private var onceKeys: Set<String> = []

    func record(key: String, value: Bool) {
        lock.withLock {
            values[key] = (values[key] ?? true) && value
        }
    }

    func markOnce(key: String) -> Bool {
        lock.withLock { onceKeys.insert(key).inserted }
    }

    func value(for key: String) -> Bool? {
        lock.withLock { values[key] }
    }
}

private final class NoopOverlayBroker: HardwareOverlayBroker, @unchecked Sendable {
    func acquireOverlayLease(
        config: OverlayLeaseConfig,
        title: String,
        activeTarget: String?,
        nowMs: UInt64,
        context: CallContext?
    ) throws -> ActiveOverlayLease {
        ActiveOverlayLease(
            leaseId: "noop-\(nowMs)",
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
