import AVFoundation
import Foundation
@testable import OwoSpeakCore
import XCTest

final class AudioWarmupAndBufferPaddingTests: XCTestCase {

    // MARK: - 1. Leading & Trailing Silence Padding Around ASR Chunks

    func testAppleOnDeviceASREnginePadChunkWithSilenceDefaultsAndEdgeCases() {
        XCTAssertEqual(AppleOnDeviceASREngine.defaultLeadingSilenceSeconds, 0.10, accuracy: 0.0001)
        XCTAssertEqual(AppleOnDeviceASREngine.defaultTrailingSilenceSeconds, 0.25, accuracy: 0.0001)

        // 16 kHz: 100 ms leading = 1_600 zeros, 250 ms trailing = 4_000 zeros.
        let payload16k: [Float] = [0.25, -0.5, 0.75, -0.125]
        let padded16k = AppleOnDeviceASREngine.padChunkWithSilence(samples: payload16k, sampleRateHz: 16_000)
        XCTAssertEqual(padded16k.count, 1_600 + payload16k.count + 4_000)
        XCTAssertTrue(padded16k.prefix(1_600).allSatisfy { $0 == 0.0 })
        XCTAssertEqual(Array(padded16k[1_600..<(1_600 + payload16k.count)]), payload16k)
        XCTAssertTrue(padded16k.suffix(4_000).allSatisfy { $0 == 0.0 })

        // 48 kHz: 100 ms leading = 4_800 zeros, 250 ms trailing = 12_000 zeros.
        let payload48k: [Float] = [0.4, -0.4, 0.2]
        let padded48k = AppleOnDeviceASREngine.padChunkWithSilence(samples: payload48k, sampleRateHz: 48_000)
        XCTAssertEqual(padded48k.count, 4_800 + payload48k.count + 12_000)
        XCTAssertTrue(padded48k.prefix(4_800).allSatisfy { $0 == 0.0 })
        XCTAssertEqual(Array(padded48k[4_800..<(4_800 + payload48k.count)]), payload48k)
        XCTAssertTrue(padded48k.suffix(12_000).allSatisfy { $0 == 0.0 })

        // Edge cases: empty samples, non-positive sample rate, and invalid/non-positive durations fail safely.
        XCTAssertTrue(AppleOnDeviceASREngine.padChunkWithSilence(samples: [], sampleRateHz: 16_000).isEmpty)
        XCTAssertEqual(AppleOnDeviceASREngine.padChunkWithSilence(samples: payload16k, sampleRateHz: 0), payload16k)
        XCTAssertEqual(AppleOnDeviceASREngine.padChunkWithSilence(samples: payload16k, sampleRateHz: -16_000), payload16k)
        XCTAssertEqual(
            AppleOnDeviceASREngine.padChunkWithSilence(
                samples: payload16k,
                sampleRateHz: 16_000,
                leadingSilenceSeconds: -1.0,
                trailingSilenceSeconds: .nan
            ),
            payload16k
        )
        XCTAssertEqual(
            AppleOnDeviceASREngine.padChunkWithSilence(
                samples: payload16k,
                sampleRateHz: 16_000,
                leadingSilenceSeconds: .infinity,
                trailingSilenceSeconds: 0.0
            ),
            payload16k
        )

        // Huge finite durations clamp cleanly to maxSilencePaddingSeconds (zero Double->Int overflow trap).
        let clampedHuge = AppleOnDeviceASREngine.padChunkWithSilence(
            samples: payload16k,
            sampleRateHz: 16_000,
            leadingSilenceSeconds: 1e300,
            trailingSilenceSeconds: Double.greatestFiniteMagnitude
        )
        let maxPadSamples = Int((16_000.0 * AppleOnDeviceASREngine.maxSilencePaddingSeconds).rounded())
        XCTAssertEqual(clampedHuge.count, maxPadSamples + payload16k.count + maxPadSamples)
    }

