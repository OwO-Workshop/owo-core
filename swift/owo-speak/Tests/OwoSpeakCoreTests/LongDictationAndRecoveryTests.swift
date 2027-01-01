import CoreML
import Darwin
import Foundation
import OwoSpeakCore
import XCTest

final class LongDictationAndRecoveryTests: XCTestCase {

    // MARK: - 1. AudioChunker Tests

    func testAudioChunker82sAnd180sZeroDroppedSamplesAndSilenceValleys() {
        let sampleRate = 16_000
        for durationSec in [82, 180] {
            // Build synthetic speech (4.2s) + silence valley (0.8s) repeating pattern every 5.0s.
            let totalSamples = durationSec * sampleRate
            var samples = [Float](repeating: 0.0, count: totalSamples)
            let cycleSamples = 5 * sampleRate
            let speechSamplesInCycle = Int(4.2 * Double(sampleRate))

            for idx in 0..<totalSamples {
                let posInCycle = idx % cycleSamples
                if posInCycle < speechSamplesInCycle {
                    samples[idx] = Float(sin(Double(idx) * 0.09) * 0.35)
                } else {
                    samples[idx] = 0.0
                }
            }

            let chunks = AudioChunker.splitAtSilenceValleys(
                samples: samples,
                sampleRateHz: Double(sampleRate),
                targetChunkSec: 22.0,
                maxChunkSec: 28.0,
                searchWindowSec: 5.0,
                valleyFrameSec: 0.15
            )

            XCTAssertGreaterThan(chunks.count, 1, "expected multiple chunks for \(durationSec)s audio")

            // Zero dropped samples: exact sample-for-sample concatenation match.
            let recombined = chunks.flatMap { $0 }
            XCTAssertEqual(recombined.count, samples.count, "sample count mismatch for \(durationSec)s")
            XCTAssertEqual(recombined, samples, "recombined samples differ for \(durationSec)s")

            let maxChunkSamples = 28 * sampleRate
            for (chunkIdx, chunk) in chunks.enumerated() {
                XCTAssertFalse(chunk.isEmpty, "chunk \(chunkIdx) should not be empty")
                XCTAssertLessThanOrEqual(
                    chunk.count,
                    maxChunkSamples,
                    "chunk \(chunkIdx) exceeded 28s cap for \(durationSec)s audio"
                )
            }

            // Every split point between consecutive chunks must land inside a silence valley (very low RMS).
            var cursor = 0
            let halfWindow = Int(0.05 * Double(sampleRate)) // ±50ms around split point
            for chunkIdx in 0..<(chunks.count - 1) {
                cursor += chunks[chunkIdx].count
                let lo = max(0, cursor - halfWindow)
                let hi = min(samples.count, cursor + halfWindow)
                let valleyRMS = rms(of: samples[lo..<hi])
                XCTAssertLessThan(
                    valleyRMS,
                    0.01,
                    "split \(chunkIdx) at \(Double(cursor) / Double(sampleRate))s did not land in silence valley (rms=\(valleyRMS))"
                )
            }
        }
    }

    func testAudioChunkerShortClipStaysSingleChunkAndHandlesEdgeCases() {
        let sampleRate = 16_000
        let shortSamples = (0..<(12 * sampleRate)).map { Float(sin(Double($0) * 0.1) * 0.3) }
        let shortChunks = AudioChunker.splitAtSilenceValleys(
            samples: shortSamples,
            sampleRateHz: Double(sampleRate)
        )
        XCTAssertEqual(shortChunks.count, 1)
        XCTAssertEqual(shortChunks[0], shortSamples)

        // Empty buffer returns empty list cleanly.
        XCTAssertTrue(AudioChunker.splitAtSilenceValleys(samples: [], sampleRateHz: 16_000).isEmpty)

        // Invalid sample rate fails safely without crashing or dropping samples.
        let invalidRateChunks = AudioChunker.splitAtSilenceValleys(samples: [0.1, -0.2, 0.3], sampleRateHz: 0.0)
        XCTAssertEqual(invalidRateChunks, [[0.1, -0.2, 0.3]])

        // Tiny trailing remainder (< 1.0s) merges into previous chunk with zero dropped samples.
        // 28.5s total with speech everywhere except a single silence valley at 27.6s..28.0s (leaving ~0.7s remainder).
        let total = Int(28.5 * Double(sampleRate))
        var samples = (0..<total).map { Float(sin(Double($0) * 0.11) * 0.3) }
        let valleyStart = Int(27.6 * Double(sampleRate))
        let valleyEnd = Int(28.0 * Double(sampleRate))
        for i in valleyStart..<valleyEnd {
            samples[i] = 0.0
        }
        let mergedChunks = AudioChunker.splitAtSilenceValleys(
            samples: samples,
            sampleRateHz: Double(sampleRate),
            targetChunkSec: 22.0,
            maxChunkSec: 28.0,
            searchWindowSec: 5.0,
            valleyFrameSec: 0.15
        )
        XCTAssertEqual(mergedChunks.flatMap { $0 }, samples)
        XCTAssertEqual(mergedChunks.count, 1, "tiny <1.0s remainder should merge rather than emit an orphan tiny chunk")
    }

    // MARK: - 2. AppleTranscriptAccumulator & AppleOnDeviceASREngine Helpers Tests

