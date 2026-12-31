import AppKit
import CoreGraphics
import CoreVideo
import CryptoKit
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
import SpeakCameraContract
import SpeakSkin
import XCTest

final class CameraOverlayCompositorTests: XCTestCase {
    // MARK: - Pixel Buffer Helpers

    private func makeTestPixelBuffer(width: Int = 1280, height: Int = 720, fill: (UInt8, UInt8, UInt8, UInt8) = (0x24, 0x36, 0x48, 0xFF)) throws -> CVPixelBuffer {
        var pb: CVPixelBuffer?
        let attrs: [CFString: Any] = [
            kCVPixelBufferCGImageCompatibilityKey: true,
            kCVPixelBufferCGBitmapContextCompatibilityKey: true,
            kCVPixelBufferMetalCompatibilityKey: true,
        ]
        let status = CVPixelBufferCreate(
            kCFAllocatorDefault,
            width,
            height,
            kCVPixelFormatType_32BGRA,
            attrs as CFDictionary,
            &pb
        )
        XCTAssertEqual(status, kCVReturnSuccess)
        let buffer = try XCTUnwrap(pb)

        CVPixelBufferLockBaseAddress(buffer, [])
        defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
        let base = try XCTUnwrap(CVPixelBufferGetBaseAddress(buffer)).assumingMemoryBound(to: UInt8.self)
        let bytesPerRow = CVPixelBufferGetBytesPerRow(buffer)
        for y in 0..<height {
            let row = base + y * bytesPerRow
            for x in 0..<width {
                // BGRA layout
                row[x * 4 + 0] = fill.2
                row[x * 4 + 1] = fill.1
                row[x * 4 + 2] = fill.0
                row[x * 4 + 3] = fill.3
            }
        }
        return buffer
    }

    private func snapshotPixelBufferBytes(_ buffer: CVPixelBuffer) throws -> Data {
        CVPixelBufferLockBaseAddress(buffer, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(buffer, .readOnly) }
        let base = try XCTUnwrap(CVPixelBufferGetBaseAddress(buffer))
        let height = CVPixelBufferGetHeight(buffer)
        let bytesPerRow = CVPixelBufferGetBytesPerRow(buffer)
        return Data(bytes: base, count: height * bytesPerRow)
    }

    private func rgbaBytes(from cgImage: CGImage) throws -> (bytes: [UInt8], width: Int, height: Int) {
        let w = cgImage.width
        let h = cgImage.height
        var buf = [UInt8](repeating: 0, count: w * h * 4)
        let colorSpace = CGColorSpaceCreateDeviceRGB()
        let bitmapInfo = CGImageAlphaInfo.premultipliedLast.rawValue | CGBitmapInfo.byteOrder32Big.rawValue
        let drawn = buf.withUnsafeMutableBytes { rawPtr -> Bool in
            guard let ctx = CGContext(
                data: rawPtr.baseAddress,
                width: w,
                height: h,
                bitsPerComponent: 8,
                bytesPerRow: w * 4,
                space: colorSpace,
                bitmapInfo: bitmapInfo
            ) else {
                return false
            }
            ctx.clear(CGRect(x: 0, y: 0, width: w, height: h))
            ctx.draw(cgImage, in: CGRect(x: 0, y: 0, width: w, height: h))
            return true
        }
        XCTAssertTrue(drawn)
        return (buf, w, h)
    }

    private func sha256Hex(_ bytes: [UInt8]) -> String {
        SHA256.hash(data: Data(bytes)).map { String(format: "%02x", $0) }.joined()
    }

    private func countNonZeroAlphaPixels(in rgba: [UInt8], width: Int, rect: CGRect) -> Int {
        let x0 = max(0, Int(rect.minX))
        let y0 = max(0, Int(rect.minY))
        let x1 = min(width, Int(rect.maxX))
        let y1 = min(rgba.count / (width * 4), Int(rect.maxY))
        var count = 0
        for y in y0..<y1 {
            for x in x0..<x1 {
                if rgba[(y * width + x) * 4 + 3] > 0 {
                    count += 1
                }
            }
        }
        return count
    }