    func testAppleOnDeviceASREngineStreamPaddedChunkBuffersPreservesLeadingPayloadTrailing() throws {
        let sampleRate = 16_000
        let sliceFrames = 1_000
        let payload = (0..<640).map { Float(sin(Double($0) * 0.13) * 0.4) }

        var emittedBuffers: [AVAudioPCMBuffer] = []
        try AppleOnDeviceASREngine.streamPaddedChunkBuffers(
            chunk: payload,
            sampleRateHz: sampleRate,
            sliceFrames: sliceFrames
        ) { buffer in
            emittedBuffers.append(buffer)
        }

        // Expected total: 1_600 leading + 640 payload + 4_000 trailing = 6_240 samples -> 7 buffers of <= 1_000 frames.
        XCTAssertEqual(emittedBuffers.count, 7)
        var flattened: [Float] = []
        for buf in emittedBuffers {
            XCTAssertLessThanOrEqual(Int(buf.frameLength), sliceFrames)
            XCTAssertEqual(Int(buf.format.sampleRate), sampleRate)
            XCTAssertEqual(buf.format.channelCount, 1)
            let ptr = try XCTUnwrap(buf.floatChannelData?[0])
            flattened.append(contentsOf: UnsafeBufferPointer(start: ptr, count: Int(buf.frameLength)))
        }

        XCTAssertEqual(flattened.count, 1_600 + payload.count + 4_000)
        XCTAssertTrue(flattened.prefix(1_600).allSatisfy { $0 == 0.0 })
        for idx in 0..<payload.count {
            XCTAssertEqual(flattened[1_600 + idx], payload[idx], accuracy: 1e-6)
        }
        XCTAssertTrue(flattened.suffix(4_000).allSatisfy { $0 == 0.0 })
    }

    // MARK: - 2. AVAudioEngineCaptureSource Pre-Warm, Reuse, & Flush (Zero OS Mic TCC)

    func testAVAudioEngineCaptureSourcePrewarmReusesWarmEngineAndResetsLazilyOnConfigChange() throws {
        let driver = MockAudioCaptureEngineDriver(sampleRateHz: 48_000)
        // Disable mid-capture auto-recovery here to test deterministic stop-time reset; mid-capture recovery is tested in AudioMeterAndFinishLatencyTests.
        let source = AVAudioEngineCaptureSource(
            driver: driver,
            stopFlushGraceSeconds: 0.01,
            maxMidCaptureRecoveryAttempts: 0
        )

        // Action-time TCC invariant: init() must NOT touch hardware or prepare an engine.
        XCTAssertEqual(driver.prepareCount, 0)
        XCTAssertEqual(driver.startCount, 0)
        XCTAssertEqual(source.lastCapturedSampleRateHz, 16_000)

        // Explicit prewarm() prepares once and caches sample rate; repeated prewarm() is idempotent in AVAudioEngineCaptureSource.
        source.prewarm()
        source.prewarm()
        XCTAssertEqual(driver.prepareCount, 1)
        XCTAssertEqual(source.lastCapturedSampleRateHz, 48_000)

        // First capture reuses the prepared engine without resetting it.
        try source.startCapture { _ in }
        XCTAssertEqual(driver.startCount, 1)
        XCTAssertEqual(driver.resetCount, 0)
        driver.emitTap(samples: [0.1, 0.2, 0.3], sampleRateHz: 48_000)
        XCTAssertEqual(source.stopCapture(), [0.1, 0.2, 0.3])
        XCTAssertEqual(driver.stopAndKeepWarmCount, 1)
        XCTAssertEqual(driver.resetCount, 0)

        // Second capture reuses the warm engine kept prepared after stopCapture().
        try source.startCapture { _ in }
        XCTAssertEqual(driver.startCount, 2)
        XCTAssertEqual(driver.resetCount, 0)
        driver.emitTap(samples: [0.4, 0.5], sampleRateHz: 48_000)
        XCTAssertEqual(source.stopCapture(), [0.4, 0.5])
        XCTAssertEqual(driver.stopAndKeepWarmCount, 2)

        // Config change while idle marks lazily (never tears down AVAudioEngine on the notification thread);
        // next prewarm() resets and re-prepares cleanly.
        driver.simulateConfigurationChange()
        XCTAssertEqual(driver.resetCount, 0, "notification handler must not synchronously reset AVAudioEngine")
        source.prewarm()
        XCTAssertEqual(driver.resetCount, 1)
        XCTAssertEqual(driver.prepareCount, 2)

        // Config change while capturing triggers reset() on stopCapture() instead of stopAndKeepWarm().
        try source.startCapture { _ in }
        driver.simulateConfigurationChange()
        _ = source.stopCapture()
        XCTAssertEqual(driver.resetCount, 2)
        XCTAssertEqual(driver.stopAndKeepWarmCount, 2)
    }

