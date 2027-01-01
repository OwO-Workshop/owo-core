import AVFoundation
import Darwin
import Foundation
@testable import OwoSpeakCore
import XCTest

final class AudioMeterAndFinishLatencyTests: XCTestCase {

    // MARK: - 1. Post-endAudio() Quiescence Cutoff & Counterexample Protection

    func testAppleRecognitionWaitControllerPostEndAudioQuiescenceAndCounterexampleProtection() throws {
        // (a) Stalled isFinal after endAudio() completes promptly after quiescence and cancels the task.
        let stalledController = AppleRecognitionWaitController(quiescenceSeconds: 0.08)
        let stalledCancelCount = LockedIntCounter()
        DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + 0.02) {
            stalledController.observePartial(
                text: "finish this dictation",
                firstSegmentTimestamp: 0.1,
                maxSegmentEndTime: 1.2,
                hasMetadata: false,
                confidence: 0.92,
                isFinal: false
            )
        }
        stalledController.markEndAudio()
        let stalledStart = DispatchTime.now().uptimeNanoseconds
        let stalledOutcome = try stalledController.wait(timeout: 5.0) {
            stalledCancelCount.increment()
        }
        let stalledElapsedSec = Double(DispatchTime.now().uptimeNanoseconds - stalledStart) / 1_000_000_000.0
        XCTAssertEqual(stalledOutcome, .completed(text: "finish this dictation", confidence: 0.92, completedByQuiescence: true))
        XCTAssertEqual(stalledCancelCount.value, 1, "quiescence completion must cancel the stalled recognition task")
        XCTAssertLessThan(stalledElapsedSec, 0.50, "quiescence must complete well before the 5s hard timeout")

