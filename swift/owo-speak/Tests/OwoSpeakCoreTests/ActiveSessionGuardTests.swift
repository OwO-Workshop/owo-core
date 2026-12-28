import Foundation
import OwoSpeakCore
import XCTest

final class ActiveSessionGuardTests: XCTestCase {
    private func makeController() throws -> (SpeakController, FixtureAudioCaptureSource, SpeakVault, URL) {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-guard-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)
        let clock = ManualSpeakClock(initialMs: 1_000)
        let hardMute = HardMuteCoordinator(
            broker: StandaloneHardwareOverlayBroker(),
            clock: clock,
            config: try OverlayLeaseConfig()
        )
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
        return (controller, audio, vault, tmpDir)
    }

    func testDuplicateDictationStartFailsClosedWithoutCancellingActiveSession() throws {
        let (controller, audio, _, tmpDir) = try makeController()
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        _ = try controller.startDictation(activeTarget: "first")
        audio.feed(frame: AudioFrame(samples: [Float](repeating: 0.25, count: 1_600), sampleRateHz: 16_000))

        XCTAssertThrowsError(try controller.startDictation(activeTarget: "second")) { error in
            XCTAssertTrue(String(describing: error).contains("already active"), "got \(error)")
        }

        // First session remains active and intact.
        XCTAssertTrue(controller.currentState.isListening)
        XCTAssertNil(controller.currentMeeting)
        let record = try controller.stopDictation(overrideText: "preserved")
        XCTAssertEqual(record.activeTarget, "first")
        XCTAssertEqual(record.text, "preserved")
    }

    func testConcurrentMeetingStartFailsClosedWithoutOverwritingActiveMeeting() throws {
        let (controller, _, _, tmpDir) = try makeController()
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let first = try controller.startMeeting(title: "Standup")
        XCTAssertThrowsError(try controller.startMeeting(title: "Hijack"))
        XCTAssertThrowsError(try controller.startDictation(activeTarget: "hijack"))

        XCTAssertEqual(controller.currentMeeting?.id, first.id)
        XCTAssertEqual(controller.currentMeeting?.title, "Standup")

        let record = try controller.stopMeeting(overrideText: "meeting notes")
        XCTAssertEqual(record.id, first.id)
    }

    func testUnflaggedMeetingStartWhileDictatingFailsClosed() throws {
        let (controller, _, _, tmpDir) = try makeController()
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        _ = try controller.startDictation(activeTarget: "pill:hover_dictate")
        XCTAssertThrowsError(try controller.startMeeting(title: "Accidental"))
        XCTAssertNil(controller.currentMeeting)
        XCTAssertTrue(controller.currentState.isListening)
        controller.cancelDictation()
    }

    func testExplicitPromoteFromDictationUpgradesSessionInPlaceWithoutLeakingDictationRecord() throws {
        let (controller, audio, vault, tmpDir) = try makeController()
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        _ = try controller.startDictation(activeTarget: "hotkey:fn_hold")
        audio.feed(frame: AudioFrame(samples: [Float](repeating: 0.2, count: 1_600), sampleRateHz: 16_000))
        XCTAssertTrue(controller.hardMute.snapshot.isMuted)

        let promoted = try controller.handleServiceCall(
            command: "speak.meeting_start",
            arguments: [
                "title": .string("Local Meeting"),
                "language": .string("en"),
                "promote_from_dictation": .bool(true),
            ]
        )
        XCTAssertNotNil(promoted["id"]?.stringValue)
        XCTAssertNotNil(controller.currentMeeting)
        XCTAssertTrue(controller.hardMute.snapshot.isMuted)
        XCTAssertEqual(vault.countRecords(kind: .dictation), 0)

        // Duplicate promoted meeting start while a meeting is ALREADY active still fails closed.
        XCTAssertThrowsError(try controller.startMeeting(title: "Second", promoteFromDictation: true))

        let rec = try controller.stopMeeting(overrideText: "promoted meeting")
        XCTAssertEqual(rec.kind, .meeting)
        XCTAssertEqual(vault.countRecords(kind: .dictation), 0)
        XCTAssertEqual(vault.countRecords(kind: .meeting), 1)
    }
}