    func testAVAudioEngineCaptureSourceStopCaptureFlushesInFlightTapBuffersAndFencesStaleSessions() throws {
        let driver = MockAudioCaptureEngineDriver(sampleRateHz: 16_000)
        let source = AVAudioEngineCaptureSource(driver: driver, stopFlushGraceSeconds: 0.15)

        let deliveredFrames = LockedFrameCounter()
        try source.startCapture { frame in
            deliveredFrames.increment(samplesCount: frame.samples.count)
        }

        // Initial speech samples arrive before stopCapture().
        driver.emitTap(samples: [0.1, 0.2, 0.3], sampleRateHz: 16_000)

        // Simulate an in-flight CoreAudio tap buffer arriving ~15 ms after stopCapture() begins,
        // while the tap is still active inside the bounded trailing flush window.
        DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + 0.015) {
            driver.emitTap(samples: [0.4, 0.5, 0.6], sampleRateHz: 16_000)
        }

        let captured = source.stopCapture()
        XCTAssertEqual(captured, [0.1, 0.2, 0.3, 0.4, 0.5, 0.6], "in-flight trailing tap buffer must be flushed before stopCapture returns")
        XCTAssertEqual(deliveredFrames.totalSamples, 6)
        XCTAssertEqual(driver.stopAndKeepWarmCount, 1)

