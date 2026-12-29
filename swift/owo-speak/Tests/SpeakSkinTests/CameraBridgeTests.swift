import CoreVideo
import Foundation
import OwoSpeakCore
import SpeakCameraContract
import SpeakSkin
import XCTest

final class CameraBridgeTests: XCTestCase {
    // MARK: - Test Doubles

    private final class MockCaptureBackend: CameraCaptureBackend, @unchecked Sendable {
        private let lock = NSLock()
        private var _isRunning = false
        private var _startCount = 0
        private var _stopCount = 0
        private var _excludedUIDs: [String] = []
        private var _availableDevices: [CameraCaptureDeviceDescriptor]
        private var _selectedDeviceUID: String?

        init(devices: [CameraCaptureDeviceDescriptor] = [
            CameraCaptureDeviceDescriptor(uniqueID: CameraBridgeConstants.virtualDeviceUID, localizedName: CameraBridgeConstants.virtualDeviceName),
            CameraCaptureDeviceDescriptor(uniqueID: "apple-facetime-hd-camera", localizedName: "FaceTime HD Camera"),
        ]) {
            self._availableDevices = devices
        }

        var isRunning: Bool { lock.withLock { _isRunning } }
        var startCount: Int { lock.withLock { _startCount } }
        var stopCount: Int { lock.withLock { _stopCount } }
        var excludedUIDs: [String] { lock.withLock { _excludedUIDs } }
        var selectedDeviceUID: String? { lock.withLock { _selectedDeviceUID } }

        func startCapture(excludingDeviceUID: String, onFrame: @escaping @Sendable (CVPixelBuffer, UInt64) -> Void) throws {
            _ = onFrame
            try lock.withLock {
                _excludedUIDs.append(excludingDeviceUID)
                guard let chosen = CameraBridgeController.selectPhysicalCaptureDevice(
                    from: _availableDevices,
                    excludingDeviceUID: excludingDeviceUID
                ) else {
                    throw CameraBridgeError.noPhysicalCameraAvailable
                }
                _selectedDeviceUID = chosen.uniqueID
                _isRunning = true
                _startCount += 1
            }
        }

        func stopCapture() {
            lock.withLock {
                guard _isRunning else { return }
                _isRunning = false
                _stopCount += 1
            }
        }
    }

    private final class MockCMIOSinkBackend: CameraCMIOSinkBackend, @unchecked Sendable {
        private let lock = NSLock()
        private var _pushedStates: [String] = []
        private var _enqueuedCount = 0
        private var _sinkStarted = false
        private var _sinkStartCount = 0
        private var _sinkStopCount = 0

        var pushedStates: [String] { lock.withLock { _pushedStates } }
        var enqueuedCount: Int { lock.withLock { _enqueuedCount } }
        var sinkStarted: Bool { lock.withLock { _sinkStarted } }
        var sinkStartCount: Int { lock.withLock { _sinkStartCount } }
        var sinkStopCount: Int { lock.withLock { _sinkStopCount } }

        func startSinkStream() throws {
            lock.withLock {
                guard !_sinkStarted else { return }
                _sinkStarted = true
                _sinkStartCount += 1
            }
        }

        func stopSinkStream() {
            lock.withLock {
                guard _sinkStarted else { return }
                _sinkStarted = false
                _sinkStopCount += 1
            }
        }

        func enqueue(pixelBuffer: CVPixelBuffer, presentationTimeNs: UInt64) throws {
            _ = (pixelBuffer, presentationTimeNs)
            lock.withLock {
                _enqueuedCount += 1
            }
        }

        func pushOverlayStateJSON(_ json: String) throws {
            lock.withLock {
                _pushedStates.append(json)
            }
        }
    }

    private func makeTestPixelBuffer(width: Int = 320, height: Int = 180) throws -> CVPixelBuffer {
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
        return try XCTUnwrap(pb)
    }

    // MARK: - 1. Demand-Gating State Machine & Self-UID Exclusion