        // (b) Refining partial after endAudio() resets the quiescence window so newer text is never truncated.
        //     Chain partial #2 from partial #1 with a wide scheduling margin so CI jitter cannot race.
        let refiningController = AppleRecognitionWaitController(quiescenceSeconds: 0.15)
        let refiningCancelCount = LockedIntCounter()
        refiningController.markEndAudio()
        DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + 0.01) {
            refiningController.observePartial(
                text: "hello",
                firstSegmentTimestamp: 0.0,
                maxSegmentEndTime: 0.4,
                hasMetadata: false,
                confidence: 0.80,
                isFinal: false
            )
            DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + 0.04) {
                refiningController.observePartial(
                    text: "hello world refined",
                    firstSegmentTimestamp: 0.0,
                    maxSegmentEndTime: 1.1,
                    hasMetadata: true,
                    confidence: 0.95,
                    isFinal: false
                )
            }
        }
        let refiningOutcome = try refiningController.wait(timeout: 5.0) {
            refiningCancelCount.increment()
        }
        XCTAssertEqual(refiningOutcome, .completed(text: "hello world refined", confidence: 0.95, completedByQuiescence: true))
        XCTAssertEqual(refiningCancelCount.value, 1)

        // (c) Duplicate identical partials after endAudio() must NOT reset/starve quiescence.
        //     Emit duplicates through 0.40s (> 0.28s upper bound); a resetting bug would take >= 0.50s and FAIL.
        let duplicateController = AppleRecognitionWaitController(quiescenceSeconds: 0.10)
        duplicateController.markEndAudio()
        duplicateController.observePartial(
            text: "stable text",
            firstSegmentTimestamp: 0.0,
            maxSegmentEndTime: 0.8,
            hasMetadata: false,
            confidence: 0.90,
            isFinal: false
        )
        for step in 1...10 {
            DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + Double(step) * 0.04) {
                duplicateController.observePartial(
                    text: "stable text",
                    firstSegmentTimestamp: 0.0,
                    maxSegmentEndTime: 0.8,
                    hasMetadata: false,
                    confidence: 0.90,
                    isFinal: false
                )
            }
        }
        let dupStart = DispatchTime.now().uptimeNanoseconds
        let dupOutcome = try duplicateController.wait(timeout: 5.0, onCancel: {})
        let dupElapsedSec = Double(DispatchTime.now().uptimeNanoseconds - dupStart) / 1_000_000_000.0
        XCTAssertEqual(dupOutcome, .completed(text: "stable text", confidence: 0.90, completedByQuiescence: true))
        XCTAssertLessThan(dupElapsedSec, 0.28, "identical duplicate partials must not postpone quiescence")

        // (d) Counterexample half 1: non-empty partial arriving BEFORE markEndAudio() MUST NOT arm quiescence early!
        let preEndController = AppleRecognitionWaitController(quiescenceSeconds: 0.06)
        preEndController.observePartial(
            text: "early partial before eof",
            firstSegmentTimestamp: 0.0,
            maxSegmentEndTime: 0.9,
            hasMetadata: false,
            confidence: 0.88,
            isFinal: false
        )
        // Hold markEndAudio() back for 0.20s (> 3x quiescenceSeconds); if quiescence armed pre-EOF it would cut off early!
        DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + 0.20) {
            preEndController.observePartial(
                text: "early partial before eof and final words",
                firstSegmentTimestamp: 0.0,
                maxSegmentEndTime: 1.8,
                hasMetadata: true,
                confidence: 0.93,
                isFinal: false
            )
            preEndController.markEndAudio()
        }
        let preEndStart = DispatchTime.now().uptimeNanoseconds
        let preEndOutcome = try preEndController.wait(timeout: 5.0, onCancel: {})
        let preEndElapsedSec = Double(DispatchTime.now().uptimeNanoseconds - preEndStart) / 1_000_000_000.0
        XCTAssertEqual(
            preEndOutcome,
            .completed(text: "early partial before eof and final words", confidence: 0.93, completedByQuiescence: true)
        )
        XCTAssertGreaterThanOrEqual(preEndElapsedSec, 0.23, "quiescence must never fire before markEndAudio()")

        // (e) Normal isFinal == true returns immediately without waiting for quiescence and without cancelling.
        let normalController = AppleRecognitionWaitController(quiescenceSeconds: 0.65)
        let normalCancelCount = LockedIntCounter()
        normalController.markEndAudio()
        DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + 0.015) {
            normalController.observePartial(
                text: "Immediate final.",
                firstSegmentTimestamp: 0.1,
                maxSegmentEndTime: 1.0,
                hasMetadata: true,
                confidence: 0.99,
                isFinal: true
            )
        }
        let normalStart = DispatchTime.now().uptimeNanoseconds
        let normalOutcome = try normalController.wait(timeout: 5.0) {
            normalCancelCount.increment()
        }
        let normalElapsedSec = Double(DispatchTime.now().uptimeNanoseconds - normalStart) / 1_000_000_000.0
        XCTAssertEqual(normalOutcome, .completed(text: "Immediate final.", confidence: 0.99, completedByQuiescence: false))
        XCTAssertEqual(normalCancelCount.value, 0, "natural isFinal must not needlessly cancel the task")
        XCTAssertLessThan(normalElapsedSec, 0.25)

        // (f) Counterexample half 2: slow first partial arriving AFTER quiescenceSeconds keeps the full timeout budget.
        let slowFirstController = AppleRecognitionWaitController(quiescenceSeconds: 0.06)
        slowFirstController.markEndAudio()
        DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + 0.18) {
            slowFirstController.observePartial(
                text: "slow first decode",
                firstSegmentTimestamp: 0.2,
                maxSegmentEndTime: 1.5,
                hasMetadata: false,
                confidence: 0.91,
                isFinal: false
            )
        }
        let slowOutcome = try slowFirstController.wait(timeout: 3.0, onCancel: {})
        XCTAssertEqual(slowOutcome, .completed(text: "slow first decode", confidence: 0.91, completedByQuiescence: true))

        // (g) Long chunk mid-decode protection: decoding only 2.0s of a 20s chunk uses wider in-progress quiescence
        //     so a 0.14s pause (> 0.06s short quiescence) never truncates remaining speech; once caught up to 19.5s,
        //     short quiescence (0.06s) completes promptly.
        let longChunkController = AppleRecognitionWaitController(
            quiescenceSeconds: 0.06,
            chunkDurationSec: 20.0,
            inProgressQuiescenceSeconds: 0.30
        )
        longChunkController.markEndAudio()
        longChunkController.observePartial(
            text: "opening two seconds",
            firstSegmentTimestamp: 0.1,
            maxSegmentEndTime: 2.0,
            hasMetadata: false,
            confidence: 0.90,
            isFinal: false
        )
        DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + 0.14) {
            longChunkController.observePartial(
                text: "opening two seconds plus rest of twenty second chunk",
                firstSegmentTimestamp: 0.1,
                maxSegmentEndTime: 19.5,
                hasMetadata: true,
                confidence: 0.94,
                isFinal: false
            )
        }
        let longStart = DispatchTime.now().uptimeNanoseconds
        let longOutcome = try longChunkController.wait(timeout: 5.0, onCancel: {})
        let longElapsedSec = Double(DispatchTime.now().uptimeNanoseconds - longStart) / 1_000_000_000.0
        XCTAssertEqual(
            longOutcome,
            .completed(
                text: "opening two seconds plus rest of twenty second chunk",
                confidence: 0.94,
                completedByQuiescence: true
            )
        )
        XCTAssertLessThan(longElapsedSec, 0.42, "once decoded timestamp catches up near chunkDurationSec, short quiescence completes promptly")

        // (h) Error 1110 returns accumulated text cleanly; non-1110 error throws; empty hard timeout returns .timedOutEmpty.
        let noSpeechController = AppleRecognitionWaitController(quiescenceSeconds: 0.65)
        noSpeechController.observePartial(
            text: "partial before 1110",
            firstSegmentTimestamp: nil,
            maxSegmentEndTime: nil,
            hasMetadata: false,
            confidence: 0.85,
            isFinal: false
        )
        noSpeechController.observeError(code: 1110, description: "No speech detected")
        XCTAssertEqual(
            try noSpeechController.wait(timeout: 2.0, onCancel: {}),
            .completed(text: "partial before 1110", confidence: 0.85, completedByQuiescence: false)
        )

        let errorController = AppleRecognitionWaitController(quiescenceSeconds: 0.65)
        errorController.observeError(code: 203, description: "synthetic recognizer failure")
        XCTAssertThrowsError(try errorController.wait(timeout: 2.0, onCancel: {})) { err in
            XCTAssertEqual(err as? AppleASRError, .recognitionFailed("synthetic recognizer failure"))
        }

        let emptyTimeoutController = AppleRecognitionWaitController(quiescenceSeconds: 0.05)
        let timeoutCancelCount = LockedIntCounter()
        emptyTimeoutController.markEndAudio()
        let emptyOutcome = try emptyTimeoutController.wait(timeout: 0.08) {
            timeoutCancelCount.increment()
        }
        XCTAssertEqual(emptyOutcome, .timedOutEmpty(0.08))
        XCTAssertEqual(timeoutCancelCount.value, 1)
    }

    // MARK: - 2. Per-Chunk Timeout Cap (< 30 s SpeakUIActions RPC Timeout)

    func testPerChunkTimeoutSecondsStaysStrictlyBelowRPCTimeoutAndHonorsExplicitOverrides() {
        XCTAssertEqual(
            AppleOnDeviceASREngine.perChunkTimeoutSeconds(chunkSampleCount: 5 * 16_000, sampleRateHz: 16_000),
            12.0,
            accuracy: 0.01
        )
        XCTAssertEqual(
            AppleOnDeviceASREngine.perChunkTimeoutSeconds(chunkSampleCount: 12 * 16_000, sampleRateHz: 16_000),
            18.0,
            accuracy: 0.01
        )
        XCTAssertEqual(
            AppleOnDeviceASREngine.perChunkTimeoutSeconds(chunkSampleCount: 22 * 16_000, sampleRateHz: 16_000),
            24.0,
            accuracy: 0.01
        )
        XCTAssertEqual(
            AppleOnDeviceASREngine.perChunkTimeoutSeconds(chunkSampleCount: 28 * 16_000, sampleRateHz: 16_000),
            24.0,
            accuracy: 0.01
        )
        XCTAssertLessThan(
            AppleOnDeviceASREngine.perChunkTimeoutSeconds(chunkSampleCount: 60 * 16_000, sampleRateHz: 16_000),
            30.0
        )
        // Explicit caller floor > 24s is preserved when no explicit maximum cap is passed, while explicit max cap still bounds it.
        XCTAssertEqual(
            AppleOnDeviceASREngine.perChunkTimeoutSeconds(
                chunkSampleCount: 5 * 16_000,
                sampleRateHz: 16_000,
                minimumTimeoutSeconds: 35.0
            ),
            35.0,
            accuracy: 0.01
        )
        XCTAssertEqual(
            AppleOnDeviceASREngine.perChunkTimeoutSeconds(
                chunkSampleCount: 22 * 16_000,
                sampleRateHz: 16_000,
                minimumTimeoutSeconds: 12.0,
                maximumTimeoutSeconds: 20.0
            ),
            20.0,
            accuracy: 0.01
        )
        XCTAssertEqual(
            AppleOnDeviceASREngine.perChunkTimeoutSeconds(chunkSampleCount: 0, sampleRateHz: 16_000),
            12.0,
            accuracy: 0.01
        )
    }

    // MARK: - 3. Pre-ASR VAD Silence Short-Circuit & Hardened Stat-Cached Glossary

    func testAppleOnDeviceASREnginePreASRVADSilenceShortCircuitAndGlossaryCache() throws {
        let engine = AppleOnDeviceASREngine()
        let sampleRate = 16_000

        // 5 seconds of pure zeros returns empty immediately without touching SFSpeechRecognizer (even without TCC).
        let silence = [Float](repeating: 0.0, count: 5 * sampleRate)
        let startNs = DispatchTime.now().uptimeNanoseconds
        let silenceResult = try engine.transcribe(samples: silence, sampleRateHz: sampleRate, language: "en-US")
        let elapsedMs = Double(DispatchTime.now().uptimeNanoseconds - startNs) / 1_000_000.0
        XCTAssertEqual(silenceResult.text, "")
        XCTAssertEqual(silenceResult.computeUnits, engine.computeUnitsName)
        XCTAssertLessThan(elapsedMs, 50.0, "pure silence pre-ASR VAD short-circuit must return immediately")

        // Quiet room floor (~0.0014 RMS, -57 dBFS) also short-circuits cleanly.
        let roomFloor = (0..<(2 * sampleRate)).map { Float(sin(Double($0) * 0.07) * 0.002) }
        let floorResult = try engine.transcribe(samples: roomFloor, sampleRateHz: sampleRate, language: "en-US")
        XCTAssertEqual(floorResult.text, "")

        // Negative control: quiet conversational speech (0.012 RMS, matching OwoCtlAndSocketTests's meter fixture)
        // and soft speech (0.008 amp -> 0.0057 RMS) MUST NOT be short-circuited!
        let quietConversational = makeTone(durationSec: 1.0, sampleRateHz: sampleRate, amplitude: 0.017) // ~0.012 RMS
        let softSpeech = makeTone(durationSec: 1.0, sampleRateHz: sampleRate, amplitude: 0.008) // ~0.0057 RMS
        XCTAssertTrue(
            AppleOnDeviceASREngine.containsSpeechForASR(samples: quietConversational, sampleRateHz: sampleRate),
            "0.012 RMS conversational speech that animates pill bars must never be dropped by pre-ASR silence short-circuit"
        )
        XCTAssertTrue(
            AppleOnDeviceASREngine.containsSpeechForASR(samples: softSpeech, sampleRateHz: sampleRate),
            "soft speech (0.0057 RMS) must bypass pure-silence short-circuit"
        )
        XCTAssertFalse(AppleOnDeviceASREngine.containsSpeechForASR(samples: roomFloor, sampleRateHz: sampleRate))

        // Stat- & ancestor-symlink-validated glossary cache hits while unchanged and invalidates on edit, chmod, symlink swap, or evictIdle.
        let owoHome = FileManager.default.temporaryDirectory
            .appendingPathComponent("owo-glossary-cache-\(UUID().uuidString.lowercased())", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: owoHome) }
        try SafePathPolicy.ensureSecureDirectory(owoHome.path)
        let glossaryURL = SpeakGlossary.defaultGlossaryURL(environment: ["OWO_HOME": owoHome.path])

        let loadCount = LockedIntCounter()
        let cache = CachedGlossaryLoader { url in
            loadCount.increment()
            return SpeakGlossary.loadContextualStrings(from: url)
        }

        // Missing file caches default terms across repeated calls.
        XCTAssertEqual(cache.load(from: glossaryURL), SpeakGlossary.defaultTerms)
        XCTAssertEqual(cache.load(from: glossaryURL), SpeakGlossary.defaultTerms)
        XCTAssertEqual(loadCount.value, 1, "unchanged missing glossary must hit cache")

        // Creating glossary.txt invalidates immediately and caches the parsed result.
        try SpeakVault.atomicWrite0600(data: Data("QuiescenceTermA\n".utf8), to: glossaryURL)
        let v1a = cache.load(from: glossaryURL)
        let v1b = cache.load(from: glossaryURL)
        XCTAssertTrue(v1a.contains("QuiescenceTermA"))
        XCTAssertEqual(v1a, v1b)
        XCTAssertEqual(loadCount.value, 2)

        // Editing glossary.txt invalidates immediately.
        try SpeakVault.atomicWrite0600(data: Data("QuiescenceTermB\nExtraTerm\n".utf8), to: glossaryURL)
        let v2 = cache.load(from: glossaryURL)
        XCTAssertTrue(v2.contains("QuiescenceTermB"))
        XCTAssertFalse(v2.contains("QuiescenceTermA"))
        XCTAssertEqual(loadCount.value, 3)

        // Ancestor symlink swap preserving identical dir/file inodes MUST fail closed (never cache-hit!).
        let productsDir = owoHome.appendingPathComponent("products", isDirectory: true)
        let relocatedProducts = owoHome.appendingPathComponent("relocated-products", isDirectory: true)
        try FileManager.default.moveItem(at: productsDir, to: relocatedProducts)
        try FileManager.default.createSymbolicLink(at: productsDir, withDestinationURL: relocatedProducts)
        let throughAncestorSymlink = cache.load(from: glossaryURL)
        XCTAssertEqual(
            throughAncestorSymlink,
            SpeakGlossary.defaultTerms,
            "replacing an ancestor directory with a symlink (same inodes) must bypass cache and fail closed"
        )
        XCTAssertEqual(loadCount.value, 4)

        // Restore real ancestor directory; verify parent chmod 0755 and file chmod 0644 both invalidate fail-closed.
        try FileManager.default.removeItem(at: productsDir)
        try FileManager.default.moveItem(at: relocatedProducts, to: productsDir)
        XCTAssertTrue(cache.load(from: glossaryURL).contains("QuiescenceTermB"))
        XCTAssertEqual(loadCount.value, 5)

        let speakDir = productsDir.appendingPathComponent("speak", isDirectory: true)
        XCTAssertEqual(Darwin.chmod(speakDir.path, 0o755), 0)
        XCTAssertEqual(cache.load(from: glossaryURL), SpeakGlossary.defaultTerms)
        XCTAssertEqual(loadCount.value, 6)
        XCTAssertEqual(Darwin.chmod(speakDir.path, 0o700), 0)

        XCTAssertEqual(Darwin.chmod(glossaryURL.path, 0o644), 0)
        XCTAssertEqual(cache.load(from: glossaryURL), SpeakGlossary.defaultTerms)
        XCTAssertEqual(loadCount.value, 7)

        // Engine evictIdle() clears internal glossary cache cleanly.
        XCTAssertEqual(Darwin.chmod(glossaryURL.path, 0o600), 0)
        XCTAssertTrue(engine.glossaryCache.load(from: glossaryURL).contains("QuiescenceTermB"))
        engine.evictIdle()
        try FileManager.default.removeItem(at: glossaryURL)
        XCTAssertEqual(engine.glossaryCache.load(from: glossaryURL), SpeakGlossary.defaultTerms)
    }

    // MARK: - 4. Streaming Chunk Defaults & Zero Double-Chunking + Stop Flush Grace

    func testStreamingChunkDefaultsOverlapBeforeStopNeverDoubleChunkAndTightenStopFlushGrace() {
        XCTAssertEqual(StreamingSilenceChunkerConfig.defaultMinChunkDurationSec, 6.0, accuracy: 0.001)
        XCTAssertEqual(StreamingSilenceChunkerConfig.defaultMaxChunkDurationSec, 26.0, accuracy: 0.001)
        XCTAssertLessThanOrEqual(StreamingSilenceChunkerConfig.defaultMaxChunkDurationSec, 28.0)
        XCTAssertEqual(AVAudioEngineCaptureSource.defaultStopFlushGraceSeconds, 0.05, accuracy: 0.001)

        // Medium 8 s utterance (6.5 s speech + 0.6 s silence + 0.9 s tail) starts background ASR before Stop.
        let sampleRate = 16_000
        var chunker = StreamingSilenceChunker(sampleRateHz: sampleRate)
        let mediumUtterance = makeTone(durationSec: 6.5, sampleRateHz: sampleRate, amplitude: 0.35)
            + makeSilence(durationSec: 0.6, sampleRateHz: sampleRate)
            + makeTone(durationSec: 0.9, sampleRateHz: sampleRate, amplitude: 0.35)
        let emittedMedium = chunker.append(frame: AudioFrame(samples: mediumUtterance, sampleRateHz: sampleRate))
        XCTAssertEqual(emittedMedium.count, 1, "8s utterance with pause after 6.5s must emit a background chunk before Stop")
        XCTAssertEqual(emittedMedium.first?.reason, .silenceValley)
        XCTAssertEqual(emittedMedium.flatMap(\.samples) + chunker.bufferedSamples, mediumUtterance)

        // 35 s continuous speech emits hard-cap chunks that AudioChunker NEVER splits a second time (zero double-chunking).
        var continuousChunker = StreamingSilenceChunker(sampleRateHz: sampleRate)
        let continuousSpeech = makeTone(durationSec: 35.0, sampleRateHz: sampleRate, amplitude: 0.35)
        let emittedContinuous = continuousChunker.append(
            frame: AudioFrame(samples: continuousSpeech, sampleRateHz: sampleRate)
        )
        XCTAssertGreaterThanOrEqual(emittedContinuous.count, 1)
        for chunk in emittedContinuous {
            let durationSec = Double(chunk.samples.count) / Double(sampleRate)
            XCTAssertLessThanOrEqual(durationSec, 26.01)
            let secondarySplit = AudioChunker.splitAtSilenceValleys(
                samples: chunk.samples,
                sampleRateHz: Double(sampleRate)
            )
            XCTAssertEqual(
                secondarySplit.count,
                1,
                "streaming chunk (\(durationSec)s) must never be double-chunked by AudioChunker (maxChunkSec=28s)"
            )
        }
    }

    // MARK: - 5. Mid-Capture Route-Change Auto-Recovery, Sample-Rate Resampling & Bounded Retry

    func testAVAudioEngineCaptureSourceMidCaptureRouteChangeAutoRecoversResamplesAndBoundsRetries() throws {
        // (a) Mid-capture Bluetooth A2DP (48 kHz) -> HFP (16 kHz) route switch coalesces bursts, restarts the engine,
        //     resamples post-switch 16 kHz frames to the session's uniform 48 kHz rate (zero 3x pitch corruption!),
        //     preserves capturedSamples/sessionID, and resumes live onFrame callbacks.
        let driver = RouteRecoveryMockDriver(sampleRateHz: 48_000)
        let source = AVAudioEngineCaptureSource(
            driver: driver,
            stopFlushGraceSeconds: 0.01,
            idleEvictionSeconds: 60.0,
            midCaptureRecoveryDelaySeconds: 0.08,
            maxMidCaptureRecoveryAttempts: 3
        )
        let deliveredFrames = LockedFramesBox()
        try source.startCapture { frame in
            deliveredFrames.append(frame)
        }
        XCTAssertEqual(driver.startCount, 1)

        // Pre-switch: 10 ms (480 samples) of 1,000 Hz tone at 48 kHz.
        let preSwitch48k = (0..<480).map { 0.25 * Float(sin(2.0 * Double.pi * 1_000.0 * Double($0) / 48_000.0)) }
        driver.emitTap(samples: preSwitch48k, sampleRateHz: 48_000)

        // Burst of 2 config-change notifications coalesces into one restart as hardware switches to 16 kHz.
        driver.nextSampleRateHz = 16_000
        driver.simulateConfigurationChange()
        driver.simulateConfigurationChange()

        let recovered = expectation(description: "mid-capture route recovery restarted driver once")
        DispatchQueue.global().async {
            let deadline = Date().addingTimeInterval(2.0)
            while Date() < deadline {
                if driver.startCount == 2 && driver.resetCount == 1 && driver.isRunning {
                    recovered.fulfill()
                    return
                }
                Thread.sleep(forTimeInterval: 0.005)
            }
        }
        wait(for: [recovered], timeout: 2.5)

        // Post-switch: 30 ms (480 samples) of 1,000 Hz tone at 16 kHz -> must resample to 1,440 samples @ 48 kHz!
        let postSwitch16k = (0..<480).map { 0.25 * Float(sin(2.0 * Double.pi * 1_000.0 * Double($0) / 16_000.0)) }
        driver.emitTap(samples: postSwitch16k, sampleRateHz: 16_000)
        let allSamples = source.stopCapture()
        XCTAssertEqual(source.lastCapturedSampleRateHz, 48_000, "session sample rate must stay uniform after mid-capture resampling")
        XCTAssertEqual(allSamples.count, 480 + 1_440, "16 kHz post-switch audio must resample 3x to match 48 kHz session rate")
        XCTAssertEqual(Array(allSamples.prefix(480)), preSwitch48k)
        // Verify resampled 1,000 Hz tone still excites band 4 (950-1600 Hz) at 48 kHz (not shifted down to 333 Hz!).
        let resampledTail = Array(allSamples.suffix(1_440))
        let tailBands = VoiceActivityDetector.extractVisualBands8(samples: resampledTail, sampleRateHz: 48_000)
        XCTAssertGreaterThan(tailBands[4], 0.70, "resampled 1 kHz HFP audio must preserve 1 kHz pitch at 48 kHz")
        XCTAssertGreaterThan(tailBands[4], tailBands[2] + 0.40)

        let frames = deliveredFrames.snapshot()
        XCTAssertEqual(frames.count, 2, "live onFrame callbacks must resume after mid-capture route recovery")
        XCTAssertEqual(frames.map(\.sampleRateHz), [48_000, 48_000])
        XCTAssertEqual(driver.resetCount, 1, "burst route changes must coalesce into a single reset/restart")

        // (b) Healthy post-recovery audio flow (>= 5 frames) resets recovery budget for long meetings,
        //     while permanently failing hardware strictly stops at maxMidCaptureRecoveryAttempts (zero infinite spin).
        let longSessionDriver = RouteRecoveryMockDriver(sampleRateHz: 48_000)
        let longSessionSource = AVAudioEngineCaptureSource(
            driver: longSessionDriver,
            stopFlushGraceSeconds: 0.0,
            idleEvictionSeconds: 60.0,
            midCaptureRecoveryDelaySeconds: 0.01,
            maxMidCaptureRecoveryAttempts: 2
        )
        try longSessionSource.startCapture { _ in }
        for expectedStart in 2...4 {
            longSessionDriver.simulateConfigurationChange()
            let done = expectation(description: "recovery \(expectedStart)")
            DispatchQueue.global().async {
                let deadline = Date().addingTimeInterval(2.0)
                while Date() < deadline {
                    if longSessionDriver.startCount == expectedStart && longSessionDriver.isRunning {
                        done.fulfill()
                        return
                    }
                    Thread.sleep(forTimeInterval: 0.005)
                }
            }
            wait(for: [done], timeout: 2.5)
            // Deliver 5 healthy frames to reset the recovery budget.
            for _ in 0..<5 {
                longSessionDriver.emitTap(samples: [0.1, -0.1], sampleRateHz: 48_000)
            }
            Thread.sleep(forTimeInterval: 0.02)
        }
        _ = longSessionSource.stopCapture()

        let failingDriver = RouteRecoveryMockDriver(sampleRateHz: 48_000)
        let boundedSource = AVAudioEngineCaptureSource(
            driver: failingDriver,
            stopFlushGraceSeconds: 0.0,
            idleEvictionSeconds: 60.0,
            midCaptureRecoveryDelaySeconds: 0.01,
            maxMidCaptureRecoveryAttempts: 3
        )
        try boundedSource.startCapture { _ in }
        failingDriver.emitTap(samples: [0.3, -0.3], sampleRateHz: 48_000)

        failingDriver.alwaysFailStart = true
        failingDriver.simulateConfigurationChange()

        let exhausted = expectation(description: "bounded retries reached cap without spinning")
        DispatchQueue.global().async {
            let deadline = Date().addingTimeInterval(2.0)
            while Date() < deadline {
                if failingDriver.startAttemptCount == 4 { // 1 initial start + 3 bounded recovery attempts
                    exhausted.fulfill()
                    return
                }
                Thread.sleep(forTimeInterval: 0.005)
            }
        }
        wait(for: [exhausted], timeout: 2.5)

        failingDriver.simulateConfigurationChange()
        Thread.sleep(forTimeInterval: 0.05)
        XCTAssertEqual(failingDriver.startAttemptCount, 4, "recovery must stop retrying once maxMidCaptureRecoveryAttempts is hit")
        XCTAssertEqual(boundedSource.stopCapture(), [0.3, -0.3], "pre-failure capturedSamples must be preserved on stopCapture")
    }

    // MARK: - 6. Full-Buffer Peak FFT Voice Metering & Multi-Channel / Int16 / Int32 PCM Extraction

    func testExtractVisualBands8DetectsLeadingSyllableIn4800SampleBufferAndPreservesParsevalCalibration() {
        let sampleRate = 48_000
        let totalSamples = 4_800 // ~100 ms macOS AUHAL tap callback
        let syllableSamples = 1_440 // 30 ms syllable at start followed by 70 ms of silence

        // Loud 30 ms 1200 Hz syllable (band 4: 950–1600 Hz) at start of 4,800-sample callback.
        var leadingSyllable = [Float](repeating: 0.0, count: totalSamples)
        for i in 0..<syllableSamples {
            leadingSyllable[i] = 0.08 * Float(sin(2.0 * Double.pi * 1_200.0 * Double(i) / Double(sampleRate)))
        }
        let leadingBands = VoiceActivityDetector.extractVisualBands8(
            samples: leadingSyllable,
            sampleRateHz: sampleRate
        )
        XCTAssertGreaterThan(
            leadingBands[4],
            0.55,
            "30ms syllable at start of 4800-sample AUHAL buffer must not be discarded by trailing-1024 windowing; got \(leadingBands)"
        )
        XCTAssertGreaterThan(leadingBands[4], leadingBands[0] + 0.40)

        // Short 25 ms 400 Hz syllable (band 2: 320–550 Hz) in the middle of the buffer followed by silence.
        var middleSyllable = [Float](repeating: 0.0, count: totalSamples)
        for i in 1_800..<3_000 {
            middleSyllable[i] = 0.08 * Float(sin(2.0 * Double.pi * 400.0 * Double(i) / Double(sampleRate)))
        }
        let middleBands = VoiceActivityDetector.extractVisualBands8(
            samples: middleSyllable,
            sampleRateHz: sampleRate
        )
        XCTAssertGreaterThan(
            middleBands[2],
            0.55,
            "middle syllable inside 4800-sample buffer must be detected; got \(middleBands)"
        )

        // Pure 4,800-sample silence still returns exact zeros across all 8 bands.
        let silentBands = VoiceActivityDetector.extractVisualBands8(
            samples: [Float](repeating: 0.0, count: totalSamples),
            sampleRateHz: sampleRate
        )
        XCTAssertEqual(silentBands, [Float](repeating: 0.0, count: 8))

        // Two-sided Parseval calibration bounds for <= 1,024 samples AND steady-tone parity between 1,024 and 4,800 samples.
        // At 1200 Hz, amp 0.008 -> RMS 0.00566 (-44.95 dBFS) + band4 tilt (+3.43 dB) = -41.52 dB -> norm 0.402 -> ^0.75 ~= 0.505.
        let soft1024 = (0..<1_024).map { 0.008 * Float(sin(2.0 * Double.pi * 1_200.0 * Double($0) / Double(sampleRate))) }
        let soft4800 = (0..<4_800).map { 0.008 * Float(sin(2.0 * Double.pi * 1_200.0 * Double($0) / Double(sampleRate))) }
        let loud1024 = (0..<1_024).map { 0.20 * Float(sin(2.0 * Double.pi * 1_200.0 * Double($0) / Double(sampleRate))) }
        let softVal1024 = VoiceActivityDetector.extractVisualBands8(samples: soft1024, sampleRateHz: sampleRate)[4]
        let softVal4800 = VoiceActivityDetector.extractVisualBands8(samples: soft4800, sampleRateHz: sampleRate)[4]
        let loudVal = VoiceActivityDetector.extractVisualBands8(samples: loud1024, sampleRateHz: sampleRate)[4]
        XCTAssertEqual(softVal1024, 0.505, accuracy: 0.04, "Parseval dB calibration must match exact expected level")
        XCTAssertEqual(softVal4800, softVal1024, accuracy: 0.03, "overlapping 4800-sample windows must not inflate steady-tone level")
        XCTAssertGreaterThan(loudVal, softVal1024 + 0.30)
        XCTAssertLessThanOrEqual(loudVal, 1.0)
    }

    func testExtractMonoSamplesSupportsMultiChannelACSelectionAndInt16Int32Fallbacks() throws {
        // 1. Float32 non-interleaved 2-channel: dead ch0 with 0.02 DC offset vs active ch1 with 0.012 RMS speech -> picks AC ch1!
        let f32NonInterleavedFmt = try XCTUnwrap(AVAudioFormat(
            commonFormat: .pcmFormatFloat32,
            sampleRate: 48_000,
            channels: 2,
            interleaved: false
        ))
        let f32NonInterleavedBuf = try XCTUnwrap(AVAudioPCMBuffer(pcmFormat: f32NonInterleavedFmt, frameCapacity: 64))
        f32NonInterleavedBuf.frameLength = 64
        let f32Ch0 = try XCTUnwrap(f32NonInterleavedBuf.floatChannelData?[0])
        let f32Ch1 = try XCTUnwrap(f32NonInterleavedBuf.floatChannelData?[1])
        var expectedACSpeech: [Float] = []
        for i in 0..<64 {
            f32Ch0[i] = 0.02 // dead analog preamp DC offset (raw RMS 0.02 > 0.012, AC variance 0.0)
            let s = 0.017 * Float(sin(2.0 * Double.pi * 1_000.0 * Double(i) / 48_000.0)) // ~0.012 RMS speech
            f32Ch1[i] = s
            expectedACSpeech.append(s)
        }
        XCTAssertEqual(
            AVAudioEngineCaptureSource.extractMonoSamples(from: f32NonInterleavedBuf),
            expectedACSpeech,
            "AC variance selection must prefer live 0.012 RMS vocal channel over a dead 0.02 DC-offset channel"
        )

        // 2. Float32 interleaved 2-channel: silent ch0, active ch1 -> picks ch1 verbatim.
        let expectedF32: [Float] = [0.1, -0.2, 0.3, -0.4]
        let f32InterleavedFmt = try XCTUnwrap(AVAudioFormat(
            commonFormat: .pcmFormatFloat32,
            sampleRate: 48_000,
            channels: 2,
            interleaved: true
        ))
        let f32InterleavedBuf = try XCTUnwrap(AVAudioPCMBuffer(pcmFormat: f32InterleavedFmt, frameCapacity: 4))
        f32InterleavedBuf.frameLength = 4
        let f32Raw = try XCTUnwrap(f32InterleavedBuf.floatChannelData?[0])
        for i in 0..<4 {
            f32Raw[i * 2] = 0.0
            f32Raw[i * 2 + 1] = expectedF32[i]
        }
        XCTAssertEqual(AVAudioEngineCaptureSource.extractMonoSamples(from: f32InterleavedBuf), expectedF32)

        // 3. Int16 non-interleaved 2-channel: silent ch0, active ch1 -> converts cleanly to Float32 [-1, 1].
        let i16Fmt = try XCTUnwrap(AVAudioFormat(
            commonFormat: .pcmFormatInt16,
            sampleRate: 16_000,
            channels: 2,
            interleaved: false
        ))
        let i16Buf = try XCTUnwrap(AVAudioPCMBuffer(pcmFormat: i16Fmt, frameCapacity: 4))
        i16Buf.frameLength = 4
        let i16Ch0 = try XCTUnwrap(i16Buf.int16ChannelData?[0])
        let i16Ch1 = try XCTUnwrap(i16Buf.int16ChannelData?[1])
        let rawI16: [Int16] = [16_384, -16_384, 8_192, Int16.min]
        for i in 0..<4 {
            i16Ch0[i] = 0
            i16Ch1[i] = rawI16[i]
        }
        let extractedI16 = AVAudioEngineCaptureSource.extractMonoSamples(from: i16Buf)
        XCTAssertEqual(extractedI16.count, 4)
        XCTAssertEqual(extractedI16[0], 0.5, accuracy: 1e-4)
        XCTAssertEqual(extractedI16[1], -0.5, accuracy: 1e-4)
        XCTAssertEqual(extractedI16[2], 0.25, accuracy: 1e-4)
        XCTAssertEqual(extractedI16[3], -1.0, accuracy: 1e-4)

        // 4. Int32 interleaved 2-channel: silent ch0, active ch1 -> converts cleanly to Float32 [-1, 1].
        let i32Fmt = try XCTUnwrap(AVAudioFormat(
            commonFormat: .pcmFormatInt32,
            sampleRate: 48_000,
            channels: 2,
            interleaved: true
        ))
        let i32Buf = try XCTUnwrap(AVAudioPCMBuffer(pcmFormat: i32Fmt, frameCapacity: 3))
        i32Buf.frameLength = 3
        let i32Raw = try XCTUnwrap(i32Buf.int32ChannelData?[0])
        let rawI32: [Int32] = [1_073_741_824, -1_073_741_824, Int32.min]
        for i in 0..<3 {
            i32Raw[i * 2] = 0
            i32Raw[i * 2 + 1] = rawI32[i]
        }
        let extractedI32 = AVAudioEngineCaptureSource.extractMonoSamples(from: i32Buf)
        XCTAssertEqual(extractedI32.count, 3)
        XCTAssertEqual(extractedI32[0], 0.5, accuracy: 1e-4)
        XCTAssertEqual(extractedI32[1], -0.5, accuracy: 1e-4)
        XCTAssertEqual(extractedI32[2], -1.0, accuracy: 1e-4)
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
}