        // Stale tap emission after stopCapture() must NOT leak into the next session.
        driver.emitStaleTapIfCaptured(samples: [0.99, 0.99], sampleRateHz: 16_000)
        try source.startCapture { _ in }
        driver.emitTap(samples: [0.7], sampleRateHz: 16_000)
        XCTAssertEqual(source.stopCapture(), [0.7])
    }

    func testAVAudioEngineCaptureSourceDiscardCaptureSkipsFlushGraceDelay() throws {
        let driver = MockAudioCaptureEngineDriver(sampleRateHz: 16_000)
        // Use a large flush grace window to prove discardCapture() does NOT sleep for it.
        let source = AVAudioEngineCaptureSource(driver: driver, stopFlushGraceSeconds: 1.50)

        try source.startCapture { _ in }
        driver.emitTap(samples: [0.25, -0.25], sampleRateHz: 16_000)

        let startNs = DispatchTime.now().uptimeNanoseconds
        source.discardCapture()
        let elapsedMs = Double(DispatchTime.now().uptimeNanoseconds - startNs) / 1_000_000.0

        XCTAssertLessThan(elapsedMs, 500.0, "discardCapture() must not block on the trailing flush grace window")
        XCTAssertFalse(driver.isRunning)

        // Next session starts clean with zero leftover discarded samples.
        try source.startCapture { _ in }
        driver.emitTap(samples: [0.8], sampleRateHz: 16_000)
        XCTAssertEqual(source.stopCapture(), [0.8])
    }

    func testAVAudioEngineCaptureSourceEvictIdleResetsWhenIdleSkipsWhileCapturingAndColdReloads() throws {
        let driver = MockAudioCaptureEngineDriver(sampleRateHz: 48_000)
        let source = AVAudioEngineCaptureSource(
            driver: driver,
            stopFlushGraceSeconds: 0.0,
            idleEvictionSeconds: 60.0
        )

        // Fresh cold source: evictIdle() is a safe no-op.
        XCTAssertFalse(source.isWarm)
        source.evictIdle()
        XCTAssertEqual(driver.resetCount, 0)

        // Active capture: evictIdle() must NOT interrupt or reset the live engine.
        try source.startCapture { _ in }
        XCTAssertTrue(source.isWarm)
        source.evictIdle()
        XCTAssertEqual(driver.resetCount, 0, "evictIdle() must not reset while actively capturing")
        driver.emitTap(samples: [0.1, 0.2], sampleRateHz: 48_000)
        XCTAssertEqual(source.stopCapture(), [0.1, 0.2])
        XCTAssertTrue(source.isWarm, "engine stays warm immediately after stopCapture")
        XCTAssertEqual(driver.stopAndKeepWarmCount, 1)

        // Idle eviction calls driver.reset() once and becomes idempotent.
        source.evictIdle()
        XCTAssertFalse(source.isWarm)
        XCTAssertEqual(driver.resetCount, 1)
        source.evictIdle()
        XCTAssertEqual(driver.resetCount, 1, "repeated evictIdle() when already cold must be a no-op")

        // Cold reload on demand succeeds cleanly on next dictation.
        try source.startCapture { _ in }
        XCTAssertTrue(source.isWarm)
        XCTAssertEqual(driver.startCount, 2)
        driver.emitTap(samples: [0.5, -0.5], sampleRateHz: 48_000)
        XCTAssertEqual(source.stopCapture(), [0.5, -0.5])

        // Failed startCapture on a warm engine resets cleanly so no un-timed warm engine lingers.
        driver.failNextStart = true
        XCTAssertThrowsError(try source.startCapture { _ in })
        XCTAssertFalse(source.isWarm)
        XCTAssertEqual(driver.resetCount, 2)
    }

    func testAVAudioEngineCaptureSourceAutoEvictsAfterIdleTimeoutAndCancelsOnRestart() throws {
        let driver = MockAudioCaptureEngineDriver(sampleRateHz: 16_000)
        let source = AVAudioEngineCaptureSource(
            driver: driver,
            stopFlushGraceSeconds: 0.0,
            idleEvictionSeconds: 0.08
        )

        // Start and stop -> engine stays warm, then auto-evicts after 80ms idle.
        try source.startCapture { _ in }
        _ = source.stopCapture()
        XCTAssertTrue(source.isWarm)
        XCTAssertEqual(driver.resetCount, 0)

        let evicted = expectation(description: "AVAudioEngineCaptureSource auto-evicted after idle timeout")
        DispatchQueue.global().async {
            let deadline = Date().addingTimeInterval(2.0)
            while Date() < deadline {
                if driver.resetCount == 1 && !source.isWarm {
                    evicted.fulfill()
                    return
                }
                Thread.sleep(forTimeInterval: 0.01)
            }
        }
        wait(for: [evicted], timeout: 2.5)
        XCTAssertEqual(driver.resetCount, 1)
        XCTAssertFalse(source.isWarm)

        // Restarting capture before idle timeout cancels pending eviction and keeps session uninterrupted.
        try source.startCapture { _ in }
        _ = source.stopCapture()
        Thread.sleep(forTimeInterval: 0.02)
        try source.startCapture { _ in }
        Thread.sleep(forTimeInterval: 0.14)
        XCTAssertEqual(driver.resetCount, 1, "active capture must cancel pending idle eviction timer")
        driver.emitTap(samples: [0.3], sampleRateHz: 16_000)
        XCTAssertEqual(source.stopCapture(), [0.3])
    }

    func testMemoryPressureMonitorEvictsIdleControllerResourcesAndSkipsWhileListening() throws {
        let tmpRoot = makeTempDir("mem-pressure-evict")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let clock = ManualSpeakClock(initialMs: 1_000)
        let broker = RendezvousOverlayBroker()
        let coordinator = HardMuteCoordinator(broker: broker, clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let driver = MockAudioCaptureEngineDriver(sampleRateHz: 16_000)
        let audio = AVAudioEngineCaptureSource(driver: driver, stopFlushGraceSeconds: 0.0, idleEvictionSeconds: 60.0)
        let spyASR = EvictTrackingASREngine()
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: spyASR,
            clock: clock
        )

        let monitor = SpeakMemoryPressureMonitor {
            _ = controller.evictIdleResources()
        }
        defer { monitor.stop() }

        // While actively listening, memory pressure must NOT evict audio or ASR.
        _ = try controller.startDictation(activeTarget: "Editor")
        monitor.simulatePressureEvent()
        XCTAssertEqual(driver.resetCount, 0)
        XCTAssertEqual(spyASR.evictCount, 0)

        // Finish dictation (audio stays warm, controller enters .done -> idle-evictable).
        driver.emitTap(samples: [0.25, -0.25, 0.25, -0.25], sampleRateHz: 16_000)
        _ = try controller.stopDictation()
        XCTAssertTrue(audio.isWarm)

        // Memory pressure now evicts both CoreAudio and ASR cleanly.
        monitor.simulatePressureEvent()
        XCTAssertEqual(driver.resetCount, 1)
        XCTAssertFalse(audio.isWarm)
        XCTAssertEqual(spyASR.evictCount, 1)

        // While a meeting is active, memory pressure must NOT evict.
        _ = try controller.startMeeting(title: "Sync")
        monitor.simulatePressureEvent()
        XCTAssertEqual(driver.resetCount, 1)
        XCTAssertEqual(spyASR.evictCount, 1)
        driver.emitTap(samples: [0.25, -0.25], sampleRateHz: 16_000)
        _ = try controller.stopMeeting()

        // After stop(), simulated pressure events no-op.
        monitor.stop()
        monitor.simulatePressureEvent()
        XCTAssertEqual(spyASR.evictCount, 1)
    }

    // MARK: - 3. SpeakController Overlapped Startup & Fail-Closed Rollback

    func testSpeakControllerOverlapsHardMuteOnCallerThreadWithCaptureStartupAndPreservesLeadingAudio() throws {
        let tmpRoot = makeTempDir("overlap-startup")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let clock = ManualSpeakClock(initialMs: 1_000)
        let callerThreadID = ObjectIdentifier(Thread.current)

        // Deterministic two-way rendezvous barrier: both acquireOverlayLease (on caller thread, preserving
        // SpeakPublishQueue serve-thread semantics) and startCapture (on startupQueue) must
        // enter concurrently to cross-signal each other (serial execution would time out and fail).
        let hardMuteEntered = DispatchSemaphore(value: 0)
        let captureEntered = DispatchSemaphore(value: 0)
        let broker = RendezvousOverlayBroker(
            onAcquire: {
                let ranOnCallerThread = (ObjectIdentifier(Thread.current) == callerThreadID)
                hardMuteEntered.signal()
                let overlapped = (captureEntered.wait(timeout: .now() + 2.0) == .success)
                return (overlapped, ranOnCallerThread)
            }
        )
        let coordinator = HardMuteCoordinator(broker: broker, clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = RendezvousRecordingAudioCaptureSource(
            leadingSamplesOnStart: [0.3, -0.3, 0.35, -0.35],
            sampleRateHz: 48_000,
            onStart: {
                captureEntered.signal()
                return hardMuteEntered.wait(timeout: .now() + 2.0) == .success
            }
        )
        let spyASR = RecordingSamplesASREngine()
        let states = LockedStateList()
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: spyASR,
            clock: clock
        )
        controller.onStateChange = { states.append($0) }

        let lease = try controller.startDictation(activeTarget: "Editor")

        XCTAssertEqual(lease.tier, 3)
        XCTAssertTrue(coordinator.snapshot.isMuted)
        XCTAssertTrue(audio.isCapturing)
        XCTAssertTrue(broker.didRunOnCallerThread, "hardMute.enterListening must stay on caller/serveThread to preserve SpeakPublishQueue direct dispatch")
        XCTAssertTrue(broker.didOverlapWithCapture, "hardMute.enterListening and audioSource.startCapture must overlap concurrently")
        XCTAssertTrue(audio.didOverlapWithHardMute, "audioSource.startCapture and hardMute.enterListening must overlap concurrently")
        XCTAssertEqual(states.items.count, 1)
        XCTAssertTrue(states.items[0].isListening)

        audio.appendSamples([0.4, -0.4])
        let rec = try controller.stopDictation()
        XCTAssertEqual(rec.text, "captured")
        // Leading samples emitted during overlap + subsequent samples must all reach ASR with the 48 kHz rate.
        XCTAssertEqual(spyASR.capturedSamples, [0.3, -0.3, 0.35, -0.35, 0.4, -0.4])
        XCTAssertEqual(spyASR.capturedSampleRateHz, 48_000)
    }

    func testSpeakControllerOverlappedStartupFailsClosedOnHardMuteOrCaptureFailure() throws {
        let tmpRoot = makeTempDir("overlap-failclosed")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let clock = ManualSpeakClock(initialMs: 1_000)
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())

        // 1. hardMute.enterListening fails after audioSource.startCapture succeeded -> discardCapture() rolls back mic immediately.
        let failingBroker = RendezvousOverlayBroker(failMuxMute: true)
        let coordinator1 = HardMuteCoordinator(broker: failingBroker, clock: clock, config: try OverlayLeaseConfig())
        let audio1 = RendezvousRecordingAudioCaptureSource(
            leadingSamplesOnStart: [0.5, 0.5],
            sampleRateHz: 16_000
        )
        let controller1 = SpeakController(
            vault: vault,
            hardMute: coordinator1,
            audioSource: audio1,
            asrEngine: RecordingSamplesASREngine(),
            clock: clock
        )

        XCTAssertThrowsError(try controller1.startDictation(activeTarget: "Editor"))
        XCTAssertFalse(audio1.isCapturing, "audio capture must be stopped/discarded when hardMute fails")
        XCTAssertEqual(audio1.discardCount, 1, "rollback must use discardCapture() to stop without flush delay")
        XCTAssertFalse(coordinator1.snapshot.isMuted)
        XCTAssertNil(failingBroker.activeLeaseID)
        XCTAssertNil(controller1.currentMeeting)
        if case .error(let code, _) = controller1.currentState {
            XCTAssertEqual(code, .hardMuteUnavailable)
        } else {
            XCTFail("expected .hardMuteUnavailable, got \(controller1.currentState)")
        }

        // 2. audioSource.startCapture fails after hardMute.enterListening succeeded -> hardMute rolls back lease & mute.
        let okBroker = RendezvousOverlayBroker(failMuxMute: false)
        let coordinator2 = HardMuteCoordinator(broker: okBroker, clock: clock, config: try OverlayLeaseConfig())
        let failingAudio = RendezvousRecordingAudioCaptureSource(
            leadingSamplesOnStart: [],
            sampleRateHz: 16_000,
            failStart: true
        )
        let controller2 = SpeakController(
            vault: vault,
            hardMute: coordinator2,
            audioSource: failingAudio,
            asrEngine: RecordingSamplesASREngine(),
            clock: clock
        )

        XCTAssertThrowsError(try controller2.startMeeting(title: "Sync"))
        XCTAssertFalse(failingAudio.isCapturing)
        XCTAssertFalse(coordinator2.snapshot.isMuted, "hardMute lease and mute must roll back when capture fails")
        XCTAssertNil(okBroker.activeLeaseID)
        XCTAssertNil(controller2.currentMeeting, "failed startMeeting must never leave activeMeeting set")
        if case .error(let code, _) = controller2.currentState {
            XCTAssertEqual(code, .audioCaptureFailed)
        } else {
            XCTFail("expected .audioCaptureFailed, got \(controller2.currentState)")
        }
    }

    // MARK: - Helpers

    private func makeTempDir(_ prefix: String) -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("\(prefix)-\(UUID().uuidString)", isDirectory: true)
    }
}

