import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
@testable import SpeakSkin
import XCTest

final class SpeakPermissionsTests: XCTestCase {
    func testConcurrentInteractiveAndRPCMicrophonePromptFiresOnce() throws {
        let adapter = FakeTccOsAdapter(
            microphone: .notDetermined,
            speech: .notDetermined,
            camera: .notDetermined,
            holdMediaPrompts: true
        )
        let permissions = SpeakPermissions(
            adapter: adapter,
            cameraExtension: StaticCameraExtensionPort(),
            guiCapable: true,
            clock: ManualSpeakClock(initialMs: 1_000)
        )
        let tmp = FileManager.default.temporaryDirectory.appendingPathComponent("owo-speak-perm-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: tmp, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmp) }
        let vault = try SpeakVault(rootDirectory: tmp, encrypt: false, keyStore: InMemoryKeyStore())
        let clock = ManualSpeakClock(initialMs: 1_000)
        let controller = SpeakController(
            vault: vault,
            hardMute: HardMuteCoordinator(broker: StandaloneHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig()),
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        let registry = SpeakSkinRegistry(initialSkin: "native-minimal")
        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: registry,
            injector: SpeakInputInjector(controller: controller, skinRegistry: registry),
            isStandaloneProvider: { true }
        )
        dispatcher.permissions = permissions

        XCTAssertFalse(permissions.runOrRequestAudio(for: .startDictation(activeTarget: "hotkey", language: "en")))
        XCTAssertEqual(adapter.microphonePromptCount, 1)
        XCTAssertThrowsError(try dispatcher.dispatchRequest(
            method: "speak.request_permission",
            params: ["permission": .string("microphone"), "mode": .string("auto")]
        ))
        XCTAssertEqual(adapter.microphonePromptCount, 1)
        let status = try dispatcher.dispatchRequest(method: "speak.camera_status", params: [:])
        XCTAssertEqual(status["setup"]?.objectValue?["pending"]?.stringValue, "microphone")
        XCTAssertEqual(status["setup"]?.objectValue?["available_requests"]?.arrayValue, [])

        adapter.completeMicrophonePrompt(.granted)
        adapter.completeSpeechPrompt(.granted)
        XCTAssertEqual(adapter.speechPromptCount, 1)
    }

    func testCameraStatusSurfacesLastErrorAndDoctorMentionsIt() {
        let port = StaticCameraExtensionPort(
            snapshot: CameraExtensionSnapshot(
                extensionStatus: .active,
                devicePresent: true,
                lastErrorMessage: "no physical camera available"
            )
        )
        let permissions = SpeakPermissions(
            adapter: FakeTccOsAdapter(microphone: .granted, speech: .granted, camera: .granted),
            cameraExtension: port,
            guiCapable: true
        )
        XCTAssertEqual(permissions.cameraStatusPayload()["last_error"]?.stringValue, "no physical camera available")
        let lines = SpeakDoctorReport.formatPermissionLines(status: permissions.snapshot())
        XCTAssertTrue(lines.contains(where: { $0.contains("no physical camera available") }))
    }

    func testRPCDictationStartFailsClosedWithoutPrompt() throws {
        let adapter = FakeTccOsAdapter(microphone: .denied, speech: .granted)
        let permissions = SpeakPermissions(
            adapter: adapter,
            cameraExtension: StaticCameraExtensionPort(),
            guiCapable: false
        )
        XCTAssertThrowsError(try permissions.preflightAudioForRPC(action: "speak.dictation_start")) { error in
            XCTAssertTrue(error is SpeakPermissionDeniedError)
        }
        XCTAssertEqual(adapter.microphonePromptCount, 0)
        XCTAssertTrue(adapter.openedSettingsURLs.isEmpty)
    }

    func testInlineTCCBypassesAreGoneFromHostCameraBridgeAndMain() throws {
        let root = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let camera = try String(contentsOf: root.appendingPathComponent("Sources/OwoSpeakApp/CameraBridge.swift"), encoding: .utf8)
        let main = try String(contentsOf: root.appendingPathComponent("Sources/OwoSpeakApp/main.swift"), encoding: .utf8)
        for token in [
            "AVCaptureDevice.requestAccess",
            "SFSpeechRecognizer.requestAuthorization",
            "AXIsProcessTrustedWithOptions",
            "NSWorkspace.shared.open",
        ] {
            XCTAssertFalse(camera.contains(token), "CameraBridge.swift still contains \(token)")
        }
        XCTAssertFalse(main.contains("SpeakPermissionsSnapshot.current()"))
        XCTAssertFalse(main.contains("AXIsProcessTrusted()"))
        XCTAssertFalse(main.contains("SpeakSetupCoordinator"))
        XCTAssertFalse(main.contains("SpeakActionPermissionGuard"))
        XCTAssertTrue(main.contains("LiveMacTccOsAdapter()"))
        XCTAssertTrue(main.contains("speakPermissions?.snapshot().permissions.accessibilityTrusted"))
    }

    func testSeededConcurrentPromptSequenceNeverDoublePrompts() {
        var seed: UInt64 = 608
        func next() -> UInt64 {
            seed = seed &* 6_364_136_223_846_793_005 &+ 1
            return seed
        }
        let adapter = FakeTccOsAdapter(
            microphone: .notDetermined,
            speech: .granted,
            camera: .notDetermined,
            holdMediaPrompts: true
        )
        let clock = ManualSpeakClock(initialMs: 1_000)
        let permissions = SpeakPermissions(
            adapter: adapter,
            cameraExtension: StaticCameraExtensionPort(),
            guiCapable: true,
            clock: clock
        )
        for _ in 0..<40 {
            switch next() % 4 {
            case 0:
                _ = permissions.runOrRequestAudio(for: .startDictation(activeTarget: "sim", language: "en"))
            case 1:
                _ = try? permissions.requestPermission(.microphone, mode: .auto)
            case 2:
                clock.advance(byMs: 1_000)
                permissions.onAppActivatedOrAXChanged()
            default:
                permissions.resetAuthPermReportLatch()
            }
            XCTAssertLessThanOrEqual(adapter.microphonePromptCount, 1)
            XCTAssertLessThanOrEqual(adapter.cameraPromptCount, 1)
        }
        adapter.completeMicrophonePrompt(.granted)
        adapter.completeSpeechPrompt(.granted)
        adapter.completeCameraPrompt(.granted)
        XCTAssertNil(permissions.pendingSetupTarget)
        XCTAssertLessThanOrEqual(adapter.microphonePromptCount, 1)
    }

    func testRPCMicrophonePromptThenInteractiveDictationFiresOnceAndResumes() throws {
        let adapter = FakeTccOsAdapter(
            microphone: .notDetermined,
            speech: .notDetermined,
            camera: .granted,
            holdMediaPrompts: true
        )
        let executed = LockedBox<PendingUserAction?>(nil)
        let permissions = SpeakPermissions(
            adapter: adapter,
            cameraExtension: StaticCameraExtensionPort(),
            guiCapable: true,
            clock: ManualSpeakClock(initialMs: 1_000),
            onExecuteAction: { executed.value = $0 }
        )
        _ = try permissions.requestPermission(.microphone, mode: .auto)
        XCTAssertEqual(adapter.microphonePromptCount, 1)
        XCTAssertFalse(permissions.runOrRequestAudio(for: .startDictation(activeTarget: "rpc-then-hotkey", language: "en")))
        XCTAssertEqual(adapter.microphonePromptCount, 1)
        adapter.completeMicrophonePrompt(.granted)
        XCTAssertEqual(adapter.speechPromptCount, 1)
        adapter.completeSpeechPrompt(.granted)
        XCTAssertEqual(executed.value, .startDictation(activeTarget: "rpc-then-hotkey", language: "en"))
        XCTAssertNil(permissions.pendingAction)
    }
}

private final class LockedBox<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var stored: T
    init(_ value: T) { stored = value }
    var value: T {
        get { lock.withLock { stored } }
        set { lock.withLock { stored = newValue } }
    }
}