    func testAppleTranscriptAccumulatorMultiPauseResetsWithTimestamps() {
        // 2 consecutive utterances
        var acc2 = AppleTranscriptAccumulator()
        acc2.observe(text: "Hello there.", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 1.0, hasMetadata: false)
        acc2.observe(text: "How are you?", firstSegmentTimestamp: 2.2, maxSegmentEndTime: 3.1, hasMetadata: true)
        XCTAssertEqual(acc2.combinedTranscript(), "Hello there. How are you?")

        // 3 consecutive utterances
        var acc3 = AppleTranscriptAccumulator()
        acc3.observe(text: "Part one.", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 0.9, hasMetadata: true)
        acc3.observe(text: "Part two.", firstSegmentTimestamp: 2.0, maxSegmentEndTime: 2.8, hasMetadata: true)
        acc3.observe(text: "Part three.", firstSegmentTimestamp: 4.1, maxSegmentEndTime: 5.0, hasMetadata: true)
        XCTAssertEqual(acc3.combinedTranscript(), "Part one. Part two. Part three.")

        // 4 consecutive utterances separated by Speech.framework pause-resets + timestamp jumps.
        var acc = AppleTranscriptAccumulator()

        // Utterance 1
        acc.observe(text: "First we need", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 1.0, hasMetadata: false)
        acc.observe(text: "First we need to check the audio pipeline.", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 2.8, hasMetadata: false)

        // Pause -> Utterance 2 (Speech.framework resets formattedString and jumps timestamp)
        acc.observe(text: "Second", firstSegmentTimestamp: 4.5, maxSegmentEndTime: 5.0, hasMetadata: false)
        acc.observe(text: "Second we split long recordings at silence valleys.", firstSegmentTimestamp: 4.5, maxSegmentEndTime: 8.2, hasMetadata: true)

        // Pause -> Utterance 3
        acc.observe(text: "Third we accumulate every utterance safely.", firstSegmentTimestamp: 10.1, maxSegmentEndTime: 13.4, hasMetadata: false)

        // Pause -> Utterance 4
        acc.observe(text: "Finally we write a recovery file if anything fails.", firstSegmentTimestamp: 15.0, maxSegmentEndTime: 18.6, hasMetadata: true)

        XCTAssertEqual(
            acc.combinedTranscript(),
            "First we need to check the audio pipeline. Second we split long recordings at silence valleys. Third we accumulate every utterance safely. Finally we write a recovery file if anything fails."
        )
    }