    private func makeTempDir(_ prefix: String) throws -> URL {
        let dir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    // MARK: - 1. All 10 Biome Specs & Distinct Face-Safe Visual Output

    func testAllTenBiomesHaveDistinctSpecsAndFaceSafeVisualOutput() throws {
        XCTAssertEqual(SpeakBiomeID.allCases.count, 10)
        XCTAssertEqual(CameraOverlayBiomeSpec.allFunSpecs.count, 10)

        var frameStyles = Set<CameraOverlayFrameStyle>()
        var cornerAccents = Set<CameraOverlayCornerAccent>()
        var badgeTags = Set<String>()
        for biome in SpeakBiomeID.allCases {
            let spec = CameraOverlayBiomeSpec.fun(biome)
            XCTAssertEqual(spec.biome, biome)
            XCTAssertEqual(SpeakBiomeVisualSpec.fun(biome).cameraOverlay, spec)
            XCTAssertGreaterThan(spec.idleCornerAlpha, 0.0)
            XCTAssertLessThanOrEqual(spec.idleCornerAlpha, 1.0)
            frameStyles.insert(spec.frameStyle)
            cornerAccents.insert(spec.cornerAccent)
            badgeTags.insert(spec.badgeTag)
        }
        XCTAssertEqual(frameStyles.count, 10, "each biome must have a unique frameStyle")
        XCTAssertEqual(cornerAccents.count, 10, "each biome must have a unique cornerAccent")
        XCTAssertEqual(badgeTags.count, 10, "each biome must have a unique badgeTag")

        guard !SpeakSkinGuard.isCompileTimeNativeMinimalOnly else {
            // Under -DNATIVE_MINIMAL_ONLY, Fun biome rendering is intentionally clamped to native-minimal.
            let compositor = CameraOverlayCompositor()
            let state = CameraOverlayState(enabled: true, recording: false, meeting: false, skin: "pixel-biome", biome: "space")
            XCTAssertTrue(compositor.isPassthrough(state: state))
            XCTAssertNil(compositor.renderOverlayCGImage(state: state, width: 640, height: 360))
            return
        }

        let compositor = CameraOverlayCompositor(skinGuard: SpeakSkinGuard(runtimeNativeMinimalOnly: false, environment: [:]))
        var renderedHashes = Set<String>()
        let w = 640
        let h = 360
        let faceSafeCenter = CGRect(x: Double(w) * 0.20, y: Double(h) * 0.20, width: Double(w) * 0.60, height: Double(h) * 0.60)

        for biome in SpeakBiomeID.allCases {
            let idleState = CameraOverlayState(
                enabled: true,
                recording: false,
                meeting: false,
                skin: "pixel-biome",
                biome: biome.rawValue,
                palette: "slate-dark",
                elapsedSec: 0,
                reduceMotion: false
            )
            let cgImage = try XCTUnwrap(compositor.renderOverlayCGImage(state: idleState, width: w, height: h))
            let (rgba, imgW, imgH) = try rgbaBytes(from: cgImage)
            XCTAssertEqual(imgW, w)
            XCTAssertEqual(imgH, h)

            // Center 60%x60% face-safe zone must have ZERO non-transparent pixels.
            let centerNonZero = countNonZeroAlphaPixels(in: rgba, width: w, rect: faceSafeCenter)
            XCTAssertEqual(centerNonZero, 0, "biome \(biome.rawValue) obscured face-safe center region")

            // Outer frame must actually draw corner artwork.
            let totalNonZero = countNonZeroAlphaPixels(in: rgba, width: w, rect: CGRect(x: 0, y: 0, width: w, height: h))
            XCTAssertGreaterThan(totalNonZero, 200, "biome \(biome.rawValue) drew too few corner pixels")

            let digest = sha256Hex(rgba)
            XCTAssertTrue(renderedHashes.insert(digest).inserted, "biome \(biome.rawValue) collided visually with another biome")

            // Active meeting state must also leave face-safe center 100% transparent.
            let activeState = CameraOverlayState(
                enabled: true,
                recording: true,
                meeting: true,
                skin: "pixel-biome",
                biome: biome.rawValue,
                palette: "slate-dark",
                elapsedSec: 42,
                reduceMotion: false
            )
            let activeImg = try XCTUnwrap(compositor.renderOverlayCGImage(state: activeState, width: w, height: h))
            let (activeRgba, _, _) = try rgbaBytes(from: activeImg)
            XCTAssertEqual(
                countNonZeroAlphaPixels(in: activeRgba, width: w, rect: faceSafeCenter),
                0,
                "active biome \(biome.rawValue) obscured face-safe center region"
            )
        }
        XCTAssertEqual(renderedHashes.count, 10)
    }

    // MARK: - 2. All 5 Enterprise Boring Palettes & NATIVE_MINIMAL_ONLY Clamp

    func testEnterpriseBoringFourPalettesIdlePassthroughAndZeroOwOChrome() throws {
        XCTAssertEqual(SpeakBoringPaletteID.allCases.count, 5)
        XCTAssertEqual(CameraOverlayEnterpriseSpec.allBoringSpecs.count, 5)

        let compositor = CameraOverlayCompositor(skinGuard: SpeakSkinGuard(runtimeNativeMinimalOnly: false, environment: [:]))
        var paletteDigests = Set<String>()
        let w = 640
        let h = 360
        let faceSafeCenter = CGRect(x: Double(w) * 0.20, y: Double(h) * 0.20, width: Double(w) * 0.60, height: Double(h) * 0.60)
        let topLeftRect = CGRect(x: 0, y: 0, width: Double(w) * 0.35, height: Double(h) * 0.25)

        for palette in SpeakBoringPaletteID.allCases {
            XCTAssertNil(SpeakBiomeVisualSpec.boring(palette).cameraOverlay)

            // Idle Boring frame is 100% zero-work passthrough.
            let idleState = CameraOverlayState(
                enabled: true,
                recording: false,
                meeting: false,
                skin: "native-minimal",
                biome: "ancient-temple",
                palette: palette.rawValue,
                elapsedSec: 0,
                reduceMotion: false
            )
            XCTAssertTrue(compositor.isPassthrough(state: idleState))
            XCTAssertTrue(CameraOverlayCompositor.overlayPrimitives(for: idleState, width: w, height: h).isEmpty)

            let idlePB = try makeTestPixelBuffer(width: 320, height: 180)
            let before = try snapshotPixelBufferBytes(idlePB)
            XCTAssertFalse(compositor.composite(onto: idlePB, state: idleState))
            let after = try snapshotPixelBufferBytes(idlePB)
            XCTAssertEqual(before, after, "Boring idle must leave CVPixelBuffer byte-for-byte untouched")

            // Active Meeting ("REC 01:05") & Active Dictation ("DICTATING") omit all OwO/Buddy/biome chrome.
            let meetingState = CameraOverlayState(
                enabled: true,
                recording: true,
                meeting: true,
                skin: "native-minimal",
                biome: "cyber-arcade",
                palette: palette.rawValue,
                elapsedSec: 65,
                reduceMotion: true
            )
            let meetingPrims = CameraOverlayCompositor.overlayPrimitives(for: meetingState, width: w, height: h)
            let meetingTexts = meetingPrims.compactMap { prim -> String? in
                if case .text(_, _, _, _, let content, _, _, _, _, _) = prim { return content }
                return nil
            }
            XCTAssertEqual(meetingTexts, ["REC 01:05"])
            for text in meetingTexts {
                XCTAssertFalse(text.localizedCaseInsensitiveContains("owo"))
                XCTAssertFalse(text.localizedCaseInsensitiveContains("buddy"))
                XCTAssertFalse(text.localizedCaseInsensitiveContains("arcade"))
            }

            let dictState = CameraOverlayState(
                enabled: true,
                recording: true,
                meeting: false,
                skin: "native-minimal",
                biome: "halloween",
                palette: palette.rawValue,
                elapsedSec: 12,
                reduceMotion: true
            )
            let dictTexts = CameraOverlayCompositor.overlayPrimitives(for: dictState, width: w, height: h).compactMap { prim -> String? in
                if case .text(_, _, _, _, let content, _, _, _, _, _) = prim { return content }
                return nil
            }
            XCTAssertEqual(dictTexts, ["DICTATING"])

            // Render active meeting pill and verify top-left placement, face-safe center, and distinct palette tokens.
            let img = try XCTUnwrap(compositor.renderOverlayCGImage(state: meetingState, width: w, height: h))
            let (rgba, _, _) = try rgbaBytes(from: img)
            XCTAssertEqual(countNonZeroAlphaPixels(in: rgba, width: w, rect: faceSafeCenter), 0)
            XCTAssertGreaterThan(countNonZeroAlphaPixels(in: rgba, width: w, rect: topLeftRect), 100)
            XCTAssertTrue(paletteDigests.insert(sha256Hex(rgba)).inserted, "Boring palette \(palette.rawValue) should produce distinct overlay pixels")
        }
        XCTAssertEqual(paletteDigests.count, 5)

        // Unified display.biome: passing any of the 5 minimal packs in state.biome resolves its tokens directly
        // even when state.palette is left at the default "slate-dark", and keeps idle passthrough intact.
        var biomeDrivenDigests = Set<String>()
        for minimalPack in SpeakBoringPaletteID.allCases {
            let idleMinimal = CameraOverlayState(
                enabled: true,
                recording: false,
                meeting: false,
                skin: "native-minimal",
                biome: minimalPack.rawValue,
                palette: "slate-dark"
            )
            XCTAssertTrue(compositor.isPassthrough(state: idleMinimal))

            let activeMinimal = CameraOverlayState(
                enabled: true,
                recording: true,
                meeting: true,
                skin: "native-minimal",
                biome: minimalPack.rawValue,
                palette: "slate-dark",
                elapsedSec: 65,
                reduceMotion: true
            )
            let minimalImg = try XCTUnwrap(compositor.renderOverlayCGImage(state: activeMinimal, width: w, height: h))
            let (minimalRgba, _, _) = try rgbaBytes(from: minimalImg)
            XCTAssertTrue(
                biomeDrivenDigests.insert(sha256Hex(minimalRgba)).inserted,
                "minimal biome '\(minimalPack.rawValue)' must drive its distinct palette tokens"
            )
        }
        XCTAssertEqual(biomeDrivenDigests, paletteDigests)

        // Runtime NATIVE_MINIMAL_ONLY guard clamps Fun pixel-biome request to Enterprise Boring.
        let enforcedGuard = SpeakSkinGuard(runtimeNativeMinimalOnly: true, environment: [:])
        let enforcedCompositor = CameraOverlayCompositor(skinGuard: enforcedGuard)
        let funIdleRequest = CameraOverlayState(enabled: true, recording: false, meeting: false, skin: "pixel-biome", biome: "space")
        XCTAssertTrue(enforcedCompositor.isPassthrough(state: funIdleRequest))

        let funActiveRequest = CameraOverlayState(enabled: true, recording: true, meeting: true, skin: "pixel-biome", biome: "space", elapsedSec: 5)
        let enforcedPrims = CameraOverlayCompositor.overlayPrimitives(for: funActiveRequest, width: w, height: h, skinGuard: enforcedGuard)
        let enforcedTexts = enforcedPrims.compactMap { prim -> String? in
            if case .text(_, _, _, _, let content, _, _, _, _, _) = prim { return content }
            return nil
        }
        XCTAssertEqual(enforcedTexts, ["REC 00:05"], "enforced guard must suppress biome tag and Fun chrome")
    }

    // MARK: - 3. Cache Hits, State-Change Invalidation, and Zero-Work Passthrough

    func testCompositorCacheHitInvalidationAndDisabledPassthrough() throws {
        let compositor = CameraOverlayCompositor()
        let pb = try makeTestPixelBuffer(width: 1280, height: 720)
        let originalBytes = try snapshotPixelBufferBytes(pb)

        // 1. Disabled overlay is zero-work passthrough with zero pixel modification.
        let disabledState = CameraOverlayState(
            enabled: false,
            recording: true,
            meeting: true,
            skin: "native-minimal",
            biome: "ancient-temple",
            palette: "slate-dark",
            elapsedSec: 10
        )
        XCTAssertFalse(compositor.composite(onto: pb, state: disabledState))
        XCTAssertEqual(compositor.passthroughCount, 1)
        XCTAssertEqual(compositor.overlayRenderCount, 0)
        XCTAssertEqual(compositor.cacheHitCount, 0)
        XCTAssertEqual(try snapshotPixelBufferBytes(pb), originalBytes)

        // 2. Active state renders overlay once and hits cache on subsequent frames.
        let activeT10 = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "native-minimal",
            biome: "ancient-temple",
            palette: "slate-dark",
            elapsedSec: 10,
            reduceMotion: false
        )
        XCTAssertTrue(compositor.composite(onto: pb, state: activeT10))
        let afterT10 = try snapshotPixelBufferBytes(pb)
        XCTAssertNotEqual(afterT10, originalBytes, "active overlay must composite onto CVPixelBuffer")
        XCTAssertEqual(compositor.overlayRenderCount, 1)
        XCTAssertEqual(compositor.cacheHitCount, 0)

        let pb2 = try makeTestPixelBuffer(width: 1280, height: 720)
        let pb3 = try makeTestPixelBuffer(width: 1280, height: 720)
        XCTAssertTrue(compositor.composite(onto: pb2, state: activeT10))
        XCTAssertTrue(compositor.composite(onto: pb3, state: activeT10))
        XCTAssertEqual(compositor.overlayRenderCount, 1, "identical state must reuse cached CIImage")
        XCTAssertEqual(compositor.cacheHitCount, 2)
        XCTAssertEqual(try snapshotPixelBufferBytes(pb2), afterT10, "cached compositing must be deterministic")

        // 3. 1 Hz elapsedSec tick invalidates cache and updates rendered timer pixels.
        let activeT11 = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "native-minimal",
            biome: "ancient-temple",
            palette: "slate-dark",
            elapsedSec: 11,
            reduceMotion: false
        )
        let pb4 = try makeTestPixelBuffer(width: 1280, height: 720)
        XCTAssertTrue(compositor.composite(onto: pb4, state: activeT11))
        XCTAssertEqual(compositor.overlayRenderCount, 2)
        XCTAssertEqual(compositor.cacheHitCount, 2)
        XCTAssertNotEqual(try snapshotPixelBufferBytes(pb4), afterT10, "1 Hz elapsedSec update must refresh pill pixels")