    func testDemandGatingNeverStartsWhenIdleAndStopsImmediatelyWhenUnsubscribedOrDisabled() throws {
        let capture = MockCaptureBackend()
        let sink = MockCMIOSinkBackend()
        let compositor = CameraOverlayCompositor(skinGuard: SpeakSkinGuard(runtimeNativeMinimalOnly: false, environment: [:]))
        let controller = CameraBridgeController(
            captureBackend: capture,
            sinkBackend: sink,
            compositor: compositor
        )

        // Initial state: idle ('owoc' == 0), overlay disabled -> capture NEVER starts.
        XCTAssertFalse(controller.isCapturing)
        XCTAssertEqual(capture.startCount, 0)
        XCTAssertEqual(sink.sinkStartCount, 0)

        // Enabling overlay while 'owoc' == 0 must STILL never start capture (green LED stays OFF).
        let enabledIdle = CameraOverlayState(
            enabled: true,
            recording: false,
            meeting: false,
            skin: "pixel-biome",
            biome: "space",
            palette: "slate-dark"
        )
        controller.updateOverlayState(enabledIdle)
        XCTAssertFalse(controller.isCapturing)
        XCTAssertEqual(capture.startCount, 0)
        XCTAssertEqual(sink.sinkStartCount, 0)
        XCTAssertEqual(sink.pushedStates.count, 1, "state change must push 'owos' JSON")

        // Subscriber connects ('owoc' == 1) while enabled -> capture starts immediately, excluding self UID.
        controller.updateSubscriberCount(1)
        XCTAssertTrue(controller.isCapturing)
        XCTAssertEqual(capture.startCount, 1)
        XCTAssertEqual(capture.excludedUIDs, [CameraBridgeConstants.virtualDeviceUID])
        XCTAssertEqual(capture.selectedDeviceUID, "apple-facetime-hd-camera")
        XCTAssertTrue(sink.sinkStarted)
        XCTAssertEqual(sink.sinkStartCount, 1)

        // Second subscriber ('owoc' == 2) does not restart capture.
        controller.updateSubscriberCount(2)
        XCTAssertTrue(controller.isCapturing)
        XCTAssertEqual(capture.startCount, 1)

        // Frame received while active is composited & enqueued to CMIO sink.
        let frame = try makeTestPixelBuffer()
        controller.handleCapturedFrame(frame, presentationTimeNs: 1_000_000_000)
        XCTAssertEqual(sink.enqueuedCount, 1)

        // Subscriber drops 2 -> 1 -> still capturing.
        controller.updateSubscriberCount(1)
        XCTAssertTrue(controller.isCapturing)
        XCTAssertEqual(capture.stopCount, 0)

        // Subscriber drops 1 -> 0 -> capture stops IMMEDIATELY (green LED OFF).
        controller.updateSubscriberCount(0)
        XCTAssertFalse(controller.isCapturing)
        XCTAssertFalse(capture.isRunning)
        XCTAssertEqual(capture.stopCount, 1)
        XCTAssertFalse(sink.sinkStarted)
        XCTAssertEqual(sink.sinkStopCount, 1)

        // Stale frame after stop is dropped and never enqueued.
        controller.handleCapturedFrame(frame, presentationTimeNs: 1_033_333_333)
        XCTAssertEqual(sink.enqueuedCount, 1)

        // Re-subscribe ('owoc' == 1) restarts capture; disabling overlay stops capture immediately even while 'owoc' > 0.
        controller.updateSubscriberCount(1)
        XCTAssertTrue(controller.isCapturing)
        XCTAssertEqual(capture.startCount, 2)

        let disabledState = CameraOverlayState(
            enabled: false,
            recording: false,
            meeting: false,
            skin: "pixel-biome",
            biome: "space",
            palette: "slate-dark"
        )
        controller.updateOverlayState(disabledState)
        XCTAssertFalse(controller.isCapturing)
        XCTAssertFalse(capture.isRunning)
        XCTAssertEqual(capture.stopCount, 2)
        XCTAssertFalse(sink.sinkStarted)

        // While disabled, new subscriber ('owoc' == 2) still does not start capture.
        controller.updateSubscriberCount(2)
        XCTAssertFalse(controller.isCapturing)
        XCTAssertEqual(capture.startCount, 2)
    }