private final class MockAudioCaptureEngineDriver: AudioCaptureEngineDriver, @unchecked Sendable {
    private let lock = NSLock()
    private let sampleRateHz: Int
    private var running = false
    private var activeTap: (@Sendable ([Float], Int) -> Void)?
    private var lastCapturedTap: (@Sendable ([Float], Int) -> Void)?
    private var onConfigChange: (@Sendable () -> Void)?
    private var _prepareCount = 0
    private var _startCount = 0
    private var _stopAndKeepWarmCount = 0
    private var _resetCount = 0
    private var _failNextStart = false

    init(sampleRateHz: Int) {
        self.sampleRateHz = sampleRateHz
    }

    var failNextStart: Bool {
        get { lock.withLock { _failNextStart } }
        set { lock.withLock { _failNextStart = newValue } }
    }

    var prepareCount: Int { lock.withLock { _prepareCount } }
    var startCount: Int { lock.withLock { _startCount } }
    var stopAndKeepWarmCount: Int { lock.withLock { _stopAndKeepWarmCount } }
    var resetCount: Int { lock.withLock { _resetCount } }
    var isRunning: Bool { lock.withLock { running } }

    func setConfigurationChangeHandler(_ handler: @escaping @Sendable () -> Void) {
        lock.withLock { onConfigChange = handler }
    }