private final class LockedIntCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0
    var value: Int { lock.withLock { count } }
    func increment() { lock.withLock { count += 1 } }
}

private final class LockedFramesBox: @unchecked Sendable {
    private let lock = NSLock()
    private var frames: [AudioFrame] = []
    var count: Int { lock.withLock { frames.count } }
    func append(_ frame: AudioFrame) { lock.withLock { frames.append(frame) } }
    func snapshot() -> [AudioFrame] { lock.withLock { frames } }
}

private final class RouteRecoveryMockDriver: AudioCaptureEngineDriver, @unchecked Sendable {
    private let lock = NSLock()
    private var _nextSampleRateHz: Int
    private var _alwaysFailStart = false
    private var running = false
    private var activeTap: (@Sendable ([Float], Int) -> Void)?
    private var onConfigChange: (@Sendable () -> Void)?
    private var _startCount = 0
    private var _startAttemptCount = 0
    private var _resetCount = 0

    init(sampleRateHz: Int) {
        self._nextSampleRateHz = sampleRateHz
    }

    var nextSampleRateHz: Int {
        get { lock.withLock { _nextSampleRateHz } }
        set { lock.withLock { _nextSampleRateHz = newValue } }
    }

    var alwaysFailStart: Bool {
        get { lock.withLock { _alwaysFailStart } }
        set { lock.withLock { _alwaysFailStart = newValue } }
    }