    func testSelfDeviceExclusionFailsClosedWhenOnlyVirtualCameraExists() throws {
        let onlySelf = MockCaptureBackend(devices: [
            CameraCaptureDeviceDescriptor(uniqueID: CameraBridgeConstants.virtualDeviceUID, localizedName: CameraBridgeConstants.virtualDeviceName),
        ])
        let sink = MockCMIOSinkBackend()
        let controller = CameraBridgeController(captureBackend: onlySelf, sinkBackend: sink)

        controller.updateOverlayState(CameraOverlayState(enabled: true))
        controller.updateSubscriberCount(1)

        XCTAssertFalse(controller.isCapturing)
        XCTAssertFalse(onlySelf.isRunning)
        XCTAssertNotNil(controller.lastErrorMessage)
    }

    func testOverlayStatePushDeduplicatesAndClampsUnderNativeMinimalOnly() throws {
        let capture = MockCaptureBackend()
        let sink = MockCMIOSinkBackend()
        let enforcedGuard = SpeakSkinGuard(runtimeNativeMinimalOnly: true, environment: [:])
        let compositor = CameraOverlayCompositor(skinGuard: enforcedGuard)
        let controller = CameraBridgeController(
            captureBackend: capture,
            sinkBackend: sink,
            compositor: compositor
        )

        let funState = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "pixel-biome",
            biome: "cyber-arcade",
            palette: "nord-clean",
            elapsedSec: 12,
            reduceMotion: false
        )
        controller.updateOverlayState(funState)
        controller.updateOverlayState(funState) // duplicate must be deduplicated
        XCTAssertEqual(sink.pushedStates.count, 1)

        let firstJSON = try XCTUnwrap(sink.pushedStates.first)
        XCTAssertLessThanOrEqual(firstJSON.utf8.count, CameraOverlayState.maxEncodedBytes)
        let decoded = try CameraOverlayState.decodeValidated(from: Data(firstJSON.utf8))
        XCTAssertEqual(decoded.skin, "native-minimal", "enforced guard must clamp pushed 'owos' skin to native-minimal")
        XCTAssertEqual(decoded.biome, "nord-clean", "enforced guard must clamp pixel biome to active minimal palette")
        XCTAssertEqual(decoded.palette, "nord-clean")
        XCTAssertEqual(decoded.elapsedSec, 12)