    func prepare() throws -> Int {
        lock.withLock {
            _prepareCount += 1
            return sampleRateHz
        }
    }

    func start(onBuffer: @escaping @Sendable ([Float], Int) -> Void) throws -> Int {
        try lock.withLock {
            if _failNextStart {
                _failNextStart = false
                throw AudioCaptureError.noInputDevice
            }
            running = true
            activeTap = onBuffer
            lastCapturedTap = onBuffer
            _startCount += 1
            return sampleRateHz
        }
    }

    func stopAndKeepWarm() {
        lock.withLock {
            running = false
            activeTap = nil
            _stopAndKeepWarmCount += 1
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

    func emitStaleTapIfCaptured(samples: [Float], sampleRateHz: Int) {
        let tap = lock.withLock { lastCapturedTap }
        tap?(samples, sampleRateHz)
    }

    func simulateConfigurationChange() {
        let cb = lock.withLock { onConfigChange }
        cb?()
    }
}

private final class LockedFrameCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0
    var totalSamples: Int { lock.withLock { count } }
    func increment(samplesCount: Int) { lock.withLock { count += samplesCount } }
}

private final class LockedStateList: @unchecked Sendable {
    private let lock = NSLock()
    private var states: [SpeakState] = []
    var items: [SpeakState] { lock.withLock { states } }
    func append(_ state: SpeakState) { lock.withLock { states.append(state) } }
}

private final class RendezvousOverlayBroker: HardwareOverlayBroker, @unchecked Sendable {
    private let lock = NSLock()
    private let failMuxMute: Bool
    private let onAcquire: (@Sendable () -> (overlapped: Bool, onCallerThread: Bool))?
    private var _activeLeaseID: String?
    private var _didOverlapWithCapture = false
    private var _didRunOnCallerThread = false