    func testAppleTranscriptAccumulatorTextOnlyResetWithoutTimestamps() {
        // Simulates Speech.framework resetting formattedString AND timestamps back to nil / 0.0 after a pause.
        var acc = AppleTranscriptAccumulator()
        acc.observe(text: "This is the first complete sentence we spoke", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc.observe(text: "Now", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc.observe(text: "Now here is the second sentence", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc.observe(text: "And the third part too", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)

        XCTAssertEqual(
            acc.combinedTranscript(),
            "This is the first complete sentence we spoke Now here is the second sentence And the third part too"
        )
    }

    func testAppleTranscriptAccumulatorLiveRefinementWithoutDuplication() {
        var acc = AppleTranscriptAccumulator()
        acc.observe(text: "hello", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 0.5, hasMetadata: false)
        acc.observe(text: "hello world", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 1.0, hasMetadata: false)
        acc.observe(text: "hello world how are you", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 2.1, hasMetadata: false)
        // Live punctuation & capitalization refinement of the same utterance.
        acc.observe(text: "Hello, world! How are you?", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 2.1, hasMetadata: true)
        // Redundant final callback repeating the exact finalized utterance must not duplicate.
        acc.observe(text: "Hello, world! How are you?", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 2.1, hasMetadata: true)

        XCTAssertEqual(acc.combinedTranscript(), "Hello, world! How are you?")

        // Filler removal refinement keeps same utterance without duplicating.
        var acc2 = AppleTranscriptAccumulator()
        acc2.observe(text: "um hello world this is a test", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 2.5, hasMetadata: false)
        acc2.observe(text: "Hello world, this is a test.", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 2.5, hasMetadata: true)
        XCTAssertEqual(acc2.combinedTranscript(), "Hello world, this is a test.")
    }

    func testAppleTranscriptAccumulatorEmptyResetAfterPauseAndMultiChunkJoin() {
        var acc = AppleTranscriptAccumulator()
        acc.observe(text: "Opening remark before pause.", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 2.0, hasMetadata: false)
        // Empty partial after pause must NOT wipe prior speech.
        acc.observe(text: "   ", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        XCTAssertEqual(acc.combinedTranscript(), "Opening remark before pause.")

        // Subsequent utterance appends cleanly after the empty reset.
        acc.observe(text: "Closing remark after pause.", firstSegmentTimestamp: 3.5, maxSegmentEndTime: 5.2, hasMetadata: true)
        XCTAssertEqual(acc.combinedTranscript(), "Opening remark before pause. Closing remark after pause.")

        // Multi-chunk join drops empty/whitespace chunks and joins cleanly with single space.
        let joined = AppleOnDeviceASREngine.joinTranscripts([
            "  First chunk transcript. ",
            "",
            "   ",
            "Second chunk transcript.",
            "\nThird chunk transcript.\t",
        ])
        XCTAssertEqual(joined, "First chunk transcript. Second chunk transcript. Third chunk transcript.")

        // Dynamic per-chunk timeout scales above the 12s floor and caps strictly below SpeakUIActions's 30s RPC timeout.
        XCTAssertEqual(AppleOnDeviceASREngine.perChunkTimeoutSeconds(chunkSampleCount: 5 * 16_000, sampleRateHz: 16_000), 12.0, accuracy: 0.01)
        XCTAssertEqual(AppleOnDeviceASREngine.perChunkTimeoutSeconds(chunkSampleCount: 12 * 16_000, sampleRateHz: 16_000), 18.0, accuracy: 0.01)
        XCTAssertEqual(AppleOnDeviceASREngine.perChunkTimeoutSeconds(chunkSampleCount: 22 * 16_000, sampleRateHz: 16_000), 24.0, accuracy: 0.01)
        XCTAssertEqual(AppleOnDeviceASREngine.perChunkTimeoutSeconds(chunkSampleCount: 28 * 16_000, sampleRateHz: 16_000), 24.0, accuracy: 0.01)
    }

    func testAppleTranscriptAccumulatorZeroPlaceholderPartialsThenRealFinalDoesNotDuplicate() {
        // Exact live bug repro #1: Apple on-device partials emit (0.0, 0.0), then final arrives with real timestamps.
        var acc1 = AppleTranscriptAccumulator()
        acc1.observe(text: "Test", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.0, hasMetadata: false)
        acc1.observe(text: "Test test", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.0, hasMetadata: false)
        acc1.observe(text: "Test test test", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.0, hasMetadata: false)
        acc1.observe(text: "Test test test.", firstSegmentTimestamp: 0.4, maxSegmentEndTime: 2.0, hasMetadata: true)
        XCTAssertEqual(acc1.combinedTranscript(), "Test test test.")

        // Exact live bug repro #2: punctuation/capitalization refinement on finalization after zero-placeholder partials.
        var acc2 = AppleTranscriptAccumulator()
        acc2.observe(text: "Sweet it's working", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.0, hasMetadata: false)
        acc2.observe(text: "Sweet, it's working.", firstSegmentTimestamp: 0.35, maxSegmentEndTime: 1.8, hasMetadata: true)
        XCTAssertEqual(acc2.combinedTranscript(), "Sweet, it's working.")

        // Filler-removal refinement on finalization after zero-placeholder partials must also not duplicate.
        var acc3 = AppleTranscriptAccumulator()
        acc3.observe(text: "um sweet it's working", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.0, hasMetadata: false)
        acc3.observe(text: "Sweet, it's working.", firstSegmentTimestamp: 0.4, maxSegmentEndTime: 1.9, hasMetadata: true)
        XCTAssertEqual(acc3.combinedTranscript(), "Sweet, it's working.")

        // Alignment shift on an already-timestamped single-word utterance with identical words must not duplicate.
        var acc4 = AppleTranscriptAccumulator()
        acc4.observe(text: "Test", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.3, hasMetadata: false)
        acc4.observe(text: "Test.", firstSegmentTimestamp: 0.25, maxSegmentEndTime: 0.7, hasMetadata: true)
        XCTAssertEqual(acc4.combinedTranscript(), "Test.")

        // Multi-utterance dictation after an initially zero-placeholder utterance still splits cleanly at a real pause.
        var acc5 = AppleTranscriptAccumulator()
        acc5.observe(text: "First utterance", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.0, hasMetadata: false)
        acc5.observe(text: "First utterance.", firstSegmentTimestamp: 0.3, maxSegmentEndTime: 1.5, hasMetadata: true)
        acc5.observe(text: "Second utterance.", firstSegmentTimestamp: 3.1, maxSegmentEndTime: 4.4, hasMetadata: true)
        XCTAssertEqual(acc5.combinedTranscript(), "First utterance. Second utterance.")

        // Zero-placeholder partial followed by extended real-timestamp final refines in place.
        var acc6 = AppleTranscriptAccumulator()
        acc6.observe(text: "Sweet it's", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.0, hasMetadata: false)
        acc6.observe(text: "Sweet, it's working.", firstSegmentTimestamp: 0.4, maxSegmentEndTime: 1.9, hasMetadata: true)
        XCTAssertEqual(acc6.combinedTranscript(), "Sweet, it's working.")

        // Repeated identical phrase after a real pause (without an empty partial) preserves both utterances.
        var acc7 = AppleTranscriptAccumulator()
        acc7.observe(text: "Hello there.", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 1.0, hasMetadata: true)
        acc7.observe(text: "Hello there.", firstSegmentTimestamp: 3.0, maxSegmentEndTime: 4.0, hasMetadata: true)
        XCTAssertEqual(acc7.combinedTranscript(), "Hello there. Hello there.")
    }

    func testAppleTranscriptAccumulatorTransientEmptyPartialBeforeFinalDoesNotDuplicate() {
        // Transient empty partial with unpopulated timings followed by identical final must refine, not duplicate.
        var acc1 = AppleTranscriptAccumulator()
        acc1.observe(text: "Sweet it's working", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc1.observe(text: "", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc1.observe(text: "Sweet, it's working.", firstSegmentTimestamp: 0.4, maxSegmentEndTime: 1.9, hasMetadata: true)
        XCTAssertEqual(acc1.combinedTranscript(), "Sweet, it's working.")

        // Transient empty partial with overlapping timestamps followed by identical final must not duplicate.
        var acc2 = AppleTranscriptAccumulator()
        acc2.observe(text: "Test test test", firstSegmentTimestamp: 0.4, maxSegmentEndTime: 1.8, hasMetadata: false)
        acc2.observe(text: "   ", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc2.observe(text: "Test, test, test.", firstSegmentTimestamp: 0.4, maxSegmentEndTime: 1.8, hasMetadata: true)
        XCTAssertEqual(acc2.combinedTranscript(), "Test, test, test.")

        // Transient empty partial followed by prefix-extended final without advancing timestamp must not duplicate.
        var acc3 = AppleTranscriptAccumulator()
        acc3.observe(text: "Sweet it's", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc3.observe(text: "", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc3.observe(text: "Sweet, it's working.", firstSegmentTimestamp: 0.4, maxSegmentEndTime: 1.9, hasMetadata: true)
        XCTAssertEqual(acc3.combinedTranscript(), "Sweet, it's working.")

        // Legitimate pause-reset with advancing positive timestamp preserves even an identical repeated phrase.
        var acc4 = AppleTranscriptAccumulator()
        acc4.observe(text: "Hello there.", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 1.0, hasMetadata: true)
        acc4.observe(text: "", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc4.observe(text: "Hello there.", firstSegmentTimestamp: 3.0, maxSegmentEndTime: 4.0, hasMetadata: true)
        XCTAssertEqual(acc4.combinedTranscript(), "Hello there. Hello there.")

        // Legitimate text-only pause-reset after empty partial with diverged words still commits prior utterance.
        var acc5 = AppleTranscriptAccumulator()
        acc5.observe(text: "Part one.", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc5.observe(text: "", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc5.observe(text: "Part two.", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        XCTAssertEqual(acc5.combinedTranscript(), "Part one. Part two.")

        // Finalized utterance + empty partial + zero-placeholder divergent new utterance must not drop utterance 1 or duplicate utterance 2.
        var acc6 = AppleTranscriptAccumulator()
        acc6.observe(text: "Wait.", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 0.7, hasMetadata: true)
        acc6.observe(text: "", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc6.observe(text: "Hold on a minute", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.0, hasMetadata: false)
        acc6.observe(text: "Hold on a minute please", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.0, hasMetadata: false)
        XCTAssertEqual(acc6.combinedTranscript(), "Wait. Hold on a minute please")

        // Filler removal and apostrophe/word refinement across a transient empty partial must not duplicate.
        var acc7 = AppleTranscriptAccumulator()
        acc7.observe(text: "um sweet it's working", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.0, hasMetadata: false)
        acc7.observe(text: "", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc7.observe(text: "Sweet, it's working.", firstSegmentTimestamp: 0.4, maxSegmentEndTime: 1.9, hasMetadata: true)
        XCTAssertEqual(acc7.combinedTranscript(), "Sweet, it's working.")

        var acc8 = AppleTranscriptAccumulator()
        acc8.observe(text: "Sweet its working", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.0, hasMetadata: false)
        acc8.observe(text: "", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc8.observe(text: "Sweet, it's working.", firstSegmentTimestamp: 0.4, maxSegmentEndTime: 1.9, hasMetadata: true)
        XCTAssertEqual(acc8.combinedTranscript(), "Sweet, it's working.")

        // Overlapping alignment shift across a transient empty partial must not duplicate.
        var acc9 = AppleTranscriptAccumulator()
        acc9.observe(text: "Test", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.3, hasMetadata: false)
        acc9.observe(text: "", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc9.observe(text: "Test.", firstSegmentTimestamp: 0.25, maxSegmentEndTime: 0.7, hasMetadata: true)
        XCTAssertEqual(acc9.combinedTranscript(), "Test.")
    }

    func testAppleTranscriptAccumulatorMetadataDoesNotResetPrefixOrRefinement() {
        // Observed 39d3f85 bug: metadata latches early, then prefix extension A -> A+B must not duplicate.
        var acc1 = AppleTranscriptAccumulator()
        acc1.observe(text: "Test", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 0.5, hasMetadata: true)
        acc1.observe(text: "Test test", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 1.0, hasMetadata: true)
        acc1.observe(text: "Test test test.", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 1.6, hasMetadata: true)
        XCTAssertEqual(acc1.combinedTranscript(), "Test test test.")

        // Multi-clause A -> A+B extension after metadata (with or without metadata on later callbacks) must not duplicate.
        var acc2 = AppleTranscriptAccumulator()
        acc2.observe(text: "Let's check the audio pipeline", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 1.8, hasMetadata: true)
        acc2.observe(text: "Let's check the audio pipeline and verify zero duplication.", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 3.5, hasMetadata: false)
        acc2.observe(text: "Let's check the audio pipeline and verify zero duplication on macOS.", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 4.2, hasMetadata: true)
        XCTAssertEqual(acc2.combinedTranscript(), "Let's check the audio pipeline and verify zero duplication on macOS.")

        // In-place minor word refinement after metadata must refine instead of committing a duplicate.
        var acc3 = AppleTranscriptAccumulator()
        acc3.observe(text: "Sweet its working great", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 1.5, hasMetadata: true)
        acc3.observe(text: "Sweet, it's working great.", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 1.6, hasMetadata: true)
        XCTAssertEqual(acc3.combinedTranscript(), "Sweet, it's working great.")

        // Leading filler removal refinement after metadata must not duplicate.
        var acc4 = AppleTranscriptAccumulator()
        acc4.observe(text: "um let's test this speech model", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 2.0, hasMetadata: true)
        acc4.observe(text: "Let's test this speech model.", firstSegmentTimestamp: 0.3, maxSegmentEndTime: 2.0, hasMetadata: true)
        XCTAssertEqual(acc4.combinedTranscript(), "Let's test this speech model.")

        // Prefix extension across a transient empty partial after metadata must not duplicate.
        var acc5 = AppleTranscriptAccumulator()
        acc5.observe(text: "Test test", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 1.0, hasMetadata: true)
        acc5.observe(text: "", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc5.observe(text: "Test test test.", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 1.6, hasMetadata: true)
        XCTAssertEqual(acc5.combinedTranscript(), "Test test test.")

        // Prefix extension with zero-placeholder partial across an empty partial after metadata must not duplicate.
        var acc6 = AppleTranscriptAccumulator()
        acc6.observe(text: "Wait.", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 0.7, hasMetadata: true)
        acc6.observe(text: "", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc6.observe(text: "Wait a minute", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.0, hasMetadata: false)
        acc6.observe(text: "Wait a minute please.", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 1.9, hasMetadata: true)
        XCTAssertEqual(acc6.combinedTranscript(), "Wait a minute please.")

        // High-overlap refinement across a transient empty partial after metadata must not duplicate.
        var acc7 = AppleTranscriptAccumulator()
        acc7.observe(text: "Sweet its working great", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 1.5, hasMetadata: true)
        acc7.observe(text: "", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc7.observe(text: "Sweet, it's working great.", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 1.6, hasMetadata: true)
        XCTAssertEqual(acc7.combinedTranscript(), "Sweet, it's working great.")
    }

    func testAppleTranscriptAccumulatorSameWordsMetadataAndTimestampJitter() {
        // Identical-word replay with prevHasMetadata == true and overlapping timestamp must not double.
        var acc1 = AppleTranscriptAccumulator()
        acc1.observe(text: "Test test test", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.3, hasMetadata: true)
        acc1.observe(text: "Test test test.", firstSegmentTimestamp: 0.25, maxSegmentEndTime: 1.8, hasMetadata: true)
        XCTAssertEqual(acc1.combinedTranscript(), "Test test test.")

        // Identical-word replay with prevHasMetadata == true and slight timestamp jitter past prevEnd must not double.
        var acc2 = AppleTranscriptAccumulator()
        acc2.observe(text: "Test test test", firstSegmentTimestamp: 0.4, maxSegmentEndTime: 1.5, hasMetadata: true)
        acc2.observe(text: "Test test test.", firstSegmentTimestamp: 1.65, maxSegmentEndTime: 2.5, hasMetadata: true)
        XCTAssertEqual(acc2.combinedTranscript(), "Test test test.")

        // Identical-word replay across an empty partial with prevHasMetadata == true and slight jitter must not double.
        var acc3 = AppleTranscriptAccumulator()
        acc3.observe(text: "Test test test", firstSegmentTimestamp: 0.4, maxSegmentEndTime: 1.5, hasMetadata: true)
        acc3.observe(text: "", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc3.observe(text: "Test test test.", firstSegmentTimestamp: 1.62, maxSegmentEndTime: 2.5, hasMetadata: true)
        XCTAssertEqual(acc3.combinedTranscript(), "Test test test.")

        // Genuine post-pause repeat well past jitter tolerance still commits both utterances.
        var acc4 = AppleTranscriptAccumulator()
        acc4.observe(text: "Test test test.", firstSegmentTimestamp: 0.4, maxSegmentEndTime: 1.5, hasMetadata: true)
        acc4.observe(text: "Test test test.", firstSegmentTimestamp: 3.0, maxSegmentEndTime: 4.1, hasMetadata: true)
        XCTAssertEqual(acc4.combinedTranscript(), "Test test test. Test test test.")
    }

    func testAppleTranscriptAccumulatorGenuinePostPauseResetStillCommits() {
        // Divergent new utterance sharing only the first word after metadata without timestamps must still commit both.
        var acc1 = AppleTranscriptAccumulator()
        acc1.observe(text: "I think this works well.", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: true)
        acc1.observe(text: "I want to go home now.", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: true)
        XCTAssertEqual(acc1.combinedTranscript(), "I think this works well. I want to go home now.")

        // Divergent new utterance after metadata with advancing timestamps must commit both clauses.
        var acc2 = AppleTranscriptAccumulator()
        acc2.observe(text: "First clause done.", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 1.4, hasMetadata: true)
        acc2.observe(text: "Second clause starts here.", firstSegmentTimestamp: 2.6, maxSegmentEndTime: 4.0, hasMetadata: true)
        XCTAssertEqual(acc2.combinedTranscript(), "First clause done. Second clause starts here.")

        // Divergent replacement after metadata + empty partial must commit prior clause.
        var acc3 = AppleTranscriptAccumulator()
        acc3.observe(text: "Check the logs.", firstSegmentTimestamp: 0.2, maxSegmentEndTime: 1.0, hasMetadata: true)
        acc3.observe(text: "", firstSegmentTimestamp: nil, maxSegmentEndTime: nil, hasMetadata: false)
        acc3.observe(text: "Now verify tests.", firstSegmentTimestamp: 0.0, maxSegmentEndTime: 0.0, hasMetadata: false)
        XCTAssertEqual(acc3.combinedTranscript(), "Check the logs. Now verify tests.")
    }

    func testAppleTranscriptAccumulatorSlidingWindowOverlapTrimming() {
        // Sliding-window compaction (A+B -> B+C) at the exact 3-word overlap threshold emits A B C instead of A B B C.
        var acc1 = AppleTranscriptAccumulator()
        acc1.observe(
            text: "First we opened the repository and checked the audio pipeline",
            firstSegmentTimestamp: 0.1,
            maxSegmentEndTime: 3.0,
            hasMetadata: false
        )
        acc1.observe(
            text: "the audio pipeline and verified zero duplication",
            firstSegmentTimestamp: nil,
            maxSegmentEndTime: nil,
            hasMetadata: false
        )
        XCTAssertEqual(
            acc1.combinedTranscript(),
            "First we opened the repository and checked the audio pipeline and verified zero duplication"
        )

        // Repeated 10-word clause across a lostLeadingPrefix sliding-window pause trims cleanly.
        var acc2 = AppleTranscriptAccumulator()
        acc2.observe(
            text: "Earlier today we audited the local speech pipeline on Apple Silicon and noticed that long pauses caused repeated clauses around reset boundaries",
            firstSegmentTimestamp: 0.2,
            maxSegmentEndTime: 6.4,
            hasMetadata: false
        )
        acc2.observe(
            text: "noticed that long pauses caused repeated clauses around reset boundaries when the live buffer compacted earlier speech",
            firstSegmentTimestamp: nil,
            maxSegmentEndTime: nil,
            hasMetadata: false
        )
        XCTAssertEqual(
            acc2.combinedTranscript(),
            "Earlier today we audited the local speech pipeline on Apple Silicon and noticed that long pauses caused repeated clauses around reset boundaries when the live buffer compacted earlier speech"
        )

        // Multi-pause chained compaction (A+B -> B+C -> B2+C+D) trims even when C alone is shorter than 3 words.
        var acc3 = AppleTranscriptAccumulator()
        acc3.observe(
            text: "First we prepare the input audio stream and check the capture buffer",
            firstSegmentTimestamp: 0.1,
            maxSegmentEndTime: 3.0,
            hasMetadata: false
        )
        acc3.observe(
            text: "check the capture buffer then split",
            firstSegmentTimestamp: 2.0,
            maxSegmentEndTime: 4.0,
            hasMetadata: false
        )
        acc3.observe(
            text: "the capture buffer then split into clean silence valleys",
            firstSegmentTimestamp: 4.5,
            maxSegmentEndTime: 7.0,
            hasMetadata: true
        )
        XCTAssertEqual(
            acc3.combinedTranscript(),
            "First we prepare the input audio stream and check the capture buffer then split into clean silence valleys"
        )

        // Casing and punctuation differences across the overlap seam trim cleanly while preserving retained token formatting.
        var acc4 = AppleTranscriptAccumulator()
        acc4.observe(
            text: "First, we opened the repo and checked the Audio Pipeline.",
            firstSegmentTimestamp: 0.1,
            maxSegmentEndTime: 2.8,
            hasMetadata: true
        )
        acc4.observe(
            text: "the audio pipeline, — and then we ran \"Swift\" tests!",
            firstSegmentTimestamp: 3.4,
            maxSegmentEndTime: 5.5,
            hasMetadata: true
        )
        XCTAssertEqual(
            acc4.combinedTranscript(),
            "First, we opened the repo and checked the Audio Pipeline. and then we ran \"Swift\" tests!"
        )

        // Live extension of a post-reset partial that initially overlapped the prior suffix still refines cleanly.
        var acc5 = AppleTranscriptAccumulator()
        acc5.observe(
            text: "First we opened the repository and checked the audio pipeline",
            firstSegmentTimestamp: 0.1,
            maxSegmentEndTime: 2.8,
            hasMetadata: false
        )
        acc5.observe(
            text: "the audio pipeline",
            firstSegmentTimestamp: nil,
            maxSegmentEndTime: nil,
            hasMetadata: false
        )
        acc5.observe(
            text: "the audio pipeline and shipped the fix.",
            firstSegmentTimestamp: nil,
            maxSegmentEndTime: nil,
            hasMetadata: true
        )
        XCTAssertEqual(
            acc5.combinedTranscript(),
            "First we opened the repository and checked the audio pipeline and shipped the fix."
        )
    }

    func testAppleTranscriptAccumulatorAdjacentClauseDedupeAndPreservesLegitimateRepeats() {
        // Full suffix subsumption (A+B -> B with >= 3 normalized words) drops the redundant suffix clause.
        var acc1 = AppleTranscriptAccumulator()
        acc1.observe(
            text: "First we opened the repo and checked the audio pipeline.",
            firstSegmentTimestamp: 0.1,
            maxSegmentEndTime: 2.5,
            hasMetadata: true
        )
        acc1.observe(
            text: "Checked the audio pipeline.",
            firstSegmentTimestamp: 3.5,
            maxSegmentEndTime: 4.5,
            hasMetadata: true
        )
        XCTAssertEqual(
            acc1.combinedTranscript(),
            "First we opened the repo and checked the audio pipeline."
        )

        // Interior subsumed clause from the immediately preceding committed utterance is deduplicated.
        var acc2 = AppleTranscriptAccumulator()
        acc2.observe(
            text: "First we opened the repo and checked the audio pipeline before running the release suite.",
            firstSegmentTimestamp: 0.1,
            maxSegmentEndTime: 4.0,
            hasMetadata: true
        )
        acc2.observe(
            text: "and checked the audio pipeline.",
            firstSegmentTimestamp: 5.2,
            maxSegmentEndTime: 6.5,
            hasMetadata: true
        )
        XCTAssertEqual(
            acc2.combinedTranscript(),
            "First we opened the repo and checked the audio pipeline before running the release suite."
        )

        // Identical multi-word adjacent clause (>= 3 words, >= 2 distinct words) deduplicates cleanly.
        var acc3 = AppleTranscriptAccumulator()
        acc3.observe(
            text: "We should check the audio pipeline before merging.",
            firstSegmentTimestamp: 0.1,
            maxSegmentEndTime: 2.4,
            hasMetadata: true
        )
        acc3.observe(
            text: "We should check the audio pipeline before merging.",
            firstSegmentTimestamp: 3.5,
            maxSegmentEndTime: 5.8,
            hasMetadata: true
        )
        XCTAssertEqual(
            acc3.combinedTranscript(),
            "We should check the audio pipeline before merging."
        )

        // Short legitimate repetitions (<= 2 words) are never trimmed or swallowed.
        var acc4 = AppleTranscriptAccumulator()
        acc4.observe(text: "Hello there.", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 1.0, hasMetadata: true)
        acc4.observe(text: "Hello there.", firstSegmentTimestamp: 3.0, maxSegmentEndTime: 4.0, hasMetadata: true)
        XCTAssertEqual(acc4.combinedTranscript(), "Hello there. Hello there.")

        var acc5 = AppleTranscriptAccumulator()
        acc5.observe(text: "First clause yes indeed.", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 1.5, hasMetadata: true)
        acc5.observe(text: "Yes indeed we should ship.", firstSegmentTimestamp: 2.5, maxSegmentEndTime: 4.0, hasMetadata: true)
        XCTAssertEqual(acc5.combinedTranscript(), "First clause yes indeed. Yes indeed we should ship.")

        // Non-adjacent legitimate clause repetitions (X -> Y -> X) remain intact.
        var acc6 = AppleTranscriptAccumulator()
        acc6.observe(text: "We need to check the logs.", firstSegmentTimestamp: 0.1, maxSegmentEndTime: 1.5, hasMetadata: true)
        acc6.observe(text: "Then restart the local daemon.", firstSegmentTimestamp: 2.5, maxSegmentEndTime: 4.0, hasMetadata: true)
        acc6.observe(text: "We need to check the logs.", firstSegmentTimestamp: 5.0, maxSegmentEndTime: 6.4, hasMetadata: true)
        XCTAssertEqual(
            acc6.combinedTranscript(),
            "We need to check the logs. Then restart the local daemon. We need to check the logs."
        )
    }

    func testAppleOnDeviceASREngineExtractSegmentTimingsNormalizesZeroPlaceholders() {
        // Empty segments yield nil timings.
        let empty = AppleOnDeviceASREngine.extractSegmentTimings([])
        XCTAssertNil(empty.firstSegmentTimestamp)
        XCTAssertNil(empty.maxSegmentEndTime)

        // All-zero placeholder timings on partial results normalize to nil.
        let placeholders = AppleOnDeviceASREngine.extractSegmentTimings([
            (timestamp: 0.0, duration: 0.0),
            (timestamp: 0.0, duration: 0.0),
            (timestamp: 0.0, duration: 0.0),
        ])
        XCTAssertNil(placeholders.firstSegmentTimestamp)
        XCTAssertNil(placeholders.maxSegmentEndTime)

        // Legitimate speech starting at t=0.0 with positive duration preserves first=0.0 and maxEnd.
        let startsAtZero = AppleOnDeviceASREngine.extractSegmentTimings([
            (timestamp: 0.0, duration: 0.4),
            (timestamp: 0.45, duration: 0.55),
        ])
        XCTAssertEqual(startsAtZero.firstSegmentTimestamp ?? -1, 0.0, accuracy: 0.0001)
        XCTAssertEqual(startsAtZero.maxSegmentEndTime ?? -1, 1.0, accuracy: 0.0001)

        // Leading zero placeholder followed by populated segment ignores the placeholder.
        let mixed = AppleOnDeviceASREngine.extractSegmentTimings([
            (timestamp: 0.0, duration: 0.0),
            (timestamp: 0.4, duration: 0.6),
            (timestamp: 1.1, duration: 0.9),
        ])
        XCTAssertEqual(mixed.firstSegmentTimestamp ?? -1, 0.4, accuracy: 0.0001)
        XCTAssertEqual(mixed.maxSegmentEndTime ?? -1, 2.0, accuracy: 0.0001)

        // Non-finite or negative timings are ignored safely.
        let invalid = AppleOnDeviceASREngine.extractSegmentTimings([
            (timestamp: .nan, duration: 0.5),
            (timestamp: .infinity, duration: 0.5),
            (timestamp: -0.2, duration: 0.5),
        ])
        XCTAssertNil(invalid.firstSegmentTimestamp)
        XCTAssertNil(invalid.maxSegmentEndTime)
    }

    // MARK: - 3. CoreMLANEASREngine Multi-Chunk Windowing Tests

    func testCoreMLANEASREngineMultiChunkWindowingInsteadOfTruncating() throws {
        // Pure windowing helper preserves every sample and never exceeds windowSize.
        let sampleRate = 16_000
        let rawSamples = (0..<(45 * sampleRate)).map { Float(sin(Double($0) * 0.07) * 0.3) }
        let windowed = CoreMLANEASREngine.chunkSamplesForFixedWindow(
            samples: rawSamples,
            sampleRateHz: sampleRate,
            windowSize: 16 * sampleRate
        )
        XCTAssertGreaterThanOrEqual(windowed.count, 3)
        XCTAssertEqual(windowed.flatMap { $0 }, rawSamples)
        for chunk in windowed {
            XCTAssertLessThanOrEqual(chunk.count, 16 * sampleRate)
        }

        // End-to-end compiled CoreML model with fixed window [1_600] fed 4_800 samples (3 windows).
        let tmpDir = makeTempDir("coreml-window")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)

        let rawModelURL = tmpDir.appendingPathComponent("windowed-asr.mlmodel")
        try makeFixedWindowTranscriptMLModelProto(windowSize: 1_600, predictedText: "chunk-ok").write(to: rawModelURL)
        let compiledTemp = try MLModel.compileModel(at: rawModelURL)
        let installedURL = tmpDir.appendingPathComponent("windowed-asr.mlmodelc", isDirectory: true)
        try FileManager.default.moveItem(at: compiledTemp, to: installedURL)

        let engine = try CoreMLANEASREngine(computeMode: .cpuAndNeuralEngine, modelURL: installedURL)
        let threeWindowsSamples = (0..<4_800).map { Float(sin(Double($0) * 0.12) * 0.45) }
        let result = try engine.transcribe(samples: threeWindowsSamples, sampleRateHz: 16_000, language: "en")
        XCTAssertEqual(result.text, "chunk-ok chunk-ok chunk-ok")
    }

    // MARK: - 4. SpeakController Recovery WAV, Pruning, and Accurate durationMs Tests

    func testRecoveryWavWrittenWith0600OnASRThrowAndVaultFailure() throws {
        let tmpRoot = makeTempDir("recovery-throw")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let clock = ManualSpeakClock(initialMs: 1_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: ThrowingASREngine(),
            clock: clock
        )

        _ = try controller.startDictation(activeTarget: "Editor")
        let samples = (0..<3_200).map { Float(sin(Double($0) * 0.1) * 0.4) }
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        clock.advance(byMs: 2_000)

        XCTAssertThrowsError(try controller.stopDictation())
        if case .error(let code, _) = controller.currentState {
            XCTAssertEqual(code, .asrFailed)
        } else {
            XCTFail("expected .error(.asrFailed), got \(controller.currentState)")
        }

        let recoveryDir = tmpRoot.appendingPathComponent("recovery", isDirectory: true)
        XCTAssertEqual(filePermissions(recoveryDir.path), 0o700)
        let wavFiles = try FileManager.default.contentsOfDirectory(atPath: recoveryDir.path).filter { $0.hasSuffix(".wav") }
        XCTAssertEqual(wavFiles.count, 1)

        let wavURL = recoveryDir.appendingPathComponent(wavFiles[0])
        XCTAssertEqual(filePermissions(wavURL.path), 0o600)
        let wavData = try Data(contentsOf: wavURL)
        XCTAssertEqual(wavData.prefix(4), Data("RIFF".utf8))
        XCTAssertEqual(wavData.subdata(in: 8..<12), Data("WAVE".utf8))
        let parsed = try WavFixtureLoader.parse(data: wavData)
        XCTAssertEqual(parsed.sampleRateHz, 16_000)
        XCTAssertEqual(parsed.samples.count, samples.count)

        // Vault write failure (simulated Keychain -34018) also writes a 0600 recovery WAV without masking the error.
        let failingVault = try SpeakVault(rootDirectory: tmpRoot, encrypt: true, keyStore: FailingKeyStore(status: -34018))
        let vaultFailController = SpeakController(
            vault: failingVault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: FixtureASREngine(transcript: "important dictation that must not be lost"),
            clock: clock
        )
        _ = try vaultFailController.startDictation(activeTarget: "Editor")
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        clock.advance(byMs: 2_500)
        XCTAssertThrowsError(try vaultFailController.stopDictation()) { err in
            guard case OwoeVaultError.keychainError(let status) = err else {
                return XCTFail("expected OwoeVaultError.keychainError(-34018), got \(err)")
            }
            XCTAssertEqual(status, -34018)
        }
        let wavFilesAfterVaultFail = try FileManager.default.contentsOfDirectory(atPath: recoveryDir.path).filter { $0.hasSuffix(".wav") }
        XCTAssertEqual(wavFilesAfterVaultFail.count, 2)
    }

    func testRecoveryWavOnSuspiciouslyShortTranscriptOn20sSpeech() throws {
        let tmpRoot = makeTempDir("recovery-short")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let clock = ManualSpeakClock(initialMs: 1_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: FixtureASREngine(transcript: "only three words"),
            clock: clock
        )

        _ = try controller.startDictation(activeTarget: "Editor")
        let twentySecondsSpeech = (0..<(20 * 16_000)).map { Float(sin(Double($0) * 0.1) * 0.35) }
        audio.feed(frame: AudioFrame(samples: twentySecondsSpeech, sampleRateHz: 16_000))
        clock.advance(byMs: 20_000)

        let record = try controller.stopDictation()
        XCTAssertEqual(record.text, "only three words.")
        XCTAssertEqual(record.durationMs, 20_000)

        let recoveryDir = tmpRoot.appendingPathComponent("recovery", isDirectory: true)
        let wavFiles = try FileManager.default.contentsOfDirectory(atPath: recoveryDir.path).filter { $0.hasSuffix(".wav") }
        XCTAssertEqual(wavFiles.count, 1)
        XCTAssertEqual(filePermissions(recoveryDir.appendingPathComponent(wavFiles[0]).path), 0o600)

        // Normal-length transcript on 20s speech should NOT trigger an extra recovery WAV.
        let normalController = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: FixtureASREngine(transcript: "one two three four five six seven eight nine ten eleven twelve"),
            clock: clock
        )
        _ = try normalController.startDictation(activeTarget: "Editor")
        audio.feed(frame: AudioFrame(samples: twentySecondsSpeech, sampleRateHz: 16_000))
        clock.advance(byMs: 20_000)
        _ = try normalController.stopDictation()
        let wavFilesAfterNormal = try FileManager.default.contentsOfDirectory(atPath: recoveryDir.path).filter { $0.hasSuffix(".wav") }
        XCTAssertEqual(wavFilesAfterNormal.count, 1)

        // Empty transcript on 20s non-silent recording DOES write a recovery WAV.
        let emptyController = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: FixtureASREngine(transcript: ""),
            clock: clock
        )
        _ = try emptyController.startDictation(activeTarget: "Editor")
        audio.feed(frame: AudioFrame(samples: twentySecondsSpeech, sampleRateHz: 16_000))
        clock.advance(byMs: 20_000)
        _ = try emptyController.stopDictation()
        let wavFilesAfterEmptySpeech = try FileManager.default.contentsOfDirectory(atPath: recoveryDir.path).filter { $0.hasSuffix(".wav") }
        XCTAssertEqual(wavFilesAfterEmptySpeech.count, 2)

        // Pure silence 20s recording with empty transcript does NOT write a recovery WAV.
        let twentySecondsSilence = [Float](repeating: 0.0, count: 20 * 16_000)
        _ = try emptyController.startDictation(activeTarget: "Editor")
        audio.feed(frame: AudioFrame(samples: twentySecondsSilence, sampleRateHz: 16_000))
        clock.advance(byMs: 20_000)
        _ = try emptyController.stopDictation()
        let wavFilesAfterSilence = try FileManager.default.contentsOfDirectory(atPath: recoveryDir.path).filter { $0.hasSuffix(".wav") }
        XCTAssertEqual(wavFilesAfterSilence.count, 2)
    }

    func testRecoveryWavPruningKeepsAtMostFiveFiles() throws {
        let tmpRoot = makeTempDir("recovery-prune")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let samples = (0..<800).map { Float(sin(Double($0) * 0.1) * 0.3) }

        var writtenURLs: [URL] = []
        for idx in 1...8 {
            let url = try vault.writeRecoveryWav(
                recordID: "dict-rec-\(idx)",
                samples: samples,
                sampleRateHz: 16_000,
                maxRetained: 5
            )
            writtenURLs.append(url)
            // Ensure monotonic mtime separation even on coarse filesystems.
            usleep(2_000)
        }

        let recoveryDir = tmpRoot.appendingPathComponent("recovery", isDirectory: true)
        let remaining = try FileManager.default.contentsOfDirectory(atPath: recoveryDir.path)
            .filter { $0.hasSuffix(".wav") }
            .sorted()
        XCTAssertEqual(remaining.count, 5)
        XCTAssertEqual(remaining, ["dict-rec-4.wav", "dict-rec-5.wav", "dict-rec-6.wav", "dict-rec-7.wav", "dict-rec-8.wav"])
        for name in remaining {
            XCTAssertEqual(filePermissions(recoveryDir.appendingPathComponent(name).path), 0o600)
        }
    }

    func testRecordingDurationExcludesSlowMockASRDelay() throws {
        let tmpRoot = makeTempDir("duration-excl-asr")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let clock = ManualSpeakClock(initialMs: 10_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()
        let slowASR = ClockAdvancingASREngine(clock: clock, delayMs: 12_000, transcript: "hello after slow asr")
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: slowASR,
            clock: clock
        )

        _ = try controller.startDictation(activeTarget: "Editor")
        let samples = (0..<1_600).map { Float(sin(Double($0) * 0.12) * 0.4) }
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        clock.advance(byMs: 5_000)

        let record = try controller.stopDictation()
        XCTAssertEqual(record.durationMs, 5_000, "durationMs must capture recording duration only, excluding 12s ASR latency")
        XCTAssertEqual(clock.nowMs(), 27_000)
    }

    // MARK: - Helpers

    private func rms(of slice: ArraySlice<Float>) -> Float {
        guard !slice.isEmpty else { return 0.0 }
        var sumSq: Float = 0.0
        for s in slice { sumSq += s * s }
        return sqrt(sumSq / Float(slice.count))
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

    private func makeFixedWindowTranscriptMLModelProto(windowSize: Int, predictedText: String) -> Data {
        func varint(_ v: UInt64) -> Data {
            var val = v
            var out = Data()
            while val >= 0x80 {
                out.append(UInt8((val & 0x7F) | 0x80))
                val >>= 7
            }
            out.append(UInt8(val))
            return out
        }
        func tag(_ field: UInt64, _ wire: UInt64) -> Data { varint((field << 3) | wire) }
        func lenDelim(_ field: UInt64, _ data: Data) -> Data { tag(field, 2) + varint(UInt64(data.count)) + data }
        func strField(_ field: UInt64, _ s: String) -> Data { lenDelim(field, Data(s.utf8)) }
        func varintField(_ field: UInt64, _ v: UInt64) -> Data { tag(field, 0) + varint(v) }
        func doubleField(_ field: UInt64, _ d: Double) -> Data {
            var bits = d.bitPattern.littleEndian
            return tag(field, 1) + Data(bytes: &bits, count: 8)
        }

        let arrayType = varintField(1, UInt64(windowSize)) + varintField(2, 65_568)
        let inputDesc = strField(1, "audio_samples") + lenDelim(3, lenDelim(5, arrayType))
        let outputDesc = strField(1, "text") + lenDelim(3, lenDelim(3, Data()))
        let modelDesc = lenDelim(1, inputDesc) + lenDelim(10, outputDesc) + strField(11, "text")

        var weightRow = Data(capacity: windowSize * 9)
        for _ in 0..<windowSize {
            weightRow.append(doubleField(1, 0.0))
        }
        let classLabels = strField(1, "silence") + strField(1, predictedText)
        let glmClassifier = lenDelim(1, weightRow) + doubleField(2, 5.0) + lenDelim(100, classLabels)

        return varintField(1, 1) + lenDelim(2, modelDesc) + lenDelim(400, glmClassifier)
    }
}

private final class ThrowingASREngine: ASREngine, @unchecked Sendable {
    let computeUnitsName = "throwingTestASR"
    func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        throw AppleASRError.timeout(15.0)
    }
}

private final class FailingKeyStore: KeyStore, @unchecked Sendable {
    let status: OSStatus
    init(status: OSStatus) { self.status = status }
    func getOrCreateMasterKey() throws -> Data { throw OwoeVaultError.keychainError(status: status) }
    func loadMasterKey() throws -> Data? { throw OwoeVaultError.keychainError(status: status) }
}

private final class ClockAdvancingASREngine: ASREngine, @unchecked Sendable {
    let computeUnitsName = "slowMockASR"
    let clock: ManualSpeakClock
    let delayMs: UInt64
    let transcript: String

    init(clock: ManualSpeakClock, delayMs: UInt64, transcript: String) {
        self.clock = clock
        self.delayMs = delayMs
        self.transcript = transcript
    }

    func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        clock.advance(byMs: delayMs)
        return TranscriptionResult(text: transcript, language: language, computeUnits: computeUnitsName, confidence: 1.0)
    }
}
