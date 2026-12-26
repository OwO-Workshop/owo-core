import Darwin
import Foundation
@testable import OwoSpeakCore
import XCTest

final class StreamingASRChunkingTests: XCTestCase {

    // MARK: - 1. Pure StreamingSilenceChunker Tests

    func testStreamingSilenceChunkerShortUtteranceStaysUnsplit() {
        let sampleRate = 16_000
        var chunker = StreamingSilenceChunker(sampleRateHz: sampleRate)

        let speech = makeTone(durationSec: 4.0, sampleRateHz: sampleRate, amplitude: 0.35)
        let silence = makeSilence(durationSec: 1.0, sampleRateHz: sampleRate)

        let emitted1 = chunker.append(frame: AudioFrame(samples: speech, sampleRateHz: sampleRate))
        let emitted2 = chunker.append(frame: AudioFrame(samples: silence, sampleRateHz: sampleRate))

        XCTAssertTrue(emitted1.isEmpty)
        XCTAssertTrue(emitted2.isEmpty)
        XCTAssertEqual(chunker.dispatchedSampleEnd, 0)
        XCTAssertEqual(chunker.bufferedSamples.count, speech.count + silence.count)
        XCTAssertEqual(chunker.bufferedSamples, speech + silence)
    }

    func testStreamingSilenceChunkerSplitsAtSilenceValleyAfterMinDurationWithZeroSampleLoss() {
        let sampleRate = 16_000
        let config = StreamingSilenceChunkerConfig(
            minChunkDurationSec: 1.0,
            silenceValleyDurationSec: 0.30,
            maxChunkDurationSec: 3.0,
            hardSplitSearchWindowSec: 0.8,
            valleyFrameSec: 0.15
        )
        var chunker = StreamingSilenceChunker(config: config, sampleRateHz: sampleRate)

        // Segment A: 0.6s speech + 0.35s silence = 0.95s (< 1.0s min duration, must NOT split yet)
        // Segment B: 0.5s speech + 0.40s silence -> crosses 1.0s and observes >= 0.30s valley -> emits Chunk 1
        // Segment C: 1.1s speech + 0.35s silence -> emits Chunk 2
        // Segment D: 0.45s trailing speech -> stays buffered
        let fullAudio =
            makeTone(durationSec: 0.60, sampleRateHz: sampleRate, amplitude: 0.35)
            + makeSilence(durationSec: 0.35, sampleRateHz: sampleRate)
            + makeTone(durationSec: 0.50, sampleRateHz: sampleRate, amplitude: 0.35)
            + makeSilence(durationSec: 0.40, sampleRateHz: sampleRate)
            + makeTone(durationSec: 1.10, sampleRateHz: sampleRate, amplitude: 0.35)
            + makeSilence(durationSec: 0.35, sampleRateHz: sampleRate)
            + makeTone(durationSec: 0.45, sampleRateHz: sampleRate, amplitude: 0.35)

        let frameSize = 1_600 // 100 ms frames
        var emittedChunks: [EmittedAudioChunk] = []
        var cursor = 0
        while cursor < fullAudio.count {
            let end = min(fullAudio.count, cursor + frameSize)
            let frameSamples = Array(fullAudio[cursor..<end])
            let emitted = chunker.append(frame: AudioFrame(samples: frameSamples, sampleRateHz: sampleRate))
            emittedChunks.append(contentsOf: emitted)
            if end <= Int(0.95 * Double(sampleRate)) {
                XCTAssertTrue(emittedChunks.isEmpty, "must not emit before minChunkDurationSec")
            }
            cursor = end
        }

        XCTAssertEqual(emittedChunks.count, 2)
        XCTAssertEqual(emittedChunks[0].reason, .silenceValley)
        XCTAssertEqual(emittedChunks[1].reason, .silenceValley)
        XCTAssertEqual(emittedChunks[0].startSampleOffset, 0)
        XCTAssertEqual(emittedChunks[0].endSampleOffset, emittedChunks[0].samples.count)
        XCTAssertEqual(emittedChunks[1].startSampleOffset, emittedChunks[0].endSampleOffset)
        XCTAssertEqual(
            emittedChunks[1].endSampleOffset,
            emittedChunks[0].samples.count + emittedChunks[1].samples.count
        )
        XCTAssertEqual(chunker.dispatchedSampleEnd, emittedChunks[1].endSampleOffset)

        let recombined = emittedChunks.flatMap(\.samples) + chunker.bufferedSamples
        XCTAssertEqual(recombined.count, fullAudio.count)
        XCTAssertEqual(recombined, fullAudio)
        XCTAssertEqual(Array(fullAudio[chunker.dispatchedSampleEnd...]), chunker.bufferedSamples)
    }