    init(
        failMuxMute: Bool = false,
        onAcquire: (@Sendable () -> (overlapped: Bool, onCallerThread: Bool))? = nil
    ) {
        self.failMuxMute = failMuxMute
        self.onAcquire = onAcquire
    }

    var activeLeaseID: String? { lock.withLock { _activeLeaseID } }
    var didOverlapWithCapture: Bool { lock.withLock { _didOverlapWithCapture } }
    var didRunOnCallerThread: Bool { lock.withLock { _didRunOnCallerThread } }

    func acquireOverlayLease(
        config: OverlayLeaseConfig,
        title: String,
        activeTarget: String?,
        nowMs: UInt64,
        context: CallContext?
    ) throws -> ActiveOverlayLease {
        if let onAcquire {
            let outcome = onAcquire()
            lock.withLock {
                _didOverlapWithCapture = outcome.overlapped
                _didRunOnCallerThread = outcome.onCallerThread
            }
        }
        let lease = ActiveOverlayLease(
            leaseId: "rendezvous-lease-\(nowMs)",
            tier: config.tier,
            layer: config.layer,
            audioPolicy: config.audioPolicy,
            acquiredAtMs: nowMs,
            ttlMs: config.ttlMs
        )
        lock.withLock { _activeLeaseID = lease.leaseId }
        return lease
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

    func releaseOverlayLease(leaseId: String, owner: String) throws {
        lock.withLock {
            if _activeLeaseID == leaseId { _activeLeaseID = nil }
        }
    }

    func setMuxHardMute(muted: Bool, reason: String, context: CallContext?) throws {
        if muted && failMuxMute {
            throw HardMuteError.hardMuteEnforcementFailed(target: "mux", reason: "injected mux failure")
        }
    }

    func setHardwareHardMute(muted: Bool, reason: String, context: CallContext?) throws {}
    func publishAudioMuteState(muted: Bool, reason: String, leaseId: String?) throws {}
}

private final class RendezvousRecordingAudioCaptureSource: AudioCaptureSource, @unchecked Sendable {
    private let lock = NSLock()
    private let leadingSamplesOnStart: [Float]
    private let sampleRateHz: Int
    private let failStart: Bool
    private let onStart: (@Sendable () -> Bool)?
    private var active = false
    private var samples: [Float] = []
    private var handler: (@Sendable (AudioFrame) -> Void)?
    private var _discardCount = 0
    private var _didOverlapWithHardMute = false