        // 4. Separate source -> destination compositing reuses cache cleanly.
        let srcPB = try makeTestPixelBuffer(width: 1280, height: 720)
        let dstPB = try makeTestPixelBuffer(width: 1280, height: 720, fill: (0, 0, 0, 0xFF))
        XCTAssertTrue(compositor.composite(source: srcPB, destination: dstPB, state: activeT11))
        XCTAssertEqual(compositor.overlayRenderCount, 2)
        XCTAssertEqual(compositor.cacheHitCount, 3)
        XCTAssertEqual(try snapshotPixelBufferBytes(dstPB), try snapshotPixelBufferBytes(pb4))
    }

    // MARK: - 4. CameraExtensionActivationGuard

    func testCameraExtensionActivationGuardAllFiveStates() throws {
        let tmp = try makeTempDir("owo-cam-ext-guard")
        defer { try? FileManager.default.removeItem(at: tmp) }

        let fakeApps = tmp.appendingPathComponent("Applications", isDirectory: true)
        let fakeDownloads = tmp.appendingPathComponent("Downloads", isDirectory: true)
        try FileManager.default.createDirectory(at: fakeApps, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: fakeDownloads, withIntermediateDirectories: true)

        let guardCheck = CameraExtensionActivationGuard(applicationsPrefix: fakeApps.path)

        // 1. App in Applications without embedded .systemextension -> .devBuildNoExtension
        let devApp = fakeApps.appendingPathComponent("OwO Speak.app", isDirectory: true)
        try FileManager.default.createDirectory(at: devApp.appendingPathComponent("Contents/MacOS"), withIntermediateDirectories: true)
        XCTAssertEqual(guardCheck.evaluate(bundleURL: devApp), .devBuildNoExtension)
        XCTAssertFalse(CameraExtensionActivationGuard.canActivate(.devBuildNoExtension))

        try FileManager.default.createDirectory(
            at: devApp.appendingPathComponent("Contents/Library/SystemExtensions/unrelated.systemextension"),
            withIntermediateDirectories: true
        )
        XCTAssertEqual(guardCheck.evaluate(bundleURL: devApp), .devBuildNoExtension)

        // 2. App outside Applications WITH embedded .systemextension -> .unsupportedLocation
        let downloadsApp = fakeDownloads.appendingPathComponent("OwO Speak.app", isDirectory: true)
        try FileManager.default.createDirectory(
            at: downloadsApp.appendingPathComponent("Contents/Library/SystemExtensions/\(CameraBridgeConstants.extensionBundleIdentifier).systemextension"),
            withIntermediateDirectories: true
        )
        XCTAssertEqual(guardCheck.evaluate(bundleURL: downloadsApp), .unsupportedLocation)
        XCTAssertFalse(CameraExtensionActivationGuard.canActivate(.unsupportedLocation))

        // 3. App inside Applications WITH embedded .systemextension -> .notInstalled / .needsApproval / .active
        let installedExt = devApp.appendingPathComponent("Contents/Library/SystemExtensions/\(CameraBridgeConstants.extensionBundleIdentifier).systemextension")
        try FileManager.default.createDirectory(at: installedExt, withIntermediateDirectories: true)
        XCTAssertEqual(guardCheck.evaluate(bundleURL: devApp, isExtensionActive: false, needsUserApproval: false), .notInstalled)
        XCTAssertTrue(CameraExtensionActivationGuard.canActivate(.notInstalled))

        XCTAssertEqual(guardCheck.evaluate(bundleURL: devApp, isExtensionActive: false, needsUserApproval: true), .needsApproval)
        XCTAssertTrue(CameraExtensionActivationGuard.canActivate(.needsApproval))

        XCTAssertEqual(guardCheck.evaluate(bundleURL: devApp, isExtensionActive: true, needsUserApproval: false), .active)
        XCTAssertFalse(CameraExtensionActivationGuard.canActivate(.active))
    }

    private final class SetupEffects: @unchecked Sendable {
        private let lock = NSLock()
        private var granted = false
        private var calls: [SpeakSetupTarget] = []
        private var finish: (@Sendable () -> Void)?
        var requests: [SpeakSetupTarget] { lock.withLock { calls } }
        var permissions: SpeakPermissionsSnapshot {
            lock.withLock { .init(microphone: .denied, speech: .restricted, accessibility: .denied,
                                   camera: granted ? .granted : .notDetermined) }
        }
        func perform(_ target: SpeakSetupTarget, _ completion: @escaping @Sendable () -> Void) {
            lock.withLock { calls.append(target); finish = completion }
        }
        func grantCamera() {
            let callback = lock.withLock { granted = true; return finish }
            callback?()
        }
    }

    func testSetupReadinessRequiresDiscoveryAndPermission() {
        let permissions = SpeakPermissionsSnapshot(micGranted: true, speechGranted: true, accessibilityTrusted: true, cameraGranted: true)
        for state in [CameraExtensionStatus.devBuildNoExtension, .unsupportedLocation, .needsApproval, .activating, .restartRequired, .notInstalled, .activationFailed] {
            let status = SpeakSetupStatus(permissions: permissions, extensionStatus: state)
            XCTAssertFalse(status.cameraReady)
        }
        XCTAssertFalse(SpeakSetupStatus(permissions: permissions, extensionStatus: .active).cameraReady)
        XCTAssertTrue(SpeakSetupStatus(permissions: permissions, extensionStatus: .active, devicePresent: true).cameraReady)
        let missing = SetupEffects().permissions
        XCTAssertFalse(SpeakSetupStatus(permissions: missing, extensionStatus: .active, devicePresent: true).cameraReady)
        XCTAssertEqual(missing.microphone.actionTitle, "Settings")
        XCTAssertNil(missing.speech.actionTitle)
        XCTAssertEqual(missing.camera.actionTitle, "Allow")
        XCTAssertNil(permissions.camera.actionTitle)
    }

    // MARK: - 5. Dispatcher RPCs + Studio Settings Row & Offscreen Parity

    @MainActor
    func testDispatcherCameraRPCsAndStudioSettingsCameraOverlayRow() async throws {
        let tmp = try makeTempDir("owo-cam-studio")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let vaultRoot = tmp.appendingPathComponent("vault", isDirectory: true)
        let lkgURL = vaultRoot.appendingPathComponent("lkg-config.json", isDirectory: false)
        let vault = try SpeakVault(rootDirectory: vaultRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let clock = ManualSpeakClock(initialMs: 1_000)
        let hardMute = HardMuteCoordinator(broker: StubSkinOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(vault: vault, hardMute: hardMute, audioSource: audio, asrEngine: StubSkinASREngine(), clock: clock)
        let registry = SpeakSkinRegistry(initialSkin: "pixel-biome", initialBiome: "space", initialPalette: "nord-clean")
        let injector = SpeakInputInjector(controller: controller, skinRegistry: registry, fixtureAudio: audio)
        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: registry,
            injector: injector,
            capturesRoot: tmp.appendingPathComponent("captures"),
            lkgConfigURL: lkgURL,
            initialConfig: SpeakRuntimeConfig(skinOverride: "pixel-biome", displayBiome: "space", displayPalette: "nord-clean")
        )

        XCTAssertThrowsError(try dispatcher.dispatchRequest(method: "speak.setup_request", params: ["target": .string("camera")]))
        let adapter = FakeTccOsAdapter(
            microphone: .denied,
            speech: .restricted,
            camera: .notDetermined,
            holdMediaPrompts: true
        )
        let cameraPort = StaticCameraExtensionPort(snapshot: CameraExtensionSnapshot(extensionStatus: .notInstalled))
        dispatcher.permissions = SpeakPermissions(
            adapter: adapter,
            cameraExtension: cameraPort,
            guiCapable: true,
            clock: clock
        )
        XCTAssertThrowsError(try dispatcher.dispatchRequest(method: "speak.setup_request", params: ["target": .string("invalid")]))
        XCTAssertThrowsError(try dispatcher.dispatchRequest(method: "speak.setup_request", params: ["target": .string("camera_extension")]))
        XCTAssertEqual(adapter.cameraPromptCount, 0)
        let request = ["target": JSONValue.string("camera")]
        _ = try dispatcher.dispatchRequest(method: "speak.setup_request", params: request)
        XCTAssertThrowsError(try dispatcher.dispatchRequest(method: "speak.setup_request", params: request))
        XCTAssertEqual(adapter.cameraPromptCount, 1)
        adapter.completeCameraPrompt(.granted)
        XCTAssertThrowsError(try dispatcher.dispatchRequest(method: "speak.setup_request", params: request))

        // A reply can time out after the owner accepts the request. Do not retry
        // through standalone dispatch or send a second OS request.
        let connected = SpeakServiceDispatcher(
            controller: controller, skinRegistry: registry, injector: injector,
            capturesRoot: tmp.appendingPathComponent("captures"), lkgConfigURL: lkgURL,
            initialConfig: dispatcher.latestConfig
        )
        SpeakTestPlanes.bind(connected, SpeakFakeControlPlane(standalone: false))
        let timedOutAdapter = FakeTccOsAdapter(
            microphone: .denied,
            speech: .restricted,
            camera: .notDetermined,
            holdMediaPrompts: true
        )
        connected.permissions = SpeakPermissions(
            adapter: timedOutAdapter,
            cameraExtension: StaticCameraExtensionPort(snapshot: CameraExtensionSnapshot(extensionStatus: .notInstalled)),
            guiCapable: true,
            clock: clock
        )
        let client = SpeakUIActions(dispatcher: connected) { call in
            _ = try connected.dispatchRequest(method: "service.call", params: encodeToJSONObject(call))
            throw OwoCtlError.timeout("simulated lost setup response")
        }
        XCTAssertThrowsError(try client.call("setup_request", request)) { error in
            XCTAssertEqual(error as? OwoCtlError, .timeout("simulated lost setup response"))
        }
        XCTAssertEqual(timedOutAdapter.cameraPromptCount, 1)
        for invalid in ["", "camera ", "Camera", "video", "system", "camera_extension.extra"] {
            XCTAssertThrowsError(try dispatcher.dispatchRequest(method: "speak.setup_request", params: ["target": .string(invalid)]))
        }
        XCTAssertEqual(adapter.cameraPromptCount, 1)

        // Initial RPC state (clamped to active minimal palette under NATIVE_MINIMAL_ONLY).
        let statusBefore = try dispatcher.dispatchRequest(method: "speak.camera_status", params: [:])
        XCTAssertEqual(statusBefore["setup"]?.objectValue?["extension_status"], .string("not_installed"))
        XCTAssertEqual(statusBefore["setup"]?.objectValue?["camera_ready"], .bool(false))
        XCTAssertEqual(statusBefore["enabled"]?.boolValue, false)
        let expectedBiome = SpeakSkinGuard.isCompileTimeNativeMinimalOnly ? "nord-clean" : "space"
        XCTAssertEqual(statusBefore["biome"]?.stringValue, expectedBiome)
        XCTAssertEqual(statusBefore["palette"]?.stringValue, "nord-clean")
        let expectedSkin = SpeakSkinGuard.isCompileTimeNativeMinimalOnly ? "native-minimal" : "pixel-biome"
        XCTAssertEqual(statusBefore["skin"]?.stringValue, expectedSkin)

        // Switching to a clean minimal pack ("paper-light") emits "paper-light" in speak.camera_status (never "ancient-temple").
        _ = try dispatcher.applyGlobalDisplayBiome("paper-light")
        let minimalCamStatus = try dispatcher.dispatchRequest(method: "speak.camera_status", params: [:])
        XCTAssertEqual(minimalCamStatus["skin"]?.stringValue, "native-minimal")
        XCTAssertEqual(minimalCamStatus["biome"]?.stringValue, "paper-light")
        XCTAssertEqual(minimalCamStatus["palette"]?.stringValue, "paper-light")

        // Restore prior biome before continuing test.
        if !SpeakSkinGuard.isCompileTimeNativeMinimalOnly {
            _ = try dispatcher.applyGlobalDisplayBiome("space")
        }

        // Toggle via speak.camera_overlay_set -> persists LKG & updates speak.status.
        let setOn = try dispatcher.dispatchRequest(method: "speak.camera_overlay_set", params: ["enabled": .bool(true)])
        XCTAssertEqual(setOn["enabled"]?.boolValue, true)
        let lkg = try XCTUnwrap(SpeakRuntimeConfig.loadLKG(from: lkgURL))
        XCTAssertTrue(lkg.cameraOverlay)
        XCTAssertTrue(lkg.standaloneDirtyKeys.contains("speak.camera_overlay"))

        let speakStatus = try dispatcher.dispatchRequest(method: "speak.status", params: [:])
        XCTAssertEqual(speakStatus["camera_overlay"]?.boolValue, true)

        // Toggle speak.normalize_contractions via applyLocalUserSetting -> persists LKG & hot-applies to controller.
        XCTAssertFalse(controller.currentPostProcessorConfig.normalizeContractions)
        _ = try dispatcher.applyLocalUserSetting(key: "speak.normalize_contractions", value: .bool(true))
        XCTAssertTrue(controller.currentPostProcessorConfig.normalizeContractions)
        let lkgContractions = try XCTUnwrap(SpeakRuntimeConfig.loadLKG(from: lkgURL))
        XCTAssertTrue(lkgContractions.normalizeContractions)

        // Toggle speak.filter_disfluencies via applyLocalUserSetting -> persists LKG & hot-applies to controller.
        XCTAssertFalse(controller.currentPostProcessorConfig.filterDisfluencies)
        _ = try dispatcher.applyLocalUserSetting(key: "speak.filter_disfluencies", value: .bool(true))
        XCTAssertTrue(controller.currentPostProcessorConfig.filterDisfluencies)
        let lkgDisfluencies = try XCTUnwrap(SpeakRuntimeConfig.loadLKG(from: lkgURL))
        XCTAssertTrue(lkgDisfluencies.filterDisfluencies)

        // Studio Store + WindowController Settings tab wraps in NSScrollView & reflects Camera Overlay + Camera permission.
        let uiActions = SpeakUIActions(dispatcher: dispatcher) { _ in throw OwoCtlError.invalidParams("unexpected RPC") }
        let studioBackend = SpeakStudioControlBackend(
            initialSnapshot: SpeakStudioDaemonSnapshot(
                config: dispatcher.latestConfig,
                theme: SpeakStudioThemeState(from: NativeMinimalSkin(palette: .nordClean)),
                isNativeMinimalOnlyEnforced: registry.isNativeMinimalOnlyEnforced,
                isSyncedToOwod: false,
                permissions: SpeakPermissionsSnapshot(micGranted: true, speechGranted: true, accessibilityTrusted: true, cameraGranted: true),
                cameraExtensionStatus: .notInstalled
            ),
            serviceCall: { action, arguments in
                try uiActions.call(action, arguments)
            },
            standaloneUpdateSetting: { key, value in
                let updated = try dispatcher.applyLocalUserSetting(key: key, value: value)
                return SpeakStudioSettingUpdateResult(
                    appliedConfig: updated,
                    appliedTheme: SpeakStudioThemeState(from: registry.currentSkin),
                    appliedNativeMinimalOnlyEnforced: registry.isNativeMinimalOnlyEnforced
                )
            }
        )
        let store = SpeakStudioStore(backend: studioBackend, copiedFeedbackDurationNs: nil)
        XCTAssertTrue(store.currentSnapshot.permissions.cameraGranted)
        XCTAssertEqual(store.currentSnapshot.cameraExtensionStatus, .notInstalled)
        let vcRow = try XCTUnwrap(store.renderState.settingsTab.permissionRows.first(where: { $0.target == .cameraExtension }))
        XCTAssertEqual(vcRow.status, "Not Installed")
        XCTAssertEqual(vcRow.actionTitle, "Enable")
        let setupOk = await store.requestSetup(.cameraExtension)
        XCTAssertTrue(setupOk)
        XCTAssertEqual(adapter.cameraPromptCount, 1)
        XCTAssertEqual(cameraPort.activateCount, 1)

        let overlayOk = await store.setOverlay(false)
        XCTAssertTrue(overlayOk)
        store.apply(config: dispatcher.latestConfig, isNativeMinimalOnlyEnforced: registry.isNativeMinimalOnlyEnforced)
        XCTAssertFalse(store.renderState.settingsTab.cameraOverlay)
        XCTAssertFalse(dispatcher.latestConfig.cameraOverlay)

        // WindowController Settings tab uses NSScrollView so rows never clip.
        store.selectTab(.settings)
        let windowController = SpeakStudioWindowController(store: store)
        XCTAssertEqual(windowController.windowFrame.size, NSSize(width: 660, height: 462))

        // Offscreen `speak-panel` Settings parity includes Camera Overlay & Camera permission, with zero OwO/Buddy brand jargon in Boring.
        let prims = SpeakOffscreenRenderer.renderStudioPanelPrimitives(
            layout: SpeakStudioLayout(),
            renderState: store.renderState
        )
        let texts = prims.compactMap { prim -> String? in
            if case .text(_, _, _, _, let content, _, _, _, _, _) = prim { return content }
            return nil
        }
        XCTAssertTrue(texts.contains("Speak"))
        XCTAssertFalse(texts.contains("OWO SPEAK"))
        XCTAssertTrue(texts.contains("Camera Overlay"))
        XCTAssertTrue(texts.contains("Virtual Camera"))
        XCTAssertTrue(texts.contains("Not Installed"))
        XCTAssertTrue(texts.contains("Camera"))
        XCTAssertFalse(texts.contains(where: { $0.localizedCaseInsensitiveContains("owo speak") || $0.localizedCaseInsensitiveContains("buddy") }))
    }

    func testTicket612UnifiedLiveNativeMinimalOnlyEnforcementAcrossDispatcherBridgeCompositorAndValidator() throws {
        // 1. Canonical NATIVE_MINIMAL_ONLY clamping clamps both skin AND pixel biome -> active minimal palette.
        let unclamped = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "pixel-biome",
            biome: "cyber-arcade",
            palette: "nord-clean",
            elapsedSec: 12,
            reduceMotion: false
        )
        let clamped = unclamped.clamped(nativeMinimalOnly: true)
        XCTAssertEqual(clamped.skin, "native-minimal")
        XCTAssertEqual(clamped.biome, "nord-clean", "pixel biome must clamp to active minimal palette")
        XCTAssertEqual(clamped.palette, "nord-clean")

        // 2. Display-blind OwoSpeakCore rejects speak.camera_status (owned exclusively by SpeakServiceDispatcher).
        let tmp = try makeTempDir("owo-612-live-clamp")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let vault = try SpeakVault(rootDirectory: tmp.appendingPathComponent("vault"), encrypt: false, keyStore: InMemoryKeyStore())
        let clock = ManualSpeakClock(initialMs: 1_000)
        let hardMute = HardMuteCoordinator(broker: StubSkinOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let controller = SpeakController(
            vault: vault,
            hardMute: hardMute,
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: StubSkinASREngine(),
            clock: clock
        )
        XCTAssertThrowsError(try controller.handleServiceCall(command: "speak.camera_status", arguments: [:]))

        // 3. Runtime speak.native_minimal_only = true via config hot-clamps EVERY layer identically
        //    (SpeakSkinRegistry -> SpeakServiceDispatcher -> CameraBridgeController -> CameraOverlayCompositor -> CameraOverlayValidator).
        let initialConfig = SpeakRuntimeConfig(
            displayBiome: "cyber-arcade",
            displayPalette: "nord-clean",
            nativeMinimalOnly: false,
            cameraOverlay: true
        )
        let skinGuard = SpeakSkinGuard(runtimeNativeMinimalOnly: false, environment: [:])
        let registry = SpeakSkinRegistry(
            initialBiome: initialConfig.displayBiome,
            initialPalette: initialConfig.displayPalette,
            skinGuard: skinGuard
        )
        let coordinator = SpeakInteractionCoordinator(controller: controller)
        let injector = SpeakInputInjector(coordinator: coordinator, skinRegistry: registry)
        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: registry,
            injector: injector,
            capturesRoot: tmp.appendingPathComponent("captures"),
            lkgConfigURL: tmp.appendingPathComponent("lkg-config.json"),
            initialConfig: initialConfig
        )

        // Wire compositor + bridgeController using the exact live provider HostCameraBridge receives.
        let compositor = CameraOverlayCompositor(
            skinGuard: registry.skinGuard,
            nativeMinimalOnlyProvider: registry.makeNativeMinimalOnlyProvider()
        )
        final class RecordingSink: CameraCMIOSinkBackend, @unchecked Sendable {
            private let lock = NSLock()
            private var _pushed: [String] = []
            var pushed: [String] { lock.withLock { _pushed } }
            func startSinkStream() throws {}
            func stopSinkStream() {}
            func enqueue(pixelBuffer: CVPixelBuffer, presentationTimeNs: UInt64) throws { _ = (pixelBuffer, presentationTimeNs) }
            func pushOverlayStateJSON(_ json: String) throws { lock.withLock { _pushed.append(json) } }
        }
        final class RecordingCapture: CameraCaptureBackend, @unchecked Sendable {
            func startCapture(excludingDeviceUID: String, onFrame: @escaping @Sendable (CVPixelBuffer, UInt64) -> Void) throws {
                _ = (excludingDeviceUID, onFrame)
            }
            func stopCapture() {}
        }
        let sink = RecordingSink()
        let bridge = CameraBridgeController(
            captureBackend: RecordingCapture(),
            sinkBackend: sink,
            compositor: compositor
        )
        bridge.updateSubscriberCount(1)

        // Start a meeting so active overlay renders REC pill (and pixel biome would render ARCADE tag if unclamped).
        _ = try controller.startMeeting(title: "Parity Sync")
        clock.advance(byMs: 5_000)
        try controller.tick()

        // Toggle speak.native_minimal_only = true at runtime (NO compile flag, NO env var, NO CLI flag!).
        _ = try dispatcher.applyLocalUserSetting(key: "speak.native_minimal_only", value: .bool(true))
        XCTAssertTrue(registry.isNativeMinimalOnlyEnforced)
        XCTAssertTrue(compositor.isNativeMinimalOnlyEnforced)

        // Layer A: SpeakSkinRegistry.overlayAppearanceSnapshot()
        let appearance = registry.overlayAppearanceSnapshot()
        XCTAssertEqual(appearance.skinID, .nativeMinimal)
        XCTAssertEqual(appearance.displayBiome, "nord-clean")
        XCTAssertEqual(appearance.palette, "nord-clean")
        XCTAssertTrue(appearance.isNativeMinimalOnlyEnforced)

        // Layer B: SpeakServiceDispatcher speak.camera_status
        let camStatus = try dispatcher.dispatchRequest(method: "speak.camera_status", params: [:])
        XCTAssertEqual(camStatus["skin"]?.stringValue, "native-minimal")
        XCTAssertEqual(camStatus["biome"]?.stringValue, "nord-clean")
        XCTAssertEqual(camStatus["palette"]?.stringValue, "nord-clean")
        XCTAssertEqual(camStatus["native_minimal_only"]?.boolValue, true)

        // Layer C: Push an UNCLAMPED pixel state into CameraBridgeController while runtime config enforces minimal-only.
        let attemptedPixelPush = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "pixel-biome",
            biome: "cyber-arcade",
            palette: "nord-clean",
            elapsedSec: 5,
            reduceMotion: false
        )
        bridge.updateOverlayState(attemptedPixelPush)
        XCTAssertEqual(bridge.currentOverlayState.skin, "native-minimal")
        XCTAssertEqual(bridge.currentOverlayState.biome, "nord-clean")
        XCTAssertEqual(bridge.currentOverlayState.palette, "nord-clean")

        // Layer D: Exact compiled OwoSpeakCameraExtension validator agrees bit-for-bit on pushed 'owos' JSON.
        let pushedJSON = try XCTUnwrap(sink.pushed.last)
        let extValidatedJSON = try CameraOverlayValidator.validateJSON(
            pushedJSON,
            catalog: .shared,
            allowUnregisteredSlugs: true
        )
        XCTAssertEqual(extValidatedJSON, pushedJSON)
        let decodedPushed = try CameraOverlayState.decodeValidated(from: Data(extValidatedJSON.utf8), catalog: .shared)
        XCTAssertEqual(decodedPushed.skin, "native-minimal")
        XCTAssertEqual(decodedPushed.biome, "nord-clean")
        XCTAssertEqual(decodedPushed.palette, "nord-clean")

        // Layer E: CameraOverlayCompositor renders ONLY the minimal REC pill (identical to minimal nord-clean, zero ARCADE chrome).
        let clampedImg = try XCTUnwrap(compositor.renderOverlayCGImage(state: attemptedPixelPush, width: 640, height: 360))
        let minimalRefCompositor = CameraOverlayCompositor(skinGuard: SpeakSkinGuard(runtimeNativeMinimalOnly: false, environment: [:]))
        let refState = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "native-minimal",
            biome: "nord-clean",
            palette: "nord-clean",
            elapsedSec: 5,
            reduceMotion: false
        )
        let refImg = try XCTUnwrap(minimalRefCompositor.renderOverlayCGImage(state: refState, width: 640, height: 360))
        let (clampedRGBA, _, _) = try rgbaBytes(from: clampedImg)
        let (refRGBA, _, _) = try rgbaBytes(from: refImg)
        XCTAssertEqual(sha256Hex(clampedRGBA), sha256Hex(refRGBA), "runtime speak.native_minimal_only=true must render exact minimal nord-clean overlay")
    }

    @MainActor
    func testColorSchemeClampingParityAndLiveToggleCacheInvalidation() throws {
        let tmp = try makeTempDir("owo-cam-toggle")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let vaultRoot = tmp.appendingPathComponent("vault", isDirectory: true)
        let lkgURL = vaultRoot.appendingPathComponent("lkg-config.json", isDirectory: false)
        let vault = try SpeakVault(rootDirectory: vaultRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let clock = ManualSpeakClock(initialMs: 1_000)
        let hardMute = HardMuteCoordinator(broker: StubSkinOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(vault: vault, hardMute: hardMute, audioSource: audio, asrEngine: StubSkinASREngine(), clock: clock)

        // #596 config: display.biome=cyber-arcade + display.color_scheme=nord-clean (NO legacy display.palette!).
        let initialConfig = SpeakRuntimeConfig.parse(fromConfigResult: [
            "config": .object([
                "display.biome": .string("cyber-arcade"),
                "display.color_scheme": .string("nord-clean"),
                "speak.camera_overlay": .bool(true),
            ]),
        ])
        XCTAssertEqual(initialConfig.displayColorScheme, "nord-clean")
        XCTAssertEqual(initialConfig.displayPalette, "nord-clean")

        let registry = SpeakSkinRegistry(
            skinGuard: SpeakSkinGuard(runtimeNativeMinimalOnly: false, environment: [:])
        )
        _ = registry.applyConfig(initialConfig)

        let compositor = CameraOverlayCompositor(
            skinGuard: registry.skinGuard,
            nativeMinimalOnlyProvider: registry.makeNativeMinimalOnlyProvider()
        )
        let coordinator = SpeakInteractionCoordinator(controller: controller)
        let injector = SpeakInputInjector(coordinator: coordinator, skinRegistry: registry)
        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: registry,
            injector: injector,
            capturesRoot: tmp.appendingPathComponent("captures"),
            lkgConfigURL: lkgURL,
            initialConfig: initialConfig
        )

        final class RecordingSink: CameraCMIOSinkBackend, @unchecked Sendable {
            private let lock = NSLock()
            private var _pushed: [String] = []
            var pushed: [String] { lock.withLock { _pushed } }
            func startSinkStream() throws {}
            func stopSinkStream() {}
            func enqueue(pixelBuffer: CVPixelBuffer, presentationTimeNs: UInt64) throws { _ = (pixelBuffer, presentationTimeNs) }
            func pushOverlayStateJSON(_ json: String) throws { lock.withLock { _pushed.append(json) } }
        }
        final class NoopCapture: CameraCaptureBackend, @unchecked Sendable {
            func startCapture(excludingDeviceUID: String, onFrame: @escaping @Sendable (CVPixelBuffer, UInt64) -> Void) throws {
                _ = (excludingDeviceUID, onFrame)
            }
            func stopCapture() {}
        }
        let sink = RecordingSink()
        let bridge = CameraBridgeController(captureBackend: NoopCapture(), sinkBackend: sink, compositor: compositor)
        bridge.updateSubscriberCount(1)

        let pixelState = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "pixel-biome",
            biome: "cyber-arcade",
            palette: "nord-clean",
            elapsedSec: 5,
            reduceMotion: false
        )

        // 1. Before toggle (false): composite populates CIImage cache with pixel overlay (unless compile-time enforced).
        let bufBefore = try makeTestPixelBuffer(width: 640, height: 360)
        compositor.composite(onto: bufBefore, state: pixelState)
        let bytesBefore = try snapshotPixelBufferBytes(bufBefore)

        // 2. Toggle speak.native_minimal_only = true live (must invalidate/bypass CIImage cache immediately!).
        _ = try dispatcher.applyLocalUserSetting(key: "speak.native_minimal_only", value: .bool(true))
        XCTAssertTrue(registry.isNativeMinimalOnlyEnforced)
        XCTAssertEqual(registry.currentSkin.id, .nativeMinimal)

        // Dispatcher RPCs (speak.camera_status & speak.skin_set) agree on "nord-clean" (not stale "slate-dark").
        let camStatus = try dispatcher.dispatchRequest(method: "speak.camera_status", params: [:])
        XCTAssertEqual(camStatus["skin"]?.stringValue, "native-minimal")
        XCTAssertEqual(camStatus["biome"]?.stringValue, "nord-clean")
        XCTAssertEqual(camStatus["palette"]?.stringValue, "nord-clean")
        XCTAssertEqual(camStatus["native_minimal_only"]?.boolValue, true)

        let skinSetAttempt = try dispatcher.dispatchRequest(method: "speak.skin_set", params: ["skin": .string("cyber-arcade")])
        XCTAssertEqual(skinSetAttempt["skin"]?.stringValue, "native-minimal")
        XCTAssertEqual(skinSetAttempt["display_biome"]?.stringValue, "nord-clean")
        XCTAssertEqual(skinSetAttempt["display_color_scheme"]?.stringValue, "nord-clean")

        // Bridge pushes clamped JSON matching CameraOverlayValidator.
        bridge.updateOverlayState(pixelState)
        let pushedJSON = try XCTUnwrap(sink.pushed.last)
        XCTAssertEqual(
            try CameraOverlayValidator.validateJSON(pushedJSON, catalog: .shared, allowUnregisteredSlugs: true),
            pushedJSON
        )

        // SpeakOffscreenRenderer settings Theme row renders "Nord Clean" when clamped under nativeMinimalOnly=true.
        let renderState = SpeakStudioRenderState.project(
            snapshot: SpeakStudioDaemonSnapshot(
                config: dispatcher.latestConfig,
                theme: SpeakStudioThemeState(from: registry.currentSkin),
                isNativeMinimalOnlyEnforced: registry.isNativeMinimalOnlyEnforced
            ),
            ui: SpeakStudioUIState(selectedTab: .settings)
        )
        let settingsPrimitives = SpeakOffscreenRenderer.renderStudioPanelPrimitives(
            layout: SpeakStudioLayout(),
            renderState: renderState
        )
        let renderedTexts = settingsPrimitives.compactMap { prim -> String? in
            if case .text(_, _, _, _, let content, _, _, _, _, _) = prim { return content }
            return nil
        }
        XCTAssertTrue(renderedTexts.contains("Nord Clean"), "Offscreen Settings Theme row must clamp to 'Nord Clean', got \(renderedTexts)")

        // Composite onto fresh pixel buffer with SAME pixelState -> MUST render minimal nord-clean, NOT cached pixel frame!
        let bufClamped = try makeTestPixelBuffer(width: 640, height: 360)
        compositor.composite(onto: bufClamped, state: pixelState)
        let bytesClamped = try snapshotPixelBufferBytes(bufClamped)

        let minimalRefCompositor = CameraOverlayCompositor(skinGuard: SpeakSkinGuard(runtimeNativeMinimalOnly: false, environment: [:]))
        let minimalRefState = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "native-minimal",
            biome: "nord-clean",
            palette: "nord-clean",
            elapsedSec: 5,
            reduceMotion: false
        )
        let bufMinimalRef = try makeTestPixelBuffer(width: 640, height: 360)
        minimalRefCompositor.composite(onto: bufMinimalRef, state: minimalRefState)
        let bytesMinimalRef = try snapshotPixelBufferBytes(bufMinimalRef)
        XCTAssertEqual(bytesClamped, bytesMinimalRef, "toggling speak.native_minimal_only=true must invalidate pixel cache and render minimal nord-clean")

        // 3. Toggle speak.native_minimal_only back to false -> restores pixel biome skin & compositor output!
        _ = try dispatcher.applyLocalUserSetting(key: "speak.native_minimal_only", value: .bool(false))
        if !SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly {
            XCTAssertFalse(registry.isNativeMinimalOnlyEnforced)
            XCTAssertEqual(registry.currentSkin.id, .pixelBiome, "toggling speak.native_minimal_only true -> false must restore pixel skin")
            XCTAssertEqual(registry.currentDisplayBiome, "cyber-arcade")

            let bufRestored = try makeTestPixelBuffer(width: 640, height: 360)
            compositor.composite(onto: bufRestored, state: pixelState)
            let bytesRestored = try snapshotPixelBufferBytes(bufRestored)
            XCTAssertEqual(bytesRestored, bytesBefore, "toggling speak.native_minimal_only true -> false must restore pixel overlay output")
            XCTAssertNotEqual(bytesRestored, bytesMinimalRef)
        }

        // 4. isPassthrough agrees with composite() on uppercase skin casing.
        let uppercaseMinimalIdle = CameraOverlayState(
            enabled: true,
            recording: false,
            meeting: false,
            skin: "NATIVE-MINIMAL",
            biome: "nord-clean",
            palette: "nord-clean",
            elapsedSec: 0,
            reduceMotion: false
        )
        XCTAssertTrue(minimalRefCompositor.isPassthrough(state: uppercaseMinimalIdle))
    }
}

private final class StubSkinOverlayBroker: HardwareOverlayBroker, @unchecked Sendable {
    func acquireOverlayLease(
        config: OverlayLeaseConfig,
        title: String,
        activeTarget: String?,
        nowMs: UInt64,
        context: CallContext?
    ) throws -> ActiveOverlayLease {
        ActiveOverlayLease(
            leaseId: "skin-stub-\(nowMs)",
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

private struct StubSkinASREngine: ASREngine {
    let computeUnitsName = "cpuAndNeuralEngine"
    func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        TranscriptionResult(text: "hello", language: language, computeUnits: computeUnitsName, confidence: 1.0)
    }
}