    var startCount: Int { lock.withLock { _startCount } }
    var startAttemptCount: Int { lock.withLock { _startAttemptCount } }
    var resetCount: Int { lock.withLock { _resetCount } }
    var isRunning: Bool { lock.withLock { running } }

    func setConfigurationChangeHandler(_ handler: @escaping @Sendable () -> Void) {
        lock.withLock { onConfigChange = handler }
    }

    func prepare() throws -> Int {
        lock.withLock { _nextSampleRateHz }
    }

    func start(onBuffer: @escaping @Sendable ([Float], Int) -> Void) throws -> Int {
        try lock.withLock {
            _startAttemptCount += 1
            if _alwaysFailStart {
                throw AudioCaptureError.noInputDevice
            }
            running = true
            activeTap = onBuffer
            _startCount += 1
            return _nextSampleRateHz
        }
    }

    func stopAndKeepWarm() {
        lock.withLock {
            running = false
            activeTap = nil
        }
    }

    func reset() {
        lock.withLock {
            running = false
            activeTap = nil
            _resetCount += 1
        }
    }

    func emitTap(samples: [Float], sampleRateHz: Int) {
        let tap = lock.withLock { activeTap }
        tap?(samples, sampleRateHz)
    }

    func simulateConfigurationChange() {
        let cb = lock.withLock { onConfigChange }
        cb?()
    }
}