    init(
        leadingSamplesOnStart: [Float],
        sampleRateHz: Int,
        failStart: Bool = false,
        onStart: (@Sendable () -> Bool)? = nil
    ) {
        self.leadingSamplesOnStart = leadingSamplesOnStart
        self.sampleRateHz = sampleRateHz
        self.failStart = failStart
        self.onStart = onStart
    }

    var isCapturing: Bool { lock.withLock { active } }
    var discardCount: Int { lock.withLock { _discardCount } }
    var didOverlapWithHardMute: Bool { lock.withLock { _didOverlapWithHardMute } }
    var lastCapturedSampleRateHz: Int { sampleRateHz }

    func startCapture(onFrame: @escaping @Sendable (AudioFrame) -> Void) throws {
        if let onStart {
            let overlapped = onStart()
            lock.withLock { _didOverlapWithHardMute = overlapped }
        }
        if failStart {
            throw AudioCaptureError.noInputDevice
        }
        lock.withLock {
            active = true
            handler = onFrame
            samples = leadingSamplesOnStart
        }
        if !leadingSamplesOnStart.isEmpty {
            onFrame(AudioFrame(samples: leadingSamplesOnStart, sampleRateHz: sampleRateHz))
        }
    }

    func appendSamples(_ more: [Float]) {
        let cb: (@Sendable (AudioFrame) -> Void)? = lock.withLock {
            guard active else { return nil }
            samples.append(contentsOf: more)
            return handler
        }
        cb?(AudioFrame(samples: more, sampleRateHz: sampleRateHz))
    }

    func stopCapture() -> [Float] {
        lock.withLock {
            active = false
            handler = nil
            let out = samples
            samples.removeAll(keepingCapacity: false)
            return out
        }
    }

    func discardCapture() {
        lock.withLock {
            _discardCount += 1
            active = false
            handler = nil
            samples.removeAll(keepingCapacity: false)
        }
    }
}

private final class RecordingSamplesASREngine: ASREngine, @unchecked Sendable {
    let computeUnitsName = "mockANE"
    private let lock = NSLock()
    private var _samples: [Float] = []
    private var _sampleRateHz = 0

    var capturedSamples: [Float] { lock.withLock { _samples } }
    var capturedSampleRateHz: Int { lock.withLock { _sampleRateHz } }

    func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        lock.withLock {
            _samples = samples
            _sampleRateHz = sampleRateHz
        }
        return TranscriptionResult(text: "captured", language: language, computeUnits: computeUnitsName)
    }
}

private final class EvictTrackingASREngine: ASREngine, @unchecked Sendable {
    let computeUnitsName = "mockANE"
    private let lock = NSLock()
    private var _evictCount = 0

    var evictCount: Int { lock.withLock { _evictCount } }

    func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        TranscriptionResult(text: "ok", language: language, computeUnits: computeUnitsName)
    }

    func evictIdle() {
        lock.withLock { _evictCount += 1 }
    }
}