        // Biome / palette change triggers a new 'owos' push with canonical clamped biome.
        let changedBiome = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "pixel-biome",
            biome: "sakura-shrine",
            palette: "paper-light",
            elapsedSec: 12,
            reduceMotion: false
        )
        controller.updateOverlayState(changedBiome)
        XCTAssertEqual(sink.pushedStates.count, 2)
        let decoded2 = try CameraOverlayState.decodeValidated(from: Data(sink.pushedStates[1].utf8))
        XCTAssertEqual(decoded2.skin, "native-minimal")
        XCTAssertEqual(decoded2.biome, "paper-light")
        XCTAssertEqual(decoded2.palette, "paper-light")

        // Republish re-emits latest state when virtual device reconnects.
        controller.republishOverlayState()
        XCTAssertEqual(sink.pushedStates.count, 3)
        XCTAssertEqual(sink.pushedStates[2], sink.pushedStates[1])

        // Unified minimal BiomePack slugs push validly as `biome` within <= 512 B.
        let minimalPackState = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: false,
            skin: "native-minimal",
            biome: "nord-clean",
            palette: "nord-clean",
            elapsedSec: 4,
            reduceMotion: true
        )
        controller.updateOverlayState(minimalPackState)
        XCTAssertEqual(sink.pushedStates.count, 4)
        let decodedMinimal = try CameraOverlayState.decodeValidated(from: Data(sink.pushedStates[3].utf8))
        XCTAssertEqual(decodedMinimal.skin, "native-minimal")
        XCTAssertEqual(decodedMinimal.biome, "nord-clean")
        XCTAssertEqual(decodedMinimal.palette, "nord-clean")
    }

    func testLiveRuntimeNativeMinimalOnlyProviderHotClampsCameraBridgeWithoutRestart() throws {
        let capture = MockCaptureBackend()
        let sink = MockCMIOSinkBackend()
        let registry = SpeakSkinRegistry(
            initialBiome: "cyber-arcade",
            initialPalette: "nord-clean",
            skinGuard: SpeakSkinGuard(runtimeNativeMinimalOnly: false, environment: [:])
        )
        let compositor = CameraOverlayCompositor(
            skinGuard: registry.skinGuard,
            nativeMinimalOnlyProvider: registry.makeNativeMinimalOnlyProvider()
        )
        let controller = CameraBridgeController(
            captureBackend: capture,
            sinkBackend: sink,
            compositor: compositor
        )

        let pixelState = CameraOverlayState(
            enabled: true,
            recording: true,
            meeting: true,
            skin: "pixel-biome",
            biome: "cyber-arcade",
            palette: "nord-clean",
            elapsedSec: 8,
            reduceMotion: false
        )
        controller.updateOverlayState(pixelState)
        if !SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly {
            XCTAssertEqual(controller.currentOverlayState.skin, "pixel-biome")
            XCTAssertEqual(controller.currentOverlayState.biome, "cyber-arcade")
        }

        // Toggle speak.native_minimal_only = true live on the registry.
        _ = registry.setConfigNativeMinimalOnly(true)
        XCTAssertEqual(controller.currentOverlayState.skin, "native-minimal")
        XCTAssertEqual(controller.currentOverlayState.biome, "nord-clean")
        XCTAssertEqual(controller.currentOverlayState.palette, "nord-clean")

        controller.republishOverlayState()
        let pushedJSON = try XCTUnwrap(sink.pushedStates.last)
        let decoded = try CameraOverlayState.decodeValidated(from: Data(pushedJSON.utf8))
        XCTAssertEqual(decoded.skin, "native-minimal")
        XCTAssertEqual(decoded.biome, "nord-clean")
        XCTAssertEqual(decoded.palette, "nord-clean")
    }

    func testConstantsMatchCMIOFourCCAndBundleIDs() {
        XCTAssertEqual(CameraBridgeConstants.virtualDeviceUID, "dev.owo-workshop.owo-speak.camera-device")
        XCTAssertEqual(CameraBridgeConstants.virtualDeviceName, "OwO Speak Camera")
        XCTAssertEqual(CameraBridgeConstants.extensionBundleIdentifier, "dev.owo-workshop.owo-speak.camera-extension")
        XCTAssertEqual(CameraBridgeConstants.subscriberCountFourCC, 0x6F776F63) // 'owoc'
        XCTAssertEqual(CameraBridgeConstants.overlayStateFourCC, 0x6F776F73) // 'owos'
    }

    // MARK: - 2. Entitlements & Packaging Plist Zone B1 / B1_SYSX Policy Tests

    private func repoRootURL() -> URL {
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
    }

    private func loadPlistDictionary(at relativePath: String) throws -> [String: Any] {
        let url = repoRootURL().appendingPathComponent(relativePath)
        let data = try Data(contentsOf: url)
        let text = try XCTUnwrap(String(data: data, encoding: .utf8))
        // Only the extension plist is processed by Xcode exclusively. SwiftPM
        // copies the host plist verbatim and cannot expand build settings.
        let checked = relativePath == "Packaging/CameraExtension-Info.plist"
            ? text.replacingOccurrences(of: "<key>CMIOExtensionMachServiceName</key>\n\t\t<string>$(TeamIdentifierPrefix)$(PRODUCT_BUNDLE_IDENTIFIER)</string>", with: "")
            : text
        XCTAssertFalse(checked.contains("$("), "\(relativePath) must not contain unexpanded Xcode build variables '$('")
        let parsed = try PropertyListSerialization.propertyList(from: data, options: [], format: nil)
        return try XCTUnwrap(parsed as? [String: Any])
    }

    func testCameraExtensionEntitlementsStrictlyMatchB1SysxAllowlist() throws {
        let dict = try loadPlistDictionary(at: "Packaging/OwOSpeakCameraExtension.entitlements")
        XCTAssertEqual(dict["com.apple.security.app-sandbox"] as? Bool, true)
        XCTAssertNil(
            dict["com.apple.security.application-groups"],
            "Camera extension communicates via CMIO properties/streams only; unused iOS-style App Groups trigger macOS App Data TCC prompts"
        )

        // Strictly app-sandbox ONLY (zero network, zero mic, zero camera, zero owod.sock, zero unused App Groups).
        let exactExpectedKeys: Set<String> = [
            "com.apple.security.app-sandbox",
        ]
        XCTAssertEqual(Set(dict.keys), exactExpectedKeys)
    }

    func testHostAppEntitlementsStrictlyMatchB1SpeakHostAllowlist() throws {
        let dict = try loadPlistDictionary(at: "Packaging/OwOSpeak.entitlements")
        XCTAssertEqual(dict["com.apple.developer.system-extension.install"] as? Bool, true)
        XCTAssertEqual(dict["com.apple.security.device.audio-input"] as? Bool, true)
        XCTAssertEqual(dict["com.apple.security.device.camera"] as? Bool, true)
        XCTAssertNil(
            dict["com.apple.security.application-groups"],
            "Host app must not declare unused iOS-style App Groups (trips macOS 14/15 App Data TCC)"
        )

        let forbiddenKeys: Set<String> = [
            "com.apple.security.network.client",
            "com.apple.security.network.server",
            "com.apple.security.cs.allow-jit",
            "com.apple.security.cs.allow-unsigned-executable-memory",
            "com.apple.security.cs.disable-executable-page-protection",
            "com.apple.security.cs.disable-library-validation",
            "com.apple.security.get-task-allow",
            "com.apple.security.files.all",
        ]
        for key in dict.keys {
            XCTAssertFalse(forbiddenKeys.contains(key), "forbidden Zone B1_SPEAK_HOST key: \(key)")
            XCTAssertFalse(key.hasPrefix("com.apple.security.temporary-exception."), "forbidden temporary exception: \(key)")
        }
    }

    func testAppAndCameraExtensionInfoPlistsContainRequiredKeys() throws {
        let appInfo = try loadPlistDictionary(at: "Packaging/Info.plist")
        XCTAssertEqual(appInfo["CFBundleExecutable"] as? String, "owo-speak")
        XCTAssertEqual(appInfo["CFBundleIconFile"] as? String, "AppIcon")
        XCTAssertEqual(appInfo["CFBundleIdentifier"] as? String, "dev.owo-workshop.owo-speak")
        XCTAssertFalse((appInfo["NSCameraUsageDescription"] as? String ?? "").isEmpty)
        XCTAssertFalse((appInfo["NSSystemExtensionUsageDescription"] as? String ?? "").isEmpty)
        XCTAssertFalse((appInfo["NSMicrophoneUsageDescription"] as? String ?? "").isEmpty)
        XCTAssertFalse((appInfo["NSSpeechRecognitionUsageDescription"] as? String ?? "").isEmpty)

        let iconURL = repoRootURL().appendingPathComponent("Packaging/AppIcon.icns")
        let iconData = try Data(contentsOf: iconURL)
        XCTAssertGreaterThan(iconData.count, 1024)
        XCTAssertEqual(iconData.prefix(4), Data("icns".utf8))

        let extInfo = try loadPlistDictionary(at: "Packaging/CameraExtension-Info.plist")
        XCTAssertEqual(extInfo["CFBundleIdentifier"] as? String, CameraBridgeConstants.extensionBundleIdentifier)
        XCTAssertEqual(extInfo["CFBundlePackageType"] as? String, "SYSX")
        let cmioDict = try XCTUnwrap(extInfo["CMIOExtension"] as? [String: Any])
        XCTAssertEqual(cmioDict["CMIOExtensionMachServiceName"] as? String, "$(TeamIdentifierPrefix)$(PRODUCT_BUNDLE_IDENTIFIER)")
        XCTAssertFalse((extInfo["NSSystemExtensionUsageDescription"] as? String ?? "").isEmpty)
    }
}