    func testStreamingSilenceChunkerHardMaxCapSplitsAtLowestRMSValleyOnContinuousSpeech() {
        let sampleRate = 16_000
        let config = StreamingSilenceChunkerConfig(
            minChunkDurationSec: 1.0,
            silenceValleyDurationSec: 0.40,
            maxChunkDurationSec: 2.5,
            hardSplitSearchWindowSec: 0.8,
            valleyFrameSec: 0.15
        )
        var chunker = StreamingSilenceChunker(config: config, sampleRateHz: sampleRate)

        // 5.2s of continuous speech (above 0.015 threshold everywhere so silence-valley never triggers),
        // with a quiet dip (amplitude 0.025) at 2.00s..2.20s inside the [1.7s..2.5s] search window.
        var fullAudio = makeTone(durationSec: 5.2, sampleRateHz: sampleRate, amplitude: 0.40)
        let dipStart = Int(2.00 * Double(sampleRate))
        let dipEnd = Int(2.20 * Double(sampleRate))
        for idx in dipStart..<dipEnd {
            fullAudio[idx] = Float(sin(Double(idx) * 0.09) * 0.025)
        }

        let frameSize = 1_600
        var emittedChunks: [EmittedAudioChunk] = []
        var cursor = 0
        while cursor < fullAudio.count {
            let end = min(fullAudio.count, cursor + frameSize)
            let frame = AudioFrame(samples: Array(fullAudio[cursor..<end]), sampleRateHz: sampleRate)
            emittedChunks.append(contentsOf: chunker.append(frame: frame))
            cursor = end
        }

        XCTAssertGreaterThanOrEqual(emittedChunks.count, 2)
        XCTAssertEqual(emittedChunks[0].reason, .maxDurationHardCap)
        let firstSplitSec = Double(emittedChunks[0].endSampleOffset) / Double(sampleRate)
        XCTAssertGreaterThanOrEqual(firstSplitSec, 1.95)
        XCTAssertLessThanOrEqual(firstSplitSec, 2.25)

        let maxSamples = Int((config.maxChunkDurationSec * Double(sampleRate)).rounded())
        var expectedStart = 0
        for chunk in emittedChunks {
            XCTAssertEqual(chunk.startSampleOffset, expectedStart)
            XCTAssertEqual(chunk.endSampleOffset - chunk.startSampleOffset, chunk.samples.count)
            XCTAssertLessThanOrEqual(chunk.samples.count, maxSamples)
            expectedStart = chunk.endSampleOffset
        }
        XCTAssertEqual(chunker.dispatchedSampleEnd, expectedStart)
        XCTAssertEqual(emittedChunks.flatMap(\.samples) + chunker.bufferedSamples, fullAudio)
    }

    func testStreamingSilenceChunkerNonAlignedHardCapNeverExceedsMaxSamplesAndHandlesExtremeConfig() {
        let sampleRate = 16_000
        // 2.52s is not divisible by 50 ms micro-window; search window 0 forces split at the exact cap.
        let config = StreamingSilenceChunkerConfig(
            minChunkDurationSec: 1.0,
            silenceValleyDurationSec: 0.40,
            maxChunkDurationSec: 2.52,
            hardSplitSearchWindowSec: 0.0,
            valleyFrameSec: 0.15
        )
        var chunker = StreamingSilenceChunker(config: config, sampleRateHz: sampleRate)
        let audio = makeTone(durationSec: 5.5, sampleRateHz: sampleRate, amplitude: 0.35)
        let emitted = chunker.append(frame: AudioFrame(samples: audio, sampleRateHz: sampleRate))
        let maxSamples = Int((config.maxChunkDurationSec * Double(sampleRate)).rounded())

        XCTAssertGreaterThanOrEqual(emitted.count, 2)
        for chunk in emitted {
            XCTAssertLessThanOrEqual(chunk.samples.count, maxSamples)
        }
        XCTAssertEqual(emitted.flatMap(\.samples) + chunker.bufferedSamples, audio)

        // Huge finite, NaN, and negative config values clamp safely without overflowing Double -> Int.
        let extremeConfig = StreamingSilenceChunkerConfig(
            minChunkDurationSec: .greatestFiniteMagnitude,
            silenceValleyDurationSec: 1e20,
            maxChunkDurationSec: .greatestFiniteMagnitude,
            hardSplitSearchWindowSec: .nan,
            valleyFrameSec: -5.0,
            silenceRMSThreshold: .infinity
        )
        XCTAssertEqual(extremeConfig.minChunkDurationSec, StreamingSilenceChunkerConfig.maxConfigDurationSec)
        XCTAssertEqual(extremeConfig.maxChunkDurationSec, StreamingSilenceChunkerConfig.maxConfigDurationSec)
        var extremeChunker = StreamingSilenceChunker(config: extremeConfig, sampleRateHz: 48_000)
        XCTAssertTrue(extremeChunker.append(frame: AudioFrame(samples: [0.1, 0.2, 0.3], sampleRateHz: 48_000)).isEmpty)
    }

    func testStreamingSilenceChunkerPureSilenceWaitsForSpeechUntilHardCap() {
        let sampleRate = 16_000
        let config = StreamingSilenceChunkerConfig(
            minChunkDurationSec: 1.0,
            silenceValleyDurationSec: 0.30,
            maxChunkDurationSec: 2.0,
            hardSplitSearchWindowSec: 0.5,
            valleyFrameSec: 0.15
        )
        var chunker = StreamingSilenceChunker(config: config, sampleRateHz: sampleRate)

        let silence15 = makeSilence(durationSec: 1.5, sampleRateHz: sampleRate)
        let emittedEarly = chunker.append(frame: AudioFrame(samples: silence15, sampleRateHz: sampleRate))
        XCTAssertTrue(emittedEarly.isEmpty, "pure silence below maxChunkDurationSec must not trigger silence-valley cut")
        XCTAssertEqual(chunker.dispatchedSampleEnd, 0)

        let silence10 = makeSilence(durationSec: 1.0, sampleRateHz: sampleRate)
        let emittedAtCap = chunker.append(frame: AudioFrame(samples: silence10, sampleRateHz: sampleRate))
        XCTAssertEqual(emittedAtCap.count, 1)
        XCTAssertEqual(emittedAtCap[0].reason, .maxDurationHardCap)
        XCTAssertEqual(emittedAtCap.flatMap(\.samples) + chunker.bufferedSamples, silence15 + silence10)
    }

    func testContainsSpeechDetectsBriefBurstInsideLongSilencePaddedChunk() {
        let sampleRate = 16_000
        // 0.15s quiet word (peak ~0.042 -> RMS ~0.030) inside 15s of silence would dilute below 0.015 in 32-band VAD.
        let briefWord = makeTone(durationSec: 0.15, sampleRateHz: sampleRate, amplitude: 0.042)
        let longChunk = makeSilence(durationSec: 7.0, sampleRateHz: sampleRate)
            + briefWord
            + makeSilence(durationSec: 7.85, sampleRateHz: sampleRate)

        XCTAssertTrue(StreamingSilenceChunker.containsSpeech(samples: longChunk, sampleRateHz: sampleRate))
        XCTAssertFalse(StreamingSilenceChunker.containsSpeech(
            samples: makeSilence(durationSec: 15.0, sampleRateHz: sampleRate),
            sampleRateHz: sampleRate
        ))
    }

