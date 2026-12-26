import Darwin
import Foundation
import OwoSpeakCore
import XCTest

private final class FixedASREngine: ASREngine, @unchecked Sendable {
    enum Mode: Sendable {
        case transcript(String, language: String)
        case fail(String)
    }

    struct StubError: Error, CustomStringConvertible {
        let description: String
    }

    let mode: Mode
    var computeUnitsName: String { "testStub" }

    init(_ mode: Mode) {
        self.mode = mode
    }

    func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        switch mode {
        case .transcript(let text, let lang):
            return TranscriptionResult(text: text, language: lang)
        case .fail(let msg):
            throw StubError(description: msg)
        }
    }
}

private final class DeliverySpy: @unchecked Sendable {
    private let lock = NSLock()
    private var records: [SpeakRecord] = []

    func record(_ rec: SpeakRecord) {
        lock.withLock { records.append(rec) }
    }

    var count: Int {
        lock.withLock { records.count }
    }
}

final class ShadowCaptureTests: XCTestCase {
    private func makeTempDir(_ prefix: String) -> URL {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.lowercased())", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    private func posixMode(_ url: URL) throws -> UInt16 {
        var st = Darwin.stat()
        guard Darwin.lstat(url.path, &st) == 0 else {
            throw NSError(domain: NSPOSIXErrorDomain, code: Int(errno))
        }
        return UInt16(st.st_mode & 0o7777)
    }

    private func makeController(
        vaultRoot: URL,
        asr: any ASREngine,
        clock: ManualSpeakClock = ManualSpeakClock(initialMs: 1_000)
    ) throws -> (SpeakController, FixtureAudioCaptureSource) {
        let vault = try SpeakVault(rootDirectory: vaultRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let broker = MockHardwareOverlayBroker()
        let hardMute = HardMuteCoordinator(broker: broker, clock: clock, config: try OverlayLeaseConfig())
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: hardMute,
            audioSource: audio,
            asrEngine: asr,
            clock: clock,
            wallClockMs: { 1_750_000_000_000 }
        )
        return (controller, audio)
    }

    private func withTempEnv(_ updates: [String: String?], body: () throws -> Void) rethrows {
        var previous: [String: String?] = [:]
        for (key, val) in updates {
            previous[key] = ProcessInfo.processInfo.environment[key]
            if let val {
                setenv(key, val, 1)
            } else {
                unsetenv(key)
            }
        }
        defer {
            for (key, old) in previous {
                if let old {
                    setenv(key, old, 1)
                } else {
                    unsetenv(key)
                }
            }
        }
        try body()
    }

    func testNormalDictationUnchangedWhenShadowDisabledOrNonShadowTarget() throws {
        let vaultRoot = makeTempDir("shadow-normal-vault")
        let shadowRoot = makeTempDir("shadow-normal-out")
        let emptyHome = makeTempDir("shadow-normal-home")
        defer {
            try? FileManager.default.removeItem(at: vaultRoot)
            try? FileManager.default.removeItem(at: shadowRoot)
            try? FileManager.default.removeItem(at: emptyHome)
        }

        let (controller, audio) = try makeController(
            vaultRoot: vaultRoot,
            asr: FixedASREngine(.transcript("normal transcript", language: "en"))
        )
        let delivered = DeliverySpy()
        controller.onDictationDelivered = { rec in
            if ShadowCapture.shouldSkipDelivery(for: rec) { return false }
            delivered.record(rec)
            return true
        }

        // Case 1: OWO_SPEAK_SHADOW_DIR and .shadow-dir both absent, even with shadow: target.
        try withTempEnv(["OWO_SPEAK_SHADOW_DIR": nil, "OWO_HOME": emptyHome.path]) {
            _ = try controller.startDictation(activeTarget: "pill:status_badge")
            audio.feed(frame: AudioFrame(samples: [0.1, -0.1, 0.2, -0.2], sampleRateHz: 16_000))
            let rec = try controller.stopDictation()
            XCTAssertEqual(rec.text, "normal transcript.")
            XCTAssertFalse(ShadowCapture.shouldSkipDelivery(for: rec))
            XCTAssertEqual(controller.currentState, .done(charCount: rec.text.count, inserted: true))
            XCTAssertEqual(delivered.count, 1)
        }

        // Case 2: OWO_SPEAK_SHADOW_DIR enabled, but activeTarget lacks "shadow:" prefix.
        try withTempEnv(["OWO_SPEAK_SHADOW_DIR": shadowRoot.path, "OWO_HOME": emptyHome.path]) {
            _ = try controller.startDictation(activeTarget: "hotkey:cmd_shift_d")
            audio.feed(frame: AudioFrame(samples: [0.1, -0.1, 0.2, -0.2], sampleRateHz: 16_000))
            let rec = try controller.stopDictation()
            XCTAssertFalse(ShadowCapture.shouldSkipDelivery(for: rec))
            XCTAssertEqual(controller.currentState, .done(charCount: rec.text.count, inserted: true))
            XCTAssertEqual(delivered.count, 2)
            let entries = try FileManager.default.contentsOfDirectory(atPath: shadowRoot.path)
            XCTAssertTrue(entries.isEmpty, "non-shadow dictation must write nothing to shadow dir")
        }
    }

    func testShadowCaptureViaPointerFileWritesAtomic0600FilesAndSkipsDelivery() throws {
        let vaultRoot = makeTempDir("shadow-ptr-vault")
        let owoHome = makeTempDir("shadow-ptr-home")
        let shadowRoot = makeTempDir("shadow-ptr-out")
        defer {
            try? FileManager.default.removeItem(at: vaultRoot)
            try? FileManager.default.removeItem(at: owoHome)
            try? FileManager.default.removeItem(at: shadowRoot)
        }

        let ptrURL = owoHome.appendingPathComponent("products/speak/.shadow-dir", isDirectory: false)
        try SpeakVault.atomicWrite0600(data: Data("\(shadowRoot.path)\n".utf8), to: ptrURL)

        let clock = ManualSpeakClock(initialMs: 5_000)
        let (controller, audio) = try makeController(
            vaultRoot: vaultRoot,
            asr: FixedASREngine(.transcript("my email is addr", language: "en")),
            clock: clock
        )
        try controller.vault.upsertSnippet(
            SpeakSnippetRecord(
                id: "snip-addr",
                trigger: "addr",
                expansion: "team@example.com",
                enabled: true,
                created_at_ms: 1,
                updated_at_ms: 1
            )
        )

        let delivered = DeliverySpy()
        controller.onDictationDelivered = { rec in
            if ShadowCapture.shouldSkipDelivery(for: rec) { return false }
            delivered.record(rec)
            return true
        }

        let slug = "20261215T193000Z-macbook-a1b2c3d4"
        let samples = (0..<800).map { Float(sin(Double($0) * 0.2) * 0.35) }
        try withTempEnv(["OWO_SPEAK_SHADOW_DIR": nil, "OWO_HOME": owoHome.path]) {
            _ = try controller.startDictation(activeTarget: "shadow:\(slug)", language: "en")
            audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
            clock.advance(byMs: 750)
            let rec = try controller.stopDictation()

            XCTAssertEqual(rec.text, "my email is team@example.com.")
            XCTAssertTrue(ShadowCapture.shouldSkipDelivery(for: rec))
            XCTAssertEqual(delivered.count, 0, "shadow run must skip clipboard/paste delivery")
            XCTAssertEqual(controller.currentState, .done(charCount: rec.text.count, inserted: false))
        }

        let runDir = shadowRoot.appendingPathComponent(slug, isDirectory: true)
        XCTAssertEqual(try posixMode(runDir), 0o700)

        let wavURL = runDir.appendingPathComponent("audio.wav")
        let rawURL = runDir.appendingPathComponent("speak_raw.txt")
        let metaURL = runDir.appendingPathComponent("speak_meta.json")
        for url in [wavURL, rawURL, metaURL] {
            XCTAssertTrue(FileManager.default.fileExists(atPath: url.path), "missing \(url.lastPathComponent)")
            XCTAssertEqual(try posixMode(url), 0o600, "expected 0600 on \(url.lastPathComponent)")
        }

        let parsedWav = try WavFixtureLoader.parse(data: try Data(contentsOf: wavURL))
        XCTAssertEqual(parsedWav.sampleRateHz, 16_000)
        XCTAssertEqual(parsedWav.samples.count, samples.count)

        XCTAssertEqual(try String(contentsOf: rawURL, encoding: .utf8), "my email is addr")

        let metaObj = try JSONSerialization.jsonObject(with: try Data(contentsOf: metaURL)) as? [String: Any]
        XCTAssertEqual(metaObj?["duration_ms"] as? Int, 750)
        XCTAssertEqual(metaObj?["sample_rate_hz"] as? Int, 16_000)
        XCTAssertEqual(metaObj?["sample_count"] as? Int, samples.count)
        XCTAssertEqual(metaObj?["language"] as? String, "en")
        XCTAssertEqual(metaObj?["snippet_expanded_text"] as? String, "my email is team@example.com.")
        XCTAssertNil(metaObj?["asr_error"])
    }

    func testRejectsPathTraversalSlugsInsecurePointerAndCapturesAsrFailuresBestEffort() throws {
        let vaultRoot = makeTempDir("shadow-sec-vault")
        let owoHome = makeTempDir("shadow-sec-home")
        let shadowRoot = makeTempDir("shadow-sec-out")
        defer {
            try? FileManager.default.removeItem(at: vaultRoot)
            try? FileManager.default.removeItem(at: owoHome)
            try? FileManager.default.removeItem(at: shadowRoot)
        }

        // 1. Path traversal / malformed slugs fail closed.
        let invalidTargets = [
            "shadow:../evil",
            "shadow:..",
            "shadow:a/b",
            "shadow:a..b",
            "shadow:",
            "shadow:\(String(repeating: "x", count: 97))",
            "notshadow:abc",
        ]
        for bad in invalidTargets {
            XCTAssertNil(ShadowCapture.validSlug(from: bad), "expected invalid slug rejection for \(bad)")
            ShadowCapture.writeBestEffort(
                activeTarget: bad,
                recordID: "dict-bad",
                createdAtMs: 1,
                durationMs: 10,
                sampleRateHz: 16_000,
                samples: [0.1, -0.1],
                language: "en",
                rawText: "nope",
                expandedText: "nope",
                asrError: nil,
                environment: ["OWO_SPEAK_SHADOW_DIR": shadowRoot.path]
            )
        }
        XCTAssertTrue((try FileManager.default.contentsOfDirectory(atPath: shadowRoot.path)).isEmpty)

        // 2. Insecure 0644 pointer file is rejected fail-closed.
        let ptrURL = owoHome.appendingPathComponent("products/speak/.shadow-dir", isDirectory: false)
        try SpeakVault.atomicWrite0600(data: Data("\(shadowRoot.path)\n".utf8), to: ptrURL)
        XCTAssertEqual(Darwin.chmod(ptrURL.path, 0o644), 0)
        XCTAssertNil(ShadowCapture.resolveRootDir(environment: ["OWO_HOME": owoHome.path]))

        // 3. Relative path in env var is rejected fail-closed.
        XCTAssertNil(ShadowCapture.resolveRootDir(environment: ["OWO_SPEAK_SHADOW_DIR": "relative/path"]))

        // 4. ASR failure on a shadow run still captures audio.wav + speak_meta.json with asr_error.
        let (failingController, audio) = try makeController(
            vaultRoot: vaultRoot,
            asr: FixedASREngine(.fail("simulated coreml failure"))
        )
        let failSlug = "20261215T193500Z-mac-deadbeef"
        let samples = [Float](repeating: 0.25, count: 320)
        try withTempEnv(["OWO_SPEAK_SHADOW_DIR": shadowRoot.path]) {
            _ = try failingController.startDictation(activeTarget: "shadow:\(failSlug)")
            audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
            XCTAssertThrowsError(try failingController.stopDictation())
        }

        let failDir = shadowRoot.appendingPathComponent(failSlug, isDirectory: true)
        XCTAssertTrue(FileManager.default.fileExists(atPath: failDir.appendingPathComponent("audio.wav").path))
        XCTAssertFalse(FileManager.default.fileExists(atPath: failDir.appendingPathComponent("speak_raw.txt").path))
        let failMeta = try JSONSerialization.jsonObject(
            with: try Data(contentsOf: failDir.appendingPathComponent("speak_meta.json"))
        ) as? [String: Any]
        XCTAssertEqual(failMeta?["sample_count"] as? Int, samples.count)
        XCTAssertEqual(failMeta?["asr_error"] as? String, "simulated coreml failure")

        // 5. Shadow write error (destination is a regular file, not a directory) logs and never fails dictation.
        let blockerFile = shadowRoot.appendingPathComponent("not-a-dir", isDirectory: false)
        try Data("file".utf8).write(to: blockerFile)
        let okVaultRoot = makeTempDir("shadow-ok-vault")
        defer { try? FileManager.default.removeItem(at: okVaultRoot) }
        let (okController, okAudio) = try makeController(
            vaultRoot: okVaultRoot,
            asr: FixedASREngine(.transcript("still works", language: "en"))
        )
        try withTempEnv(["OWO_SPEAK_SHADOW_DIR": blockerFile.path]) {
            _ = try okController.startDictation(activeTarget: "shadow:ok_slug")
            okAudio.feed(frame: AudioFrame(samples: [0.1, -0.1], sampleRateHz: 16_000))
            let rec = try okController.stopDictation()
            XCTAssertEqual(rec.text, "still works.")
        }
    }
}