    func testAppleTranscriptAccumulatorJoinDeduplicatedTranscripts() {
        let overlapped = AppleTranscriptAccumulator.joinDeduplicatedTranscripts([
            "We need to ship the release",
            "ship the release before Friday.",
        ])
        XCTAssertEqual(overlapped, "We need to ship the release before Friday.")

        // Legitimate trailing phrase repeating words from the middle of a prior disjoint chunk must be preserved.
        let interiorRepeat = AppleTranscriptAccumulator.joinDeduplicatedTranscripts([
            "First we agreed to ship the release and then we reviewed the metrics.",
            "ship the release",
        ])
        XCTAssertEqual(
            interiorRepeat,
            "First we agreed to ship the release and then we reviewed the metrics. ship the release"
        )

        XCTAssertEqual(
            AppleTranscriptAccumulator.joinDeduplicatedTranscripts(["Hello there.", "Hello there."]),
            "Hello there. Hello there."
        )
        XCTAssertEqual(
            AppleTranscriptAccumulator.joinDeduplicatedTranscripts(["Test test test.", "Test test test."]),
            "Test test test. Test test test."
        )
        XCTAssertEqual(
            AppleTranscriptAccumulator.joinDeduplicatedTranscripts(["  First sentence. ", "", "   ", "Second sentence."]),
            "First sentence. Second sentence."
        )
    }

    func testStreamingASRSessionCancellationRacesAndImmediateDeallocBalanceDispatchGroup() throws {
        let sampleRate = 16_000
        let config = StreamingSilenceChunkerConfig(
            minChunkDurationSec: 1.0,
            silenceValleyDurationSec: 0.30,
            maxChunkDurationSec: 3.0
        )

        // (a) cancel() before finish() when dispatchedEnd == 0 skips ASR cleanly.
        let asrZero = SequencedRecordingASREngine(responses: [.success("must not run")])
        let sessionZero = StreamingASRSession(asrEngine: asrZero, language: "en", chunkerConfig: config, initialSampleRateHz: sampleRate)
        sessionZero.cancel()
        let zeroResult = try sessionZero.finish(
            allCapturedSamples: makeTone(durationSec: 0.5, sampleRateHz: sampleRate, amplitude: 0.35),
            sampleRateHz: sampleRate,
            language: "en"
        )
        XCTAssertEqual(zeroResult.text, "")
        XCTAssertEqual(asrZero.recordedCalls.count, 0)

        // (b) cancel() while finish() is waiting in workerGroup.wait() returns empty without transcribing tail.
        let chunkEntered = DispatchSemaphore(value: 0)
        let releaseChunk = DispatchSemaphore(value: 0)
        let chunkExited = DispatchSemaphore(value: 0)
        let gatedASR = GatedASREngine(
            blockCallIndex: 0,
            onEnterBlockedCall: { chunkEntered.signal() },
            gate: releaseChunk,
            onExitBlockedCall: { chunkExited.signal() },
            responses: ["chunk 1", "tail must not run"]
        )
        let sessionRace = StreamingASRSession(asrEngine: gatedASR, language: "en", chunkerConfig: config, initialSampleRateHz: sampleRate)
        let oneChunk = makeTone(durationSec: 1.2, sampleRateHz: sampleRate, amplitude: 0.35)
            + makeSilence(durationSec: 0.3, sampleRateHz: sampleRate)
        let tail = makeTone(durationSec: 0.5, sampleRateHz: sampleRate, amplitude: 0.35)
        sessionRace.ingest(frame: AudioFrame(samples: oneChunk, sampleRateHz: sampleRate))
        XCTAssertEqual(chunkEntered.wait(timeout: .now() + 5.0), .success)

        final class StringBox: @unchecked Sendable {
            private let lock = NSLock()
            private var value: String?
            func set(_ v: String?) { lock.withLock { value = v } }
            func get() -> String? { lock.withLock { value } }
        }
        let finishDone = DispatchSemaphore(value: 0)
        let finishedText = StringBox()
        DispatchQueue.global().async {
            finishedText.set(try? sessionRace.finish(
                allCapturedSamples: oneChunk + tail,
                sampleRateHz: sampleRate,
                language: "en"
            ).text)
            finishDone.signal()
        }
        Thread.sleep(forTimeInterval: 0.03)
        sessionRace.cancel()
        releaseChunk.signal()
        XCTAssertEqual(finishDone.wait(timeout: .now() + 5.0), .success)
        XCTAssertEqual(finishedText.get(), "")
        XCTAssertEqual(gatedASR.totalCalls, 1)

        // (c) Immediate dealloc after cancel() with multiple queued blocks balances workerGroup without crashing.
        let enteredDealloc = DispatchSemaphore(value: 0)
        let releaseDealloc = DispatchSemaphore(value: 0)
        let exitedDealloc = DispatchSemaphore(value: 0)
        let deallocASR = GatedASREngine(
            blockCallIndex: 0,
            onEnterBlockedCall: { enteredDealloc.signal() },
            gate: releaseDealloc,
            onExitBlockedCall: { exitedDealloc.signal() },
            responses: ["in-flight", "queued-1", "queued-2"]
        )
        do {
            let ephemeral = StreamingASRSession(asrEngine: deallocASR, language: "en", chunkerConfig: config, initialSampleRateHz: sampleRate)
            ephemeral.ingest(frame: AudioFrame(samples: oneChunk, sampleRateHz: sampleRate))
            XCTAssertEqual(enteredDealloc.wait(timeout: .now() + 5.0), .success)
            ephemeral.ingest(frame: AudioFrame(samples: oneChunk, sampleRateHz: sampleRate))
            ephemeral.ingest(frame: AudioFrame(samples: oneChunk, sampleRateHz: sampleRate))
            ephemeral.cancel()
        }
        releaseDealloc.signal()
        XCTAssertEqual(exitedDealloc.wait(timeout: .now() + 5.0), .success)
        Thread.sleep(forTimeInterval: 0.05)
        XCTAssertEqual(deallocASR.totalCalls, 1)
    }

    // MARK: - 2. SpeakController Streaming Background ASR Integration Tests

    func testSpeakControllerBackgroundChunksFinishBeforeStopAndStopOnlyTranscribesTail() throws {
        let tmpRoot = makeTempDir("streaming-bg")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let sampleRate = 16_000
        let clock = ManualSpeakClock(initialMs: 1_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        try vault.upsertSnippet(SpeakSnippetRecord(
            id: "snip-owo",
            trigger: "owo",
            expansion: "OwO Workshop",
            enabled: true,
            created_at_ms: 1_000,
            updated_at_ms: 1_000
        ))

        let audio = FixtureAudioCaptureSource()
        let chunk1Done = DispatchSemaphore(value: 0)
        let chunk2Done = DispatchSemaphore(value: 0)
        let asr = SequencedRecordingASREngine(
            responses: [
                .success("welcome to owo"),
                .success("we build local voice tools"),
                .success("for apple silicon"),
            ],
            onCallFinished: { callIdx in
                if callIdx == 0 { chunk1Done.signal() }
                if callIdx == 1 { chunk2Done.signal() }
            }
        )
        let chunkerConfig = StreamingSilenceChunkerConfig(
            minChunkDurationSec: 1.0,
            silenceValleyDurationSec: 0.30,
            maxChunkDurationSec: 3.0,
            hardSplitSearchWindowSec: 0.8,
            valleyFrameSec: 0.15
        )
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: asr,
            clock: clock,
            streamingChunkerConfig: chunkerConfig
        )

        _ = try controller.startDictation(activeTarget: "Editor")

        let chunk1Audio = makeTone(durationSec: 1.2, sampleRateHz: sampleRate, amplitude: 0.35)
            + makeSilence(durationSec: 0.3, sampleRateHz: sampleRate)
        feedInFrames(chunk1Audio, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        XCTAssertEqual(chunk1Done.wait(timeout: .now() + 5.0), .success, "chunk 1 should finish transcribing before stop")
        XCTAssertTrue(controller.currentState.isListening)
        XCTAssertEqual(asr.recordedCalls.count, 1)

        let chunk2Audio = makeTone(durationSec: 1.2, sampleRateHz: sampleRate, amplitude: 0.35)
            + makeSilence(durationSec: 0.3, sampleRateHz: sampleRate)
        feedInFrames(chunk2Audio, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        XCTAssertEqual(chunk2Done.wait(timeout: .now() + 5.0), .success, "chunk 2 should finish transcribing before stop")
        XCTAssertEqual(asr.recordedCalls.count, 2)

        let tailAudio = makeTone(durationSec: 0.5, sampleRateHz: sampleRate, amplitude: 0.35)
        feedInFrames(tailAudio, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        clock.advance(byMs: 3_500)

        asr.markStopPhaseStarted()
        let record = try controller.stopDictation()

        let calls = asr.recordedCalls
        XCTAssertEqual(calls.count, 3)
        XCTAssertFalse(calls[0].duringStopPhase, "chunk 1 must transcribe before stopDictation")
        XCTAssertFalse(calls[1].duringStopPhase, "chunk 2 must transcribe before stopDictation")
        XCTAssertTrue(calls[2].duringStopPhase, "only trailing remainder should transcribe after stopDictation")
        XCTAssertEqual(calls[2].samples.count, tailAudio.count)

        let fullAudio = chunk1Audio + chunk2Audio + tailAudio
        XCTAssertEqual(calls.flatMap(\.samples), fullAudio)
        XCTAssertEqual(record.text, "welcome to OwO Workshop we build local voice tools for apple silicon.")
        XCTAssertEqual(record.durationMs, 3_500)
    }

    func testSpeakControllerMeetingStreamingJoinsChunksVerbatimWithoutPostProcessing() throws {
        let tmpRoot = makeTempDir("streaming-meeting")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let sampleRate = 16_000
        let clock = ManualSpeakClock(initialMs: 2_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        try vault.upsertSnippet(SpeakSnippetRecord(
            id: "snip-owo",
            trigger: "owo",
            expansion: "OwO Workshop",
            enabled: true,
            created_at_ms: 1_000,
            updated_at_ms: 1_000
        ))

        let audio = FixtureAudioCaptureSource()
        let chunk1Done = DispatchSemaphore(value: 0)
        let asr = SequencedRecordingASREngine(
            responses: [
                .success("um hello from owo"),
                .success("closing agenda item"),
            ],
            onCallFinished: { callIdx in
                if callIdx == 0 { chunk1Done.signal() }
            }
        )
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: asr,
            clock: clock,
            postProcessorConfig: TranscriptPostProcessorConfig(filterDisfluencies: true),
            streamingChunkerConfig: StreamingSilenceChunkerConfig(
                minChunkDurationSec: 1.0,
                silenceValleyDurationSec: 0.30,
                maxChunkDurationSec: 3.0
            )
        )

        _ = try controller.startMeeting(title: "Sync")
        let chunk1 = makeTone(durationSec: 1.2, sampleRateHz: sampleRate, amplitude: 0.35)
            + makeSilence(durationSec: 0.4, sampleRateHz: sampleRate)
        feedInFrames(chunk1, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        XCTAssertEqual(chunk1Done.wait(timeout: .now() + 5.0), .success)

        let tail = makeTone(durationSec: 0.5, sampleRateHz: sampleRate, amplitude: 0.35)
        feedInFrames(tail, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        clock.advance(byMs: 2_100)

        let record = try controller.stopMeeting()
        XCTAssertEqual(record.kind, .meeting)
        XCTAssertEqual(record.text, "um hello from owo closing agenda item")
    }

    func testSpeakControllerShortAndNonStreamingMockSourcesStaySingleTranscribeCall() throws {
        let tmpRoot = makeTempDir("streaming-compat")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let sampleRate = 16_000
        let clock = ManualSpeakClock(initialMs: 1_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())

        let audio = FixtureAudioCaptureSource()
        let asrShort = SequencedRecordingASREngine(responses: [.success("short clip")])
        let shortController = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: asrShort,
            clock: clock
        )
        _ = try shortController.startDictation(activeTarget: "Editor")
        let shortAudio = makeTone(durationSec: 2.0, sampleRateHz: sampleRate, amplitude: 0.35)
        feedInFrames(shortAudio, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        let shortRec = try shortController.stopDictation()
        XCTAssertEqual(asrShort.recordedCalls.count, 1)
        XCTAssertEqual(asrShort.recordedCalls[0].samples, shortAudio)
        XCTAssertEqual(shortRec.text, "short clip.")

        let longSamples = makeTone(durationSec: 40.0, sampleRateHz: sampleRate, amplitude: 0.35)
        let nonStreamingSource = NonStreamingMockAudioSource(samplesToReturn: longSamples, sampleRateHz: sampleRate)
        let asrNonStreaming = SequencedRecordingASREngine(responses: [.success("legacy batch mock")])
        let legacyController = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: nonStreamingSource,
            asrEngine: asrNonStreaming,
            clock: clock
        )
        _ = try legacyController.startDictation(activeTarget: "Editor")
        let legacyRec = try legacyController.stopDictation()
        XCTAssertEqual(asrNonStreaming.recordedCalls.count, 1)
        XCTAssertEqual(asrNonStreaming.recordedCalls[0].samples.count, longSamples.count)
        XCTAssertEqual(legacyRec.text, "legacy batch mock.")
    }

    func testSpeakControllerCancelDictationSkipsQueuedChunksAndNextSessionIsClean() throws {
        let tmpRoot = makeTempDir("streaming-cancel")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let sampleRate = 16_000
        let clock = ManualSpeakClock(initialMs: 1_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()

        let chunk1Entered = DispatchSemaphore(value: 0)
        let releaseChunk1 = DispatchSemaphore(value: 0)
        let chunk1Exited = DispatchSemaphore(value: 0)
        let asr = GatedASREngine(
            blockCallIndex: 0,
            onEnterBlockedCall: { chunk1Entered.signal() },
            gate: releaseChunk1,
            onExitBlockedCall: { chunk1Exited.signal() },
            responses: ["cancelled chunk one", "fresh session text", "unexpected chunk two", "unexpected chunk three"]
        )
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: asr,
            clock: clock,
            streamingChunkerConfig: StreamingSilenceChunkerConfig(
                minChunkDurationSec: 1.0,
                silenceValleyDurationSec: 0.30,
                maxChunkDurationSec: 3.0
            )
        )

        _ = try controller.startDictation(activeTarget: "Editor")
        let oneChunk = makeTone(durationSec: 1.2, sampleRateHz: sampleRate, amplitude: 0.35)
            + makeSilence(durationSec: 0.4, sampleRateHz: sampleRate)

        feedInFrames(oneChunk, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        XCTAssertEqual(chunk1Entered.wait(timeout: .now() + 5.0), .success)

        feedInFrames(oneChunk, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        feedInFrames(oneChunk, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)

        controller.cancelDictation()
        XCTAssertEqual(controller.currentState, .idle)

        releaseChunk1.signal()
        XCTAssertEqual(chunk1Exited.wait(timeout: .now() + 5.0), .success)

        _ = try controller.startDictation(activeTarget: "Editor")
        let freshAudio = makeTone(durationSec: 0.5, sampleRateHz: sampleRate, amplitude: 0.35)
        feedInFrames(freshAudio, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        let record = try controller.stopDictation()

        XCTAssertEqual(asr.totalCalls, 2)
        XCTAssertEqual(record.text, "fresh session text.")
    }

    func testSpeakControllerOverrideTextAndLeaseRenewalFailureCancelQueuedChunks() throws {
        let tmpRoot = makeTempDir("streaming-override-tick")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let sampleRate = 16_000
        let clock = ManualSpeakClock(initialMs: 1_000)
        let broker = MockHardwareOverlayBroker()
        let leaseConfig = try OverlayLeaseConfig(ttlMs: 10_000, renewAheadMs: 2_000)
        let coordinator = HardMuteCoordinator(broker: broker, clock: clock, config: leaseConfig)
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()
        let oneChunk = makeTone(durationSec: 1.2, sampleRateHz: sampleRate, amplitude: 0.35)
            + makeSilence(durationSec: 0.3, sampleRateHz: sampleRate)
        let chunkerConfig = StreamingSilenceChunkerConfig(
            minChunkDurationSec: 1.0,
            silenceValleyDurationSec: 0.30,
            maxChunkDurationSec: 3.0
        )

        // (a) overrideText cancels queued chunks and skips trailing ASR.
        let entered1 = DispatchSemaphore(value: 0)
        let release1 = DispatchSemaphore(value: 0)
        let exited1 = DispatchSemaphore(value: 0)
        let asrOverride = GatedASREngine(
            blockCallIndex: 0,
            onEnterBlockedCall: { entered1.signal() },
            gate: release1,
            onExitBlockedCall: { exited1.signal() },
            responses: ["chunk 1", "queued must skip"]
        )
        let overrideController = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: asrOverride,
            clock: clock,
            streamingChunkerConfig: chunkerConfig
        )
        _ = try overrideController.startDictation(activeTarget: "Editor")
        feedInFrames(oneChunk, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        XCTAssertEqual(entered1.wait(timeout: .now() + 5.0), .success)
        feedInFrames(oneChunk, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        let overrideRec = try overrideController.stopDictation(overrideText: "manual override")
        release1.signal()
        XCTAssertEqual(exited1.wait(timeout: .now() + 5.0), .success)
        Thread.sleep(forTimeInterval: 0.05)
        XCTAssertEqual(overrideRec.text, "manual override.")
        XCTAssertEqual(asrOverride.totalCalls, 1)

        // (b) tick() lease renewal failure cancels queued chunks and preserves recovery WAV.
        let entered2 = DispatchSemaphore(value: 0)
        let release2 = DispatchSemaphore(value: 0)
        let exited2 = DispatchSemaphore(value: 0)
        let asrTick = GatedASREngine(
            blockCallIndex: 0,
            onEnterBlockedCall: { entered2.signal() },
            gate: release2,
            onExitBlockedCall: { exited2.signal() },
            responses: ["chunk 1", "queued must skip"]
        )
        let tickController = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: asrTick,
            clock: clock,
            streamingChunkerConfig: chunkerConfig
        )
        _ = try tickController.startDictation(activeTarget: "Editor")
        feedInFrames(oneChunk, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        XCTAssertEqual(entered2.wait(timeout: .now() + 5.0), .success)
        feedInFrames(oneChunk, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)

        broker.failRenew = true
        clock.advance(byMs: 9_000)
        XCTAssertThrowsError(try tickController.tick())
        release2.signal()
        XCTAssertEqual(exited2.wait(timeout: .now() + 5.0), .success)
        Thread.sleep(forTimeInterval: 0.05)
        XCTAssertEqual(asrTick.totalCalls, 1)
    }

    func testSpeakControllerBackgroundASRErrorSurfacesOnStopAndWritesFullRecoveryWav() throws {
        let tmpRoot = makeTempDir("streaming-error")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let sampleRate = 16_000
        let clock = ManualSpeakClock(initialMs: 1_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()

        let chunk1Failed = DispatchSemaphore(value: 0)
        let expectedError = AppleASRError.recognitionFailed("synthetic background chunk error")
        let asr = SequencedRecordingASREngine(
            responses: [
                .failure(expectedError),
                .success("should not run after fatal error"),
            ],
            onCallFinished: { callIdx in
                if callIdx == 0 { chunk1Failed.signal() }
            }
        )
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: asr,
            clock: clock,
            streamingChunkerConfig: StreamingSilenceChunkerConfig(
                minChunkDurationSec: 1.0,
                silenceValleyDurationSec: 0.30,
                maxChunkDurationSec: 3.0
            )
        )

        _ = try controller.startDictation(activeTarget: "Editor")
        let chunk1 = makeTone(durationSec: 1.2, sampleRateHz: sampleRate, amplitude: 0.35)
            + makeSilence(durationSec: 0.4, sampleRateHz: sampleRate)
        let tail = makeTone(durationSec: 0.6, sampleRateHz: sampleRate, amplitude: 0.35)
        feedInFrames(chunk1, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        XCTAssertEqual(chunk1Failed.wait(timeout: .now() + 5.0), .success)
        feedInFrames(tail, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        clock.advance(byMs: 2_200)

        XCTAssertThrowsError(try controller.stopDictation()) { err in
            XCTAssertEqual(err as? AppleASRError, expectedError)
        }
        if case .error(let code, _) = controller.currentState {
            XCTAssertEqual(code, .asrFailed)
        } else {
            XCTFail("expected .error(.asrFailed), got \(controller.currentState)")
        }

        XCTAssertEqual(asr.recordedCalls.count, 1)

        let recoveryDir = tmpRoot.appendingPathComponent("recovery", isDirectory: true)
        let wavFiles = try FileManager.default.contentsOfDirectory(atPath: recoveryDir.path).filter { $0.hasSuffix(".wav") }
        XCTAssertEqual(wavFiles.count, 1)
        let wavURL = recoveryDir.appendingPathComponent(wavFiles[0])
        XCTAssertEqual(filePermissions(wavURL.path), 0o600)
        let parsed = try WavFixtureLoader.parse(data: Data(contentsOf: wavURL))
        XCTAssertEqual(parsed.sampleRateHz, sampleRate)
        XCTAssertEqual(parsed.samples.count, chunk1.count + tail.count)
    }

    func testSpeakControllerSilentTrailingTailSkipsPostStopASRCall() throws {
        let tmpRoot = makeTempDir("streaming-silent-tail")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let sampleRate = 16_000
        let clock = ManualSpeakClock(initialMs: 1_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()

        let chunk1Done = DispatchSemaphore(value: 0)
        let asr = SequencedRecordingASREngine(
            responses: [.success("completed before pause")],
            onCallFinished: { callIdx in
                if callIdx == 0 { chunk1Done.signal() }
            }
        )
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: asr,
            clock: clock,
            streamingChunkerConfig: StreamingSilenceChunkerConfig(
                minChunkDurationSec: 1.0,
                silenceValleyDurationSec: 0.30,
                maxChunkDurationSec: 3.0
            )
        )

        _ = try controller.startDictation(activeTarget: "Editor")
        let chunk1 = makeTone(durationSec: 1.2, sampleRateHz: sampleRate, amplitude: 0.35)
            + makeSilence(durationSec: 0.4, sampleRateHz: sampleRate)
        feedInFrames(chunk1, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        XCTAssertEqual(chunk1Done.wait(timeout: .now() + 5.0), .success)

        let silentTail = makeSilence(durationSec: 0.8, sampleRateHz: sampleRate)
        feedInFrames(silentTail, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)

        asr.markStopPhaseStarted()
        let record = try controller.stopDictation()
        XCTAssertEqual(asr.recordedCalls.count, 1)
        XCTAssertFalse(asr.recordedCalls[0].duringStopPhase)
        XCTAssertEqual(record.text, "completed before pause.")
    }

    func testSpeakControllerHardSplitOverlapDeduplicationEndToEnd() throws {
        let tmpRoot = makeTempDir("streaming-overlap")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let sampleRate = 16_000
        let clock = ManualSpeakClock(initialMs: 1_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()

        let chunk1Done = DispatchSemaphore(value: 0)
        let asr = SequencedRecordingASREngine(
            responses: [
                .success("we need to ship the release"),
                .success("ship the release right now"),
            ],
            onCallFinished: { callIdx in
                if callIdx == 0 { chunk1Done.signal() }
            }
        )
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: asr,
            clock: clock,
            streamingChunkerConfig: StreamingSilenceChunkerConfig(
                minChunkDurationSec: 1.0,
                silenceValleyDurationSec: 0.40,
                maxChunkDurationSec: 2.0,
                hardSplitSearchWindowSec: 0.5,
                valleyFrameSec: 0.15
            )
        )

        _ = try controller.startDictation(activeTarget: "Editor")
        let continuous = makeTone(durationSec: 2.6, sampleRateHz: sampleRate, amplitude: 0.35)
        feedInFrames(continuous, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        XCTAssertEqual(chunk1Done.wait(timeout: .now() + 5.0), .success)

        let record = try controller.stopDictation()
        XCTAssertEqual(asr.recordedCalls.count, 2)
        XCTAssertEqual(record.text, "we need to ship the release right now.")
    }

    func testSpeakControllerClampsShorterStopCaptureSamplesSafely() throws {
        let tmpRoot = makeTempDir("streaming-clamp")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let sampleRate = 16_000
        let clock = ManualSpeakClock(initialMs: 1_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())

        let chunk1Done = DispatchSemaphore(value: 0)
        let asr = SequencedRecordingASREngine(
            responses: [.success("chunk one survived clamp")],
            onCallFinished: { callIdx in
                if callIdx == 0 { chunk1Done.signal() }
            }
        )
        let truncatedSource = TruncatingStopAudioSource(sampleRateHz: sampleRate, truncatedCountOnStop: 1_000)
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: truncatedSource,
            asrEngine: asr,
            clock: clock,
            streamingChunkerConfig: StreamingSilenceChunkerConfig(
                minChunkDurationSec: 1.0,
                silenceValleyDurationSec: 0.30,
                maxChunkDurationSec: 3.0
            )
        )

        _ = try controller.startDictation(activeTarget: "Editor")
        let chunk1 = makeTone(durationSec: 1.2, sampleRateHz: sampleRate, amplitude: 0.35)
            + makeSilence(durationSec: 0.4, sampleRateHz: sampleRate)
        truncatedSource.emit(frame: AudioFrame(samples: chunk1, sampleRateHz: sampleRate))
        XCTAssertEqual(chunk1Done.wait(timeout: .now() + 5.0), .success)

        let record = try controller.stopDictation()
        XCTAssertEqual(record.text, "chunk one survived clamp.")
    }

    func testSpeakControllerDeinitCancelsQueuedBackgroundChunks() throws {
        let tmpRoot = makeTempDir("streaming-deinit")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let sampleRate = 16_000
        let clock = ManualSpeakClock(initialMs: 1_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()

        let chunk1Entered = DispatchSemaphore(value: 0)
        let releaseChunk1 = DispatchSemaphore(value: 0)
        let chunk1Exited = DispatchSemaphore(value: 0)
        let asr = GatedASREngine(
            blockCallIndex: 0,
            onEnterBlockedCall: { chunk1Entered.signal() },
            gate: releaseChunk1,
            onExitBlockedCall: { chunk1Exited.signal() },
            responses: ["chunk 1", "chunk 2 should skip"]
        )

        do {
            let controller = SpeakController(
                vault: vault,
                hardMute: coordinator,
                audioSource: audio,
                asrEngine: asr,
                clock: clock,
                streamingChunkerConfig: StreamingSilenceChunkerConfig(
                    minChunkDurationSec: 1.0,
                    silenceValleyDurationSec: 0.30,
                    maxChunkDurationSec: 3.0
                )
            )
            _ = try controller.startDictation(activeTarget: "Editor")
            let oneChunk = makeTone(durationSec: 1.2, sampleRateHz: sampleRate, amplitude: 0.35)
                + makeSilence(durationSec: 0.4, sampleRateHz: sampleRate)
            feedInFrames(oneChunk, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
            XCTAssertEqual(chunk1Entered.wait(timeout: .now() + 5.0), .success)
            feedInFrames(oneChunk, sampleRateHz: sampleRate, frameDurationSec: 0.1, to: audio)
        }

        releaseChunk1.signal()
        XCTAssertEqual(chunk1Exited.wait(timeout: .now() + 5.0), .success)
        Thread.sleep(forTimeInterval: 0.05)
        XCTAssertEqual(asr.totalCalls, 1)
    }

    func testSpeakControllerStartupRollbackCancelsStreamingSession() throws {
        let tmpRoot = makeTempDir("streaming-rollback")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let clock = ManualSpeakClock(initialMs: 1_000)
        let failingBroker = MockHardwareOverlayBroker()
        failingBroker.failLease = true
        let failingCoordinator = HardMuteCoordinator(broker: failingBroker, clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()
        let asr = SequencedRecordingASREngine(responses: [.success("should not run")])
        let controller = SpeakController(
            vault: vault,
            hardMute: failingCoordinator,
            audioSource: audio,
            asrEngine: asr,
            clock: clock,
            streamingChunkerConfig: StreamingSilenceChunkerConfig(
                minChunkDurationSec: 1.0,
                silenceValleyDurationSec: 0.30,
                maxChunkDurationSec: 3.0
            )
        )

        XCTAssertThrowsError(try controller.startDictation(activeTarget: "Editor"))
        XCTAssertFalse(audio.isCapturing)
        XCTAssertEqual(asr.recordedCalls.count, 0)
    }

    // MARK: - Helpers

    private func makeTone(durationSec: Double, sampleRateHz: Int, amplitude: Float) -> [Float] {
        let count = Int((durationSec * Double(sampleRateHz)).rounded())
        return (0..<count).map { Float(sin(Double($0) * 0.09)) * amplitude }
    }

    private func makeSilence(durationSec: Double, sampleRateHz: Int) -> [Float] {
        let count = Int((durationSec * Double(sampleRateHz)).rounded())
        return [Float](repeating: 0.0, count: count)
    }

    private func feedInFrames(
        _ samples: [Float],
        sampleRateHz: Int,
        frameDurationSec: Double,
        to source: FixtureAudioCaptureSource
    ) {
        let frameSize = max(1, Int((frameDurationSec * Double(sampleRateHz)).rounded()))
        var cursor = 0
        while cursor < samples.count {
            let end = min(samples.count, cursor + frameSize)
            source.feed(frame: AudioFrame(samples: Array(samples[cursor..<end]), sampleRateHz: sampleRateHz))
            cursor = end
        }
    }

    private func makeTempDir(_ prefix: String) -> URL {
        URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
    }

    private func filePermissions(_ path: String) -> mode_t {
        var st = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(path, &st), 0)
        return st.st_mode & 0o777
    }
}

private final class SequencedRecordingASREngine: ASREngine, @unchecked Sendable {
    struct RecordedCall: Sendable {
        let samples: [Float]
        let sampleRateHz: Int
        let language: String
        let duringStopPhase: Bool
    }

    let computeUnitsName = "sequencedTestASR"
    private let lock = NSLock()
    private let responses: [Result<String, any Error>]
    private let onCallFinished: (@Sendable (Int) -> Void)?
    private var calls: [RecordedCall] = []
    private var inStopPhase = false

    init(
        responses: [Result<String, any Error>],
        onCallFinished: (@Sendable (Int) -> Void)? = nil
    ) {
        self.responses = responses
        self.onCallFinished = onCallFinished
    }

    var recordedCalls: [RecordedCall] {
        lock.withLock { calls }
    }

    func markStopPhaseStarted() {
        lock.withLock { inStopPhase = true }
    }

    func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        let (callIdx, response): (Int, Result<String, any Error>) = lock.withLock {
            let idx = calls.count
            calls.append(RecordedCall(
                samples: samples,
                sampleRateHz: sampleRateHz,
                language: language,
                duringStopPhase: inStopPhase
            ))
            let resp = idx < responses.count ? responses[idx] : .success("extra-\(idx)")
            return (idx, resp)
        }
        defer { onCallFinished?(callIdx) }
        switch response {
        case .success(let text):
            return TranscriptionResult(text: text, language: language, computeUnits: computeUnitsName, confidence: 1.0)
        case .failure(let error):
            throw error
        }
    }
}

private final class GatedASREngine: ASREngine, @unchecked Sendable {
    let computeUnitsName = "gatedTestASR"
    private let lock = NSLock()
    private let blockCallIndex: Int
    private let onEnterBlockedCall: @Sendable () -> Void
    private let gate: DispatchSemaphore
    private let onExitBlockedCall: @Sendable () -> Void
    private let responses: [String]
    private var callCount = 0

    init(
        blockCallIndex: Int,
        onEnterBlockedCall: @escaping @Sendable () -> Void,
        gate: DispatchSemaphore,
        onExitBlockedCall: @escaping @Sendable () -> Void,
        responses: [String]
    ) {
        self.blockCallIndex = blockCallIndex
        self.onEnterBlockedCall = onEnterBlockedCall
        self.gate = gate
        self.onExitBlockedCall = onExitBlockedCall
        self.responses = responses
    }

    var totalCalls: Int {
        lock.withLock { callCount }
    }

    func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        let idx: Int = lock.withLock {
            let current = callCount
            callCount += 1
            return current
        }
        if idx == blockCallIndex {
            onEnterBlockedCall()
            gate.wait()
            onExitBlockedCall()
        }
        let text = idx < responses.count ? responses[idx] : "call-\(idx)"
        return TranscriptionResult(text: text, language: language, computeUnits: computeUnitsName, confidence: 1.0)
    }
}

private final class NonStreamingMockAudioSource: AudioCaptureSource, @unchecked Sendable {
    private let samplesToReturn: [Float]
    let lastCapturedSampleRateHz: Int

    init(samplesToReturn: [Float], sampleRateHz: Int) {
        self.samplesToReturn = samplesToReturn
        self.lastCapturedSampleRateHz = sampleRateHz
    }

    func startCapture(onFrame: @escaping @Sendable (AudioFrame) -> Void) throws {
        // Deliberately never calls `onFrame`, simulating legacy batch mock sources.
    }

    func stopCapture() -> [Float] {
        samplesToReturn
    }
}

private final class TruncatingStopAudioSource: AudioCaptureSource, @unchecked Sendable {
    private let lock = NSLock()
    let lastCapturedSampleRateHz: Int
    private let truncatedCountOnStop: Int
    private var handler: (@Sendable (AudioFrame) -> Void)?

    init(sampleRateHz: Int, truncatedCountOnStop: Int) {
        self.lastCapturedSampleRateHz = sampleRateHz
        self.truncatedCountOnStop = truncatedCountOnStop
    }

    func startCapture(onFrame: @escaping @Sendable (AudioFrame) -> Void) throws {
        lock.withLock { handler = onFrame }
    }

    func emit(frame: AudioFrame) {
        let cb = lock.withLock { handler }
        cb?(frame)
    }

    func stopCapture() -> [Float] {
        lock.withLock { handler = nil }
        return [Float](repeating: 0.2, count: truncatedCountOnStop)
    }
}
