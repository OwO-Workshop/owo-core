import CoreML
import Darwin
import Foundation
import OwoSpeakCore
import OwoSpeakXPC
import XCTest

final class HardMuteAndVaultTests: XCTestCase {
    func testTier3OverlayLeaseAndFailClosedHardMuteLifecycle() throws {
        XCTAssertThrowsError(try OverlayLeaseConfig(ttlMs: 0))
        XCTAssertThrowsError(try OverlayLeaseConfig(ttlMs: 60_001))
        let cfg = try OverlayLeaseConfig(ttlMs: 30_000, renewAheadMs: 5_000)

        let clock = ManualSpeakClock(initialMs: 10_000)
        let broker = MockHardwareOverlayBroker()
        let coordinator = HardMuteCoordinator(broker: broker, clock: clock, config: cfg)

        let tmpRoot = makeTempDir("vault-hm")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()
        let xpc = SpeakXPCClient(mode: .inProcess(SpeakXPCWorker(engine: FixtureASREngine())))
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: xpc,
            clock: clock
        )

        let lease = try controller.startDictation(activeTarget: "OwO Mux")
        XCTAssertEqual(lease.tier, 3)
        XCTAssertEqual(lease.layer, "overlay")
        XCTAssertEqual(lease.audioPolicy, "mute")
        XCTAssertLessThanOrEqual(lease.ttlMs, 60_000)
        XCTAssertTrue(coordinator.snapshot.isMuted)
        XCTAssertTrue(broker.state.muxMuted)
        XCTAssertTrue(broker.state.hwMuted)
        XCTAssertEqual(broker.state.activeLeaseID, lease.leaseId)
        let drawDeadline = Date().addingTimeInterval(1.0)
        while broker.state.drawCallCount < 1 && Date() < drawDeadline {
            Thread.sleep(forTimeInterval: 0.002)
        }
        XCTAssertGreaterThanOrEqual(broker.state.drawCallCount, 1)
        XCTAssertTrue(audio.isCapturing)

        clock.advance(byMs: 26_000)
        try controller.tick()
        XCTAssertEqual(broker.state.renewCount, 1)
        XCTAssertTrue(coordinator.snapshot.isMuted)

        let samples = (0..<1_600).map { Float(sin(Double($0) * 0.15) * 0.4) }
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        let rec = try controller.stopDictation()
        XCTAssertFalse(rec.text.isEmpty)
        XCTAssertFalse(coordinator.snapshot.isMuted)
        XCTAssertFalse(broker.state.muxMuted)
        XCTAssertFalse(broker.state.hwMuted)
        XCTAssertNil(broker.state.activeLeaseID)
        XCTAssertEqual(controller.currentState, .done(charCount: rec.text.count, inserted: true))
    }

    func testHardMuteFailsClosedOnMuxMuteFailureRenewalFailureAndNegativeWireTTL() throws {
        // 1. Fail closed on negative ttl_ms wire reply (no Swift trap!).
        let negTransport = StubOwoCtlTransport(reply: [
            "lease_id": .string("lease-neg"),
            "ttl_ms": .int(-1),
        ])
        let wireBroker = OwoCtlHardwareOverlayBroker(transport: negTransport)
        XCTAssertThrowsError(try wireBroker.acquireOverlayLease(
            config: try OverlayLeaseConfig(),
            title: "Listening",
            activeTarget: nil,
            nowMs: 1_000
        ))

        // 2. Fail closed on missing lease_id.
        let emptyIDTransport = StubOwoCtlTransport(reply: ["ttl_ms": .int(10_000)])
        XCTAssertThrowsError(try OwoCtlHardwareOverlayBroker(transport: emptyIDTransport).acquireOverlayLease(
            config: try OverlayLeaseConfig(),
            title: "Listening",
            activeTarget: nil,
            nowMs: 1_000
        ))

        // 3. Fail closed when Mux mute fails: mic NEVER opens and partial HW lease/mute roll back.
        let clock = ManualSpeakClock(initialMs: 1_000)
        let broker = MockHardwareOverlayBroker()
        broker.failMuxMute = true

        let coordinator = HardMuteCoordinator(broker: broker, clock: clock, config: try OverlayLeaseConfig())
        let tmpRoot = makeTempDir("vault-failclosed")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: FixtureASREngine(),
            clock: clock
        )

        XCTAssertThrowsError(try controller.startDictation(activeTarget: "Editor"))
        XCTAssertFalse(audio.isCapturing)
        XCTAssertFalse(coordinator.snapshot.isMuted)
        XCTAssertFalse(broker.state.hwMuted)
        XCTAssertFalse(broker.state.muxMuted)
        XCTAssertNil(broker.state.activeLeaseID)
        if case .error(let code, _) = controller.currentState {
            XCTAssertEqual(code, .hardMuteUnavailable)
        } else {
            XCTFail("expected hardMuteUnavailable error state, got \(controller.currentState)")
        }

        // 4. Lease renewal failure during tick() stops capture, releases mute, and enters `.error(.overlayLeaseInvalid)`.
        broker.failMuxMute = false
        broker.failRenew = true
        _ = try controller.startDictation(activeTarget: "Editor")
        clock.advance(byMs: 28_000)
        XCTAssertThrowsError(try controller.tick())
        XCTAssertFalse(audio.isCapturing)
        XCTAssertFalse(coordinator.snapshot.isMuted)
        if case .error(let code, _) = controller.currentState {
            XCTAssertEqual(code, .overlayLeaseInvalid)
        } else {
            XCTFail("expected overlayLeaseInvalid error state, got \(controller.currentState)")
        }

        // 5. Fail-closed state.publish: OwoCtlHardwareOverlayBroker MUST NOT swallow state.publish errors with `try?`,
        //    so HardMuteCoordinator.enterListening rolls back the Tier 3 lease and mute!
        let trackingTransport = TrackingRPCTransport(failStatePublish: true)
        let realBroker = OwoCtlHardwareOverlayBroker(transport: trackingTransport, stateTransport: trackingTransport)
        let failClosedCoordinator = HardMuteCoordinator(
            broker: realBroker,
            clock: clock,
            config: try OverlayLeaseConfig()
        )
        XCTAssertThrowsError(try failClosedCoordinator.enterListening(activeTarget: "Editor")) { err in
            guard case HardMuteError.hardMuteEnforcementFailed(let target, _) = err else {
                return XCTFail("expected HardMuteError.hardMuteEnforcementFailed(state_table), got \(err)")
            }
            XCTAssertEqual(target, "state_table")
        }
        XCTAssertFalse(failClosedCoordinator.snapshot.isMuted)
        XCTAssertNil(failClosedCoordinator.snapshot.activeLease)
        XCTAssertTrue(trackingTransport.calledActions.contains("lease_acquire"))
        XCTAssertTrue(trackingTransport.calledActions.contains("lease_release"))
    }

    func testHardwareOverlayBrokerFallbackWhenHwUnavailableAndFailClosedOnOnlineDeny() throws {
        let clock = ManualSpeakClock(initialMs: 5_000)

        // 1. When owod reports service 'hw' unavailable / not registered, fall back to local standalone lease
        //    while STILL publishing speak.audio_mute to owod StateTable.
        for unavailableMsg in [
            "service 'hw' is unavailable (offline)",
            "service 'hw' is not registered or discovered",
        ] {
            let transport = ConfigurableHwRPCTransport(
                leaseError: OwoCtlError.remoteError(ErrorObject(
                    code: .unavailable,
                    message: unavailableMsg,
                    retryable: true
                ))
            )
            let warnings = LockedTextList()
            let broker = OwoCtlHardwareOverlayBroker(
                transport: transport,
                stateTransport: transport,
                onFallbackWarning: { warnings.append($0) }
            )
            let coordinator = HardMuteCoordinator(broker: broker, clock: clock, config: try OverlayLeaseConfig(ttlMs: 20_000))

            let lease = try coordinator.enterListening(activeTarget: "Editor")
            XCTAssertTrue(lease.leaseId.hasPrefix("standalone-"))
            XCTAssertEqual(lease.tier, 3)
            XCTAssertEqual(lease.audioPolicy, "mute")
            XCTAssertTrue(coordinator.snapshot.isMuted)
            XCTAssertEqual(warnings.items.count, 1)
            XCTAssertEqual(transport.publishedMutes, [true])

            // Draw and renew stay local without spamming offline hw service.
            coordinator.drawOverlay(for: .listening(rmsBands: [0.5], elapsedMs: 100, activeTarget: nil))
            XCTAssertFalse(transport.calledActions.contains("draw"))

            clock.advance(byMs: 16_000)
            let renewed = try coordinator.renewIfNeeded()
            XCTAssertEqual(renewed?.leaseId, lease.leaseId)

            coordinator.exitListening(reason: "dictation.stop")
            XCTAssertFalse(coordinator.snapshot.isMuted)
            XCTAssertEqual(transport.publishedMutes, [true, false])
            XCTAssertFalse(transport.calledActions.contains("lease_release"))
        }

        // Structured `data.reason` classifies offline even when the message has no English keywords.
        let reasonTransport = ConfigurableHwRPCTransport(
            leaseError: OwoCtlError.remoteError(ErrorObject(
                code: .unavailable,
                message: "硬體服務離線",
                retryable: true,
                data: ["reason": .string("offline")]
            ))
        )
        let reasonWarnings = LockedTextList()
        let reasonBroker = OwoCtlHardwareOverlayBroker(
            transport: reasonTransport,
            stateTransport: reasonTransport,
            onFallbackWarning: { reasonWarnings.append($0) }
        )
        let reasonCoordinator = HardMuteCoordinator(
            broker: reasonBroker,
            clock: clock,
            config: try OverlayLeaseConfig(ttlMs: 20_000)
        )
        let reasonLease = try reasonCoordinator.enterListening(activeTarget: "Editor")
        XCTAssertTrue(reasonLease.leaseId.hasPrefix("standalone-"))
        XCTAssertEqual(reasonWarnings.items.count, 1)
        reasonCoordinator.exitListening(reason: "dictation.stop")

        // 2. When hw IS online and explicitly denies/rejects the lease, fail closed (NO fallback!).
        let denyErrors: [ErrorObject] = [
            ErrorObject(code: .conflict, message: "BUSY: Tier 3 overlay lease already held", retryable: false),
            ErrorObject(code: .policyDenied, message: "DENIED by hardware policy", retryable: false),
            ErrorObject(code: .forbidden, message: "PERMISSION_DENIED: caller not allowed", retryable: false),
            ErrorObject(code: .lockedByHuman, message: "OLED locked by human", retryable: false),
            ErrorObject(code: .unavailable, message: "BUSY: display hardware locked", retryable: true),
            ErrorObject(
                code: .unavailable,
                message: "device_busy: hw is not registered for this lease",
                retryable: true,
                data: ["reason": .string("device_busy")]
            ),
        ]
        for errObj in denyErrors {
            let transport = ConfigurableHwRPCTransport(leaseError: OwoCtlError.remoteError(errObj))
            let warnings = LockedTextList()
            let broker = OwoCtlHardwareOverlayBroker(
                transport: transport,
                stateTransport: transport,
                onFallbackWarning: { warnings.append($0) }
            )
            let coordinator = HardMuteCoordinator(broker: broker, clock: clock, config: try OverlayLeaseConfig())
            XCTAssertThrowsError(try coordinator.enterListening(activeTarget: "Editor"), "expected fail-closed for \(errObj)")
            XCTAssertFalse(coordinator.snapshot.isMuted)
            XCTAssertNil(coordinator.snapshot.activeLease)
            XCTAssertTrue(warnings.items.isEmpty)
            XCTAssertTrue(transport.publishedMutes.isEmpty)
        }
    }

    func testWallClockCreatedAtMsAndMonotonicDurationMs() throws {
        let tmpRoot = makeTempDir("vault-wallclock")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let clock = ManualSpeakClock(initialMs: 1_000)
        let broker = MockHardwareOverlayBroker()
        let coordinator = HardMuteCoordinator(broker: broker, clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: FixtureASREngine(transcript: "wall clock test"),
            clock: clock
        )

        _ = try controller.startDictation(activeTarget: "Terminal")
        let samples = (0..<1_600).map { Float(sin(Double($0) * 0.15) * 0.4) }
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        clock.advance(byMs: 1_250)
        let rec = try controller.stopDictation()

        XCTAssertGreaterThanOrEqual(rec.createdAtMs, 1_000_000_000_000)
        XCTAssertEqual(rec.durationMs, 1_250)

        let written = try controller.handleServiceCall(
            command: "speak.dictation_write",
            arguments: ["id": .string("wall-write-1"), "text": .string("manual entry")]
        )
        let writtenTs = try XCTUnwrap(written["created_at_ms"]?.uintValue)
        XCTAssertGreaterThanOrEqual(writtenTs, 1_000_000_000_000)

        let mtg = try controller.startMeeting(title: "Sync")
        XCTAssertGreaterThanOrEqual(mtg.startedAtMs, 1_000_000_000_000)
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        clock.advance(byMs: 900)
        let mtgRec = try controller.stopMeeting()
        XCTAssertGreaterThanOrEqual(mtgRec.createdAtMs, 1_000_000_000_000)
        XCTAssertEqual(mtgRec.durationMs, 900)
    }

    func testSpeakControllerOnAudioFramePublishesToShmOnlyZeroPerFrameStatePublish() throws {
        let tmpRoot = makeTempDir("vault-shm-only")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let shmDir = tmpRoot.appendingPathComponent("shm", isDirectory: true)
        let (shmSlot, shmFD) = try RmsShmSlot.createUnlinked(in: shmDir)
        let readerSlot = try RmsShmSlot.mapFromFD(shmFD.fd, writable: false)
        shmFD.close()

        let clock = ManualSpeakClock(initialMs: 1_000)
        let broker = MockHardwareOverlayBroker()
        let coordinator = HardMuteCoordinator(broker: broker, clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()

        let publishedStates = LockedStatePublishList()
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: FixtureASREngine(),
            clock: clock,
            rmsShmSlot: shmSlot,
            statePublisher: { params in
                publishedStates.append(params)
            }
        )

        _ = try controller.startDictation(activeTarget: "OwO Mux")
        let countAfterStart = publishedStates.items.count
        XCTAssertEqual(countAfterStart, 1)
        // StateTable payload MUST NOT contain "rms_bands".
        XCTAssertNil(publishedStates.items[0].payload["rms_bands"])
        XCTAssertEqual(publishedStates.items[0].payload["rms_stream_format"]?.stringValue, "rms.f32x32.v1")

        // Feed 20 live audio frames and assert ZERO additional state.publish JSON RPCs!
        let samples = (0..<1_600).map { Float(sin(Double($0) * 0.17) * 0.6) }
        let expectedBands = VoiceActivityDetector.analyze(samples: samples).rmsBands
        XCTAssertEqual(expectedBands.count, 32)
        for _ in 0..<20 {
            audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        }
        XCTAssertEqual(publishedStates.items.count, countAfterStart, "onAudioFrame must NOT emit per-frame state.publish JSON RPCs")

        // Verify reader slot received identical 32 floats with zero heap allocations.
        let outBuf = UnsafeMutableBufferPointer<Float>.allocate(capacity: 32)
        defer { outBuf.deallocate() }
        outBuf.initialize(repeating: 0.0)
        let (seq, flags) = try readerSlot.readBands(into: outBuf)
        XCTAssertEqual(seq % 2, 0)
        XCTAssertGreaterThanOrEqual(seq, 40)
        XCTAssertEqual(flags & RmsShmSlot.speechDetectedFlag, RmsShmSlot.speechDetectedFlag)
        for idx in 0..<32 {
            XCTAssertEqual(outBuf[idx], expectedBands[idx], accuracy: 1e-6)
        }

        // Stopping dictation resets shm bands to silence cleanly.
        _ = try controller.stopDictation()
        let (_, silenceFlags) = try readerSlot.readBands(into: outBuf)
        XCTAssertEqual(silenceFlags, 0)
        for idx in 0..<32 {
            XCTAssertEqual(outBuf[idx], 0.0, accuracy: 1e-6)
        }
    }

    func testAnonymousNSXPCConnectionLiveRoundTrip() throws {
        let listener = NSXPCListener.anonymous()
        let worker = SpeakXPCWorker(engine: FixtureASREngine(computeUnitsName: "cpuAndNeuralEngine", transcript: "live mach xpc ok"))
        let delegate = SpeakXPCServiceDelegate(worker: worker)
        listener.delegate = delegate
        listener.resume()
        defer { listener.invalidate() }

        let client = SpeakXPCClient(mode: .anonymousEndpoint(listener.endpoint), timeoutSeconds: 5.0)
        let health = try client.healthCheck()
        XCTAssertTrue(health.ok)
        XCTAssertEqual(health.computeUnits, "cpuAndNeuralEngine")

        let samples = (0..<1_600).map { Float(sin(Double($0) * 0.2) * 0.5) }
        let transcript = try client.transcribe(samples: samples, sampleRateHz: 16_000, language: "en")
        XCTAssertEqual(transcript.text, "live mach xpc ok")
        XCTAssertEqual(transcript.computeUnits, "cpuAndNeuralEngine")
    }

    func testHardMuteReleasesOnDeinit() throws {
        let clock = ManualSpeakClock(initialMs: 1_000)
        let broker = MockHardwareOverlayBroker()
        do {
            let coordinator = HardMuteCoordinator(broker: broker, clock: clock, config: try OverlayLeaseConfig())
            _ = try coordinator.enterListening(activeTarget: "Terminal")
            XCTAssertTrue(broker.state.muxMuted)
            XCTAssertTrue(broker.state.hwMuted)
            XCTAssertNotNil(broker.state.activeLeaseID)
        }
        XCTAssertFalse(broker.state.muxMuted)
        XCTAssertFalse(broker.state.hwMuted)
        XCTAssertNil(broker.state.activeLeaseID)
    }

    func testOptInOwoeVaultEncryptDecryptTamperBrokenSymlinkAnd0600Permissions() throws {
        let tmpRoot = makeTempDir("vault-owoe")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let keyStore = InMemoryKeyStore()

        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: keyStore)
        XCTAssertFalse(vault.isEncryptionEnabled)
        let plainRec = SpeakRecord(
            id: "rec-plain-1",
            kind: .dictation,
            text: "Hello local Apple Silicon dictation",
            createdAtMs: 1_000,
            durationMs: 420
        )
        let plainURL = try vault.writeRecord(plainRec)
        XCTAssertEqual(plainURL.pathExtension, "json")
        XCTAssertEqual(filePermissions(plainURL.path), 0o600)
        XCTAssertEqual(filePermissions(plainURL.deletingLastPathComponent().path), 0o700)
        XCTAssertEqual(try vault.readRecord(id: "rec-plain-1", kind: .dictation), plainRec)

        vault.setEncryptionEnabled(true)
        let secretRec = SpeakRecord(
            id: "rec-secret-1",
            kind: .dictation,
            text: "Confidential encrypted dictation payload",
            createdAtMs: 2_000,
            durationMs: 850
        )
        let owoeURL = try vault.writeRecord(secretRec)
        XCTAssertEqual(owoeURL.pathExtension, "owoe")
        XCTAssertEqual(filePermissions(owoeURL.path), 0o600)

        let rawEnvelope = try Data(contentsOf: owoeURL)
        XCTAssertEqual(rawEnvelope.prefix(4), Data("OWOE".utf8))
        XCTAssertFalse(String(decoding: rawEnvelope, as: UTF8.self).contains("Confidential"))
        XCTAssertEqual(try vault.readRecord(id: "rec-secret-1", kind: .dictation), secretRec)

        // Tamper rejection across header, nonce, ciphertext, and tag bytes.
        let key = try XCTUnwrap(try keyStore.loadMasterKey())
        for flipIdx in [4, 6, 10, 22, rawEnvelope.count - 1] {
            var tampered = rawEnvelope
            tampered[flipIdx] ^= 0x01
            XCTAssertThrowsError(
                try OwoeCipher.decrypt(envelope: tampered, recordID: "dictation:rec-secret-1", keyData: key),
                "expected tamper rejection at byte \(flipIdx)"
            )
        }

        // Wrong record_id AAD mismatch MUST fail closed.
        XCTAssertThrowsError(
            try OwoeCipher.decrypt(envelope: rawEnvelope, recordID: "dictation:other-id", keyData: key)
        ) { err in
            XCTAssertEqual(err as? OwoeVaultError, .authenticationFailed)
        }

        // Legacy OWOT magic MUST fail closed.
        var legacy = rawEnvelope
        legacy.replaceSubrange(0..<4, with: Data("OWOT".utf8))
        XCTAssertThrowsError(
            try OwoeCipher.decrypt(envelope: legacy, recordID: "dictation:rec-secret-1", keyData: key)
        ) { err in
            XCTAssertEqual(err as? OwoeVaultError, .legacyOWOTFormatRejected)
        }

        // Broken symlink in vault MUST fail closed with symlinkRefused (not recordNotFound).
        let brokenLink = owoeURL.deletingLastPathComponent().appendingPathComponent("broken-link.owoe")
        try FileManager.default.createSymbolicLink(atPath: brokenLink.path, withDestinationPath: "/nonexistent/target")
        XCTAssertThrowsError(try vault.readRecord(id: "broken-link", kind: .dictation)) { err in
            guard case OwoeVaultError.symlinkRefused = err else {
                return XCTFail("expected symlinkRefused for broken symlink, got \(err)")
            }
        }
        // listRecords must surface symlink/tamper failures instead of silently skipping them.
        XCTAssertThrowsError(try vault.listRecords(kind: .dictation))

        // Path traversal ID MUST fail closed.
        XCTAssertThrowsError(try vault.readRecord(id: "../escape", kind: .dictation))
    }

    func testWavParserHandlesNonZeroDataSliceAndNaNSamples() throws {
        let wav = WavFixtureLoader.encodePCM16(samples: [0.25, -0.5, Float.nan, 0.4], sampleRateHz: 16_000)
        var prefixed = Data([0xAA, 0xBB, 0xCC, 0xDD])
        prefixed.append(wav)
        let slice = prefixed.dropFirst(4)
        XCTAssertEqual(slice.startIndex, 4)

        let frame = try WavFixtureLoader.parse(data: slice)
        XCTAssertEqual(frame.sampleRateHz, 16_000)
        XCTAssertEqual(frame.samples.count, 4)
        XCTAssertTrue(frame.rmsBands.allSatisfy(\.isFinite))
    }

    func testMeetingAndXPCServiceCallRoundTrip() throws {
        let tmpRoot = makeTempDir("vault-meeting")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let clock = ManualSpeakClock(initialMs: 5_000)
        let broker = MockHardwareOverlayBroker()
        let coordinator = HardMuteCoordinator(broker: broker, clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: true, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()
        let worker = SpeakXPCWorker(engine: FixtureASREngine(computeUnitsName: "cpuAndNeuralEngine"))
        let xpc = SpeakXPCClient(mode: .inProcess(worker))

        let health = try xpc.healthCheck()
        XCTAssertTrue(health.ok)
        XCTAssertEqual(health.computeUnits, "cpuAndNeuralEngine")

        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: xpc,
            clock: clock
        )

        let started = try controller.handleServiceCall(command: "speak.meeting_start", arguments: ["title": .string("Standup")])
        let mtgID = try XCTUnwrap(started["id"]?.stringValue)
        XCTAssertTrue(coordinator.snapshot.isMuted)

        let pcm = (0..<1_600).map { Float(sin(Double($0) * 0.2) * 0.5) }
        audio.feed(frame: AudioFrame(samples: pcm, sampleRateHz: 16_000))
        clock.advance(byMs: 1_200)

        let stopped = try controller.handleServiceCall(command: "speak.meeting_stop", arguments: [:])
        XCTAssertEqual(stopped["id"]?.stringValue, mtgID)
        XCTAssertFalse(coordinator.snapshot.isMuted)

        let read = try controller.handleServiceCall(command: "speak.meeting_read", arguments: ["id": .string(mtgID)])
        XCTAssertEqual(read["active_target"]?.stringValue, "Standup")

        // Cancelling an active meeting clears activeMeeting cleanly, and dictation_stop/toggle fail closed during a meeting.
        _ = try controller.handleServiceCall(command: "speak.meeting_start", arguments: ["title": .string("CancelMe")])
        XCTAssertThrowsError(try controller.handleServiceCall(command: "speak.dictation_stop", arguments: [:]))
        XCTAssertThrowsError(try controller.handleServiceCall(command: "speak.dictation_toggle", arguments: [:]))
        _ = try controller.handleServiceCall(command: "speak.dictation_cancel", arguments: [:])
        let status = try controller.handleServiceCall(command: "speak.meeting_status", arguments: [:])
        XCTAssertEqual(status["active"]?.boolValue, false)

        // speak.dictation_toggle starts when idle and stops+transcribes when listening, and is advertised in manifest.
        let manifest = SpeakController.buildAbilityManifest()
        XCTAssertTrue(manifest.commands.contains { $0.name == "speak.dictation_toggle" })
        let drawsBeforeToggle = broker.state.drawCallCount
        let toggledStart = try controller.handleServiceCall(command: "speak.dictation_toggle", arguments: ["active_target": .string("hw:k1")])
        XCTAssertEqual(toggledStart["toggled_to"]?.stringValue, "listening")
        XCTAssertEqual(toggledStart["audio_policy"]?.stringValue, "mute")
        let startDrawDeadline = Date().addingTimeInterval(1.0)
        while broker.state.drawCallCount < drawsBeforeToggle + 1 && Date() < startDrawDeadline {
            Thread.sleep(forTimeInterval: 0.002)
        }
        let drawsAfterStart = broker.state.drawCallCount
        XCTAssertGreaterThanOrEqual(drawsAfterStart, drawsBeforeToggle + 1)
        audio.feed(frame: AudioFrame(samples: pcm, sampleRateHz: 16_000))
        clock.advance(byMs: 50)
        try controller.tick()
        let tickDrawDeadline = Date().addingTimeInterval(1.0)
        while broker.state.drawCallCount < drawsAfterStart + 1 && Date() < tickDrawDeadline {
            Thread.sleep(forTimeInterval: 0.002)
        }
        XCTAssertGreaterThanOrEqual(broker.state.drawCallCount, drawsAfterStart + 1)
        let toggledStop = try controller.handleServiceCall(command: "speak.dictation_toggle", arguments: ["override_text": .string("k1 live dictation")])
        XCTAssertEqual(toggledStop["toggled_to"]?.stringValue, "done")
        XCTAssertEqual(toggledStop["text"]?.stringValue, "k1 live dictation.")

        // SpeakHardwareOledRenderer builds compact (< 2 KB) 600x450 RGB565 DrawCmd batches ending in Present.
        let cmds = SpeakHardwareOledRenderer.render(state: .listening(
            rmsBands: [0.2, 0.5, 0.9, 0.7, 0.4, 0.6, 0.8, 0.3],
            elapsedMs: 1_200,
            activeTarget: "OwO Mux"
        ))
        XCTAssertEqual(cmds.first?["op"]?.stringValue, "clear")
        XCTAssertEqual(cmds.last?["op"]?.stringValue, "present")
        let encodedCmds = try JSONEncoder().encode(cmds.map { JSONValue.object($0) })
        XCTAssertLessThan(encodedCmds.count, 2_048)
    }

    func testSampleRatePropagationPCMBufferDeliveryHookAndDoneAutoReset() throws {
        let tmpRoot = makeTempDir("vault-sr48k")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let clock = ManualSpeakClock(initialMs: 1_000)
        let broker = MockHardwareOverlayBroker()
        let coordinator = HardMuteCoordinator(broker: broker, clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())

        // 1. Custom 48 kHz AudioCaptureSource propagates lastCapturedSampleRateHz to ASREngine even without onFrame callbacks.
        let highRateSource = FixedRateAudioCaptureSource(
            sampleRateHz: 48_000,
            samples: (0..<4_800).map { Float(sin(Double($0) * 0.08) * 0.4) }
        )
        let spyASR = SpyASREngine(transcript: "hello from 48k mic")
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: highRateSource,
            asrEngine: spyASR,
            clock: clock
        )

        let deliveredBox = LockedTextList()
        controller.onDictationDelivered = { record in
            deliveredBox.append(record.text)
            return false // simulate clipboard-only fallback (no Accessibility auto-paste)
        }

        _ = try controller.startDictation(activeTarget: "live:mic")
        let rec = try controller.stopDictation()
        XCTAssertEqual(rec.text, "hello from 48k mic.")
        XCTAssertEqual(spyASR.lastSampleRateHz, 48_000)
        XCTAssertEqual(spyASR.lastSampleCount, 4_800)
        XCTAssertEqual(deliveredBox.items, ["hello from 48k mic."])
        XCTAssertEqual(controller.currentState, .done(charCount: rec.text.count, inserted: false))

        // 2. resetDoneToIdleIfNeeded transitions .done -> .idle and is a no-op while .listening.
        XCTAssertTrue(controller.resetDoneToIdleIfNeeded())
        XCTAssertEqual(controller.currentState, .idle)
        XCTAssertFalse(controller.resetDoneToIdleIfNeeded())

        _ = try controller.startDictation(activeTarget: "live:mic")
        XCTAssertFalse(controller.resetDoneToIdleIfNeeded())
        XCTAssertTrue(controller.currentState.isListening)
        controller.cancelDictation()

        // 3. FixtureAudioCaptureSource tracks lastCapturedSampleRateHz when fed 48 kHz frames.
        let fixture = FixtureAudioCaptureSource()
        let fixtureSpyASR = SpyASREngine(transcript: "fixture 48k")
        let fixtureController = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: fixture,
            asrEngine: fixtureSpyASR,
            clock: clock
        )
        _ = try fixtureController.startDictation()
        fixture.feed(frame: AudioFrame(samples: [0.3, -0.3, 0.4, -0.4], sampleRateHz: 48_000))
        XCTAssertEqual(fixture.lastCapturedSampleRateHz, 48_000)
        _ = try fixtureController.stopDictation()
        XCTAssertEqual(fixtureSpyASR.lastSampleRateHz, 48_000)

        // 4. AVAudioEngineCaptureSource default rate & AppleOnDeviceASREngine PCM buffer conversion (zero OS TCC).
        let liveSource = AVAudioEngineCaptureSource()
        XCTAssertEqual(liveSource.lastCapturedSampleRateHz, 16_000)
        let pcmBuffer = try AppleOnDeviceASREngine.makePCMBuffer(
            samples: [0.25, -0.5, Float.nan, 2.5, -2.5],
            sampleRateHz: 48_000
        )
        XCTAssertEqual(pcmBuffer.frameLength, 5)
        XCTAssertEqual(Int(pcmBuffer.format.sampleRate), 48_000)
        XCTAssertEqual(pcmBuffer.format.channelCount, 1)
        let ptr = try XCTUnwrap(pcmBuffer.floatChannelData?[0])
        XCTAssertEqual(ptr[0], 0.25, accuracy: 0.0001)
        XCTAssertEqual(ptr[1], -0.5, accuracy: 0.0001)
        XCTAssertEqual(ptr[2], 0.0, accuracy: 0.0001)
        XCTAssertEqual(ptr[3], 1.0, accuracy: 0.0001)
        XCTAssertEqual(ptr[4], -1.0, accuracy: 0.0001)
        XCTAssertThrowsError(try AppleOnDeviceASREngine.makePCMBuffer(samples: [0.1], sampleRateHz: 0))
    }

    func testCoreMLANEASREngineRealCompiledModelExecutionAndFailClosedMissingWeights() throws {
        let speechSamples = (0..<1_600).map { Float(sin(Double($0) * 0.12) * 0.45) }

        // 1. Missing model weights MUST fail closed with CoreMLASRError.modelNotLoaded (never emit "[ane-local:...]").
        let unloaded = try CoreMLANEASREngine(
            computeMode: .cpuAndNeuralEngine,
            modelURL: nil,
            searchedModelPaths: ["/nonexistent/models"]
        )
        XCTAssertFalse(unloaded.isModelLoaded)
        XCTAssertNil(unloaded.activeMLComputeUnits)
        XCTAssertThrowsError(try unloaded.transcribe(samples: speechSamples, sampleRateHz: 16_000, language: "en")) { err in
            guard case CoreMLASRError.modelNotLoaded(let paths) = err else {
                return XCTFail("expected CoreMLASRError.modelNotLoaded, got \(err)")
            }
            XCTAssertEqual(paths, ["/nonexistent/models"])
        }

        // Silence still returns empty transcript cleanly without throwing.
        let silenceRes = try unloaded.transcribe(samples: [Float](repeating: 0.0, count: 64), sampleRateHz: 16_000, language: "en")
        XCTAssertEqual(silenceRes.text, "")

        // 2. Compile a genuine minimal CoreML .mlmodel -> .mlmodelc and verify real MLModel.prediction(from:)
        //    with configured MLComputeUnits (.cpuAndNeuralEngine and .cpuAndGPU).
        let tmpDir = makeTempDir("coreml-fixture")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)

        let rawModelURL = tmpDir.appendingPathComponent("speak-asr.mlmodel")
        try makeMinimalTranscriptMLModelProto(predictedText: "hello from coreml ane").write(to: rawModelURL)
        let compiledTempURL = try MLModel.compileModel(at: rawModelURL)
        let modelsDir = tmpDir.appendingPathComponent("products/speak/models", isDirectory: true)
        try FileManager.default.createDirectory(at: modelsDir, withIntermediateDirectories: true)
        let installedModelURL = modelsDir.appendingPathComponent("speak-asr.mlmodelc", isDirectory: true)
        try FileManager.default.moveItem(at: compiledTempURL, to: installedModelURL)

        // 3. Verify ADR-0002-clean model resolution from $OWO_HOME/products/speak/models/.
        let resolved = CoreMLANEASREngine.resolveInstalledModelURL(
            environment: ["OWO_HOME": tmpDir.path],
            bundleResourceURL: nil
        )
        XCTAssertEqual(resolved.url?.standardizedFileURL, installedModelURL.standardizedFileURL)

        let aneEngine = try CoreMLANEASREngine(
            computeMode: .cpuAndNeuralEngine,
            modelURL: resolved.url,
            searchedModelPaths: resolved.searchedPaths
        )
        XCTAssertTrue(aneEngine.isModelLoaded)
        XCTAssertEqual(aneEngine.activeMLComputeUnits, .cpuAndNeuralEngine)

        let aneResult = try aneEngine.transcribe(samples: speechSamples, sampleRateHz: 16_000, language: "en")
        XCTAssertEqual(aneResult.text, "hello from coreml ane")
        XCTAssertFalse(aneResult.text.contains("[ane-local:"))
        XCTAssertEqual(aneResult.computeUnits, "cpuAndNeuralEngine")

        // Hot-switch compute units to cpuAndGPU and re-verify MLModel configuration + execution.
        try aneEngine.updateComputeMode(.cpuAndGPU)
        XCTAssertEqual(aneEngine.activeMLComputeUnits, .cpuAndGPU)
        let gpuResult = try aneEngine.transcribe(samples: speechSamples, sampleRateHz: 16_000, language: "en")
        XCTAssertEqual(gpuResult.text, "hello from coreml ane")
        XCTAssertEqual(gpuResult.computeUnits, "cpuAndGPU")
    }

    func testCoreMLANEASREngineUnloadModelLazyReloadAndIdleAutoUnload() throws {
        let speechSamples = (0..<1_600).map { Float(sin(Double($0) * 0.12) * 0.45) }
        let silentSamples = [Float](repeating: 0.0, count: 160)

        let tmpDir = makeTempDir("coreml-lazy-evict")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)

        let rawModelURL = tmpDir.appendingPathComponent("speak-asr.mlmodel")
        try makeMinimalTranscriptMLModelProto(predictedText: "reloaded coreml transcript").write(to: rawModelURL)
        let compiledTempURL = try MLModel.compileModel(at: rawModelURL)
        let installedModelURL = tmpDir.appendingPathComponent("speak-asr.mlmodelc", isDirectory: true)
        try FileManager.default.moveItem(at: compiledTempURL, to: installedModelURL)

        // 1. Lazy init (`loadEagerly: false`) keeps model unloaded until first non-silent transcribe.
        let lazyEngine = try CoreMLANEASREngine(
            computeMode: .cpuAndNeuralEngine,
            modelURL: installedModelURL,
            searchedModelPaths: [tmpDir.path],
            loadEagerly: false,
            idleUnloadSeconds: 60.0
        )
        XCTAssertFalse(lazyEngine.isModelLoaded)
        XCTAssertNil(lazyEngine.activeMLComputeUnits)

        // Silence must NOT trigger a model load.
        let silentRes = try lazyEngine.transcribe(samples: silentSamples, sampleRateHz: 16_000, language: "en")
        XCTAssertEqual(silentRes.text, "")
        XCTAssertFalse(lazyEngine.isModelLoaded)

        // Updating compute mode while unloaded updates mode without eagerly loading weights.
        try lazyEngine.updateComputeMode(.cpuAndGPU)
        XCTAssertFalse(lazyEngine.isModelLoaded)

        // First speech transcribe lazily loads with the updated compute mode and returns real transcript.
        let firstRes = try lazyEngine.transcribe(samples: speechSamples, sampleRateHz: 16_000, language: "en")
        XCTAssertEqual(firstRes.text, "reloaded coreml transcript")
        XCTAssertEqual(firstRes.computeUnits, "cpuAndGPU")
        XCTAssertTrue(lazyEngine.isModelLoaded)
        XCTAssertEqual(lazyEngine.activeMLComputeUnits, .cpuAndGPU)

        // 2. Explicit unloadModel() drops compiledModel; subsequent transcribe cold-reloads cleanly.
        lazyEngine.unloadModel()
        XCTAssertFalse(lazyEngine.isModelLoaded)
        XCTAssertNil(lazyEngine.activeMLComputeUnits)

        let reloadedRes = try lazyEngine.transcribe(samples: speechSamples, sampleRateHz: 16_000, language: "en")
        XCTAssertEqual(reloadedRes.text, "reloaded coreml transcript")
        XCTAssertTrue(lazyEngine.isModelLoaded)

        // 3. Idle timer automatically unloads model after idleUnloadSeconds and next transcribe reloads.
        let autoUnloadEngine = try CoreMLANEASREngine(
            computeMode: .cpuAndNeuralEngine,
            modelURL: installedModelURL,
            searchedModelPaths: [tmpDir.path],
            loadEagerly: true,
            idleUnloadSeconds: 0.08
        )
        XCTAssertTrue(autoUnloadEngine.isModelLoaded)
        let unloadedExp = expectation(description: "CoreMLANEASREngine auto-unloaded after idle timeout")
        DispatchQueue.global().async {
            let deadline = Date().addingTimeInterval(2.0)
            while Date() < deadline {
                if !autoUnloadEngine.isModelLoaded {
                    unloadedExp.fulfill()
                    return
                }
                Thread.sleep(forTimeInterval: 0.01)
            }
        }
        wait(for: [unloadedExp], timeout: 2.5)
        XCTAssertFalse(autoUnloadEngine.isModelLoaded)

        let postIdleRes = try autoUnloadEngine.transcribe(samples: speechSamples, sampleRateHz: 16_000, language: "en")
        XCTAssertEqual(postIdleRes.text, "reloaded coreml transcript")
        XCTAssertTrue(autoUnloadEngine.isModelLoaded)

        // 4. Non-finite idleUnloadSeconds (`.infinity`) must never trap on Double->Int leeway conversion.
        let infiniteIdleEngine = try CoreMLANEASREngine(
            computeMode: .cpuAndNeuralEngine,
            modelURL: installedModelURL,
            searchedModelPaths: [tmpDir.path],
            loadEagerly: true,
            idleUnloadSeconds: .infinity
        )
        XCTAssertTrue(infiniteIdleEngine.isModelLoaded)
        infiniteIdleEngine.unloadModel()
        XCTAssertFalse(infiniteIdleEngine.isModelLoaded)
    }

    func testSnippetsVaultCRUDPlaintextAndOwoeToggleCleanupAndSymlinkFailClosed() throws {
        let tmpRoot = makeTempDir("vault-snippets")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let keyStore = InMemoryKeyStore()

        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: keyStore)
        XCTAssertEqual(try vault.listSnippets(), [])
        XCTAssertEqual(vault.countSnippets(), 0)

        let plain = SpeakSnippetRecord(
            id: "snip-email",
            trigger: "my email",
            expansion: "ada@example.com",
            enabled: true,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000
        )
        let plainURL = try vault.upsertSnippet(plain)
        XCTAssertEqual(plainURL.pathExtension, "json")
        XCTAssertEqual(filePermissions(plainURL.path), 0o600)
        XCTAssertEqual(filePermissions(plainURL.deletingLastPathComponent().path), 0o700)
        XCTAssertEqual(try vault.readSnippet(id: "snip-email"), plain)
        XCTAssertEqual(try vault.listSnippets(), [plain])
        XCTAssertEqual(vault.countSnippets(), 1)

        // Toggle encryption on -> re-upsert writes .owoe with AAD "snippet:<id>" and removes legacy .json sibling.
        vault.setEncryptionEnabled(true)
        let updated = SpeakSnippetRecord(
            id: "snip-email",
            trigger: "my email",
            expansion: "secret-ada@example.com",
            enabled: true,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_005_000
        )
        let owoeURL = try vault.upsertSnippet(updated)
        XCTAssertEqual(owoeURL.pathExtension, "owoe")
        XCTAssertEqual(filePermissions(owoeURL.path), 0o600)
        XCTAssertFalse(FileManager.default.fileExists(atPath: plainURL.path))

        let rawEnvelope = try Data(contentsOf: owoeURL)
        XCTAssertEqual(rawEnvelope.prefix(4), Data("OWOE".utf8))
        XCTAssertFalse(String(decoding: rawEnvelope, as: UTF8.self).contains("secret-ada"))
        let key = try XCTUnwrap(try keyStore.loadMasterKey())
        XCTAssertNoThrow(try OwoeCipher.decrypt(envelope: rawEnvelope, recordID: "snippet:snip-email", keyData: key))
        XCTAssertThrowsError(try OwoeCipher.decrypt(envelope: rawEnvelope, recordID: "snippet:wrong-id", keyData: key))
        XCTAssertEqual(try vault.readSnippet(id: "snip-email"), updated)

        // Toggle encryption back off -> re-upsert writes .json and removes .owoe sibling.
        vault.setEncryptionEnabled(false)
        let plainAgainURL = try vault.upsertSnippet(plain)
        XCTAssertEqual(plainAgainURL.pathExtension, "json")
        XCTAssertFalse(FileManager.default.fileExists(atPath: owoeURL.path))
        XCTAssertEqual(try vault.readSnippet(id: "snip-email"), plain)

        // Delete removes cleanly and returns false on second delete.
        XCTAssertTrue(try vault.deleteSnippet(id: "snip-email"))
        XCTAssertFalse(try vault.deleteSnippet(id: "snip-email"))
        XCTAssertEqual(vault.countSnippets(), 0)
        XCTAssertThrowsError(try vault.readSnippet(id: "snip-email")) { err in
            XCTAssertEqual(err as? OwoeVaultError, .recordNotFound("snip-email"))
        }

        // Symlink & traversal IDs fail closed.
        let brokenLink = plainURL.deletingLastPathComponent().appendingPathComponent("bad-link.owoe")
        try FileManager.default.createSymbolicLink(atPath: brokenLink.path, withDestinationPath: "/nonexistent/snippet")
        XCTAssertThrowsError(try vault.readSnippet(id: "bad-link")) { err in
            guard case OwoeVaultError.symlinkRefused = err else {
                return XCTFail("expected symlinkRefused, got \(err)")
            }
        }
        XCTAssertThrowsError(try vault.listSnippets())
        XCTAssertThrowsError(try vault.readSnippet(id: "../escape"))
    }

    func testExpandSnippetsCaseInsensitiveLongestFirstBoundariesAndControllerIntegration() throws {
        let snippets = [
            SpeakSnippetRecord(id: "s1", trigger: "email", expansion: "short@example.com", enabled: true, created_at_ms: 1, updated_at_ms: 1),
            SpeakSnippetRecord(id: "s2", trigger: "my email", expansion: "ada@example.com", enabled: true, created_at_ms: 2, updated_at_ms: 2),
            SpeakSnippetRecord(id: "s3", trigger: "disabled phrase", expansion: "NEVER", enabled: false, created_at_ms: 3, updated_at_ms: 3),
            SpeakSnippetRecord(id: "s4", trigger: "cal link", expansion: "https://cal.example/cal link", enabled: true, created_at_ms: 4, updated_at_ms: 4),
        ]

        // Longest trigger wins over shorter suffix, case-insensitive, punctuation boundary respected, substring inside word untouched.
        let expanded = expandSnippets(
            in: "Send to MY EMAIL, not emailing, keep disabled phrase, and share Cal Link!",
            snippets: snippets
        )
        XCTAssertEqual(
            expanded,
            "Send to ada@example.com, not emailing, keep disabled phrase, and share https://cal.example/cal link!"
        )

        // Controller dictation stop applies enabled snippets automatically (and meetings do not).
        let tmpRoot = makeTempDir("vault-expand-ctrl")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let clock = ManualSpeakClock(initialMs: 1_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        for snip in snippets {
            try vault.upsertSnippet(snip)
        }
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: FixtureASREngine(transcript: "Reach me at My Email please"),
            clock: clock
        )

        _ = try controller.startDictation(activeTarget: "Editor")
        let samples = (0..<1_600).map { Float(sin(Double($0) * 0.15) * 0.4) }
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        let dictRec = try controller.stopDictation()
        XCTAssertEqual(dictRec.text, "Reach me at ada@example.com please.")

        // Meeting transcript stays verbatim without dictation snippet expansion.
        _ = try controller.startMeeting(title: "Design Sync")
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        let mtgRec = try controller.stopMeeting()
        XCTAssertEqual(mtgRec.text, "Reach me at My Email please")
    }

    func testMeetingDeleteAndSnippetRPCsAndMetadataOnlyStatusCounts() throws {
        let tmpRoot = makeTempDir("vault-rpc-counts")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let clock = ManualSpeakClock(initialMs: 1_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let publishedStates = LockedStatePublishList()
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: FixtureASREngine(transcript: "SUPER_SECRET_TRANSCRIPT_BODY"),
            clock: clock,
            statePublisher: { publishedStates.append($0) }
        )

        // Snippet upsert, list, read, update (preserving created_at_ms), delete via handleServiceCall.
        let upserted = try controller.handleServiceCall(
            command: "speak.snippet_upsert",
            arguments: [
                "id": .string("snip-1"),
                "trigger": .string("SECRET_TRIGGER_PHRASE"),
                "expansion": .string("SUPER_SECRET_EXPANSION_BODY"),
                "enabled": .bool(true),
            ]
        )
        let createdMs = try XCTUnwrap(upserted["created_at_ms"]?.intValue)
        XCTAssertEqual(upserted["id"]?.stringValue, "snip-1")
        XCTAssertEqual(upserted["trigger"]?.stringValue, "SECRET_TRIGGER_PHRASE")

        let listed = try controller.handleServiceCall(command: "speak.snippet_list", arguments: [:])
        XCTAssertEqual(listed["snippets"]?.arrayValue?.count, 1)

        let readSnip = try controller.handleServiceCall(command: "speak.snippet_read", arguments: ["id": .string("snip-1")])
        XCTAssertEqual(readSnip["expansion"]?.stringValue, "SUPER_SECRET_EXPANSION_BODY")

        let updatedSnip = try controller.handleServiceCall(
            command: "speak.snippet_upsert",
            arguments: [
                "id": .string("snip-1"),
                "trigger": .string("SECRET_TRIGGER_PHRASE"),
                "expansion": .string("UPDATED_SECRET_EXPANSION"),
                "enabled": .bool(false),
            ]
        )
        XCTAssertEqual(updatedSnip["created_at_ms"]?.intValue, createdMs)
        XCTAssertEqual(updatedSnip["enabled"]?.boolValue, false)

        // Dictation + Meeting creation, status counts, and meeting_delete.
        _ = try controller.handleServiceCall(
            command: "speak.dictation_write",
            arguments: ["id": .string("dict-1"), "text": .string("SUPER_SECRET_DICTATION")]
        )
        let mtgStart = try controller.handleServiceCall(command: "speak.meeting_start", arguments: ["title": .string("Weekly")])
        let mtgID = try XCTUnwrap(mtgStart["id"]?.stringValue)

        let midStatus = try controller.handleServiceCall(command: "speak.status", arguments: [:])
        XCTAssertEqual(midStatus["active_meeting_id"]?.stringValue, mtgID)
        XCTAssertEqual(midStatus["dictation_count"]?.intValue, 1)
        XCTAssertEqual(midStatus["snippet_count"]?.intValue, 1)

        _ = try controller.handleServiceCall(command: "speak.meeting_stop", arguments: ["override_text": .string("SUPER_SECRET_MEETING")])
        let postStopStatus = try controller.handleServiceCall(command: "speak.status", arguments: [:])
        XCTAssertEqual(postStopStatus["meeting_count"]?.intValue, 1)
        XCTAssertEqual(postStopStatus["active_meeting_id"], .null)

        // Verify StateTable payloads and speak.status NEVER leak raw transcript or snippet text.
        let statusEncoded = String(decoding: try JSONValue.object(postStopStatus).encodeUTF8(), as: UTF8.self)
        XCTAssertFalse(statusEncoded.contains("SUPER_SECRET"))
        XCTAssertFalse(statusEncoded.contains("SECRET_TRIGGER"))
        let lastState = try XCTUnwrap(publishedStates.items.last)
        XCTAssertEqual(lastState.payload["dictation_count"]?.intValue, 1)
        XCTAssertEqual(lastState.payload["meeting_count"]?.intValue, 1)
        XCTAssertEqual(lastState.payload["snippet_count"]?.intValue, 1)
        let stateEncoded = String(decoding: try JSONValue.object(lastState.payload).encodeUTF8(), as: UTF8.self)
        XCTAssertFalse(stateEncoded.contains("SUPER_SECRET"))
        XCTAssertFalse(stateEncoded.contains("SECRET_TRIGGER"))

        // Delete meeting + snippet via RPCs and verify counts drop to 0.
        let delMtg = try controller.handleServiceCall(command: "speak.meeting_delete", arguments: ["id": .string(mtgID)])
        XCTAssertEqual(delMtg["deleted"]?.boolValue, true)
        XCTAssertEqual(delMtg["id"]?.stringValue, mtgID)

        let delSnip = try controller.handleServiceCall(command: "speak.snippet_delete", arguments: ["id": .string("snip-1")])
        XCTAssertEqual(delSnip["deleted"]?.boolValue, true)

        let finalStatus = try controller.handleServiceCall(command: "speak.status", arguments: [:])
        XCTAssertEqual(finalStatus["meeting_count"]?.intValue, 0)
        XCTAssertEqual(finalStatus["snippet_count"]?.intValue, 0)
        XCTAssertEqual(finalStatus["dictation_count"]?.intValue, 1)
    }

    func testSlowHwDrawNeverBlocksAudioDeliveryQueueOrStopDictation() throws {
        let tmpRoot = makeTempDir("vault-slow-hw-draw")
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let clock = ManualSpeakClock(initialMs: 1_000)
        let broker = BlockingDrawHardwareOverlayBroker()
        let coordinator = HardMuteCoordinator(broker: broker, clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        let audio = DelayedStopFixtureAudioSource(stopDelaySeconds: 0.06)
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: FixtureASREngine(transcript: "fast finish"),
            clock: clock
        )

        let transcribingSeen = DispatchSemaphore(value: 0)
        let orderEvents = LockedTextList()
        audio.onStopCaptureEntered = {
            let stateAtStopStart = controller.currentState
            orderEvents.append("stopCapture:\(stateAtStopStart.kindName)")
        }
        broker.onReleaseCalled = {
            orderEvents.append("leaseRelease:\(controller.currentState.kindName)")
        }
        controller.onStateChange = { state in
            if case .transcribing = state {
                orderEvents.append("onStateChange:transcribing")
                transcribingSeen.signal()
            }
        }

        let startT0 = Date()
        _ = try controller.startDictation(activeTarget: "Editor")
        let startElapsed = Date().timeIntervalSince(startT0)
        XCTAssertLessThan(startElapsed, 0.100, "startDictation must not block on slow hw.draw")
        // Synchronize on draw #1 blocking in-flight so subsequent frames exercise real coalescing + stop fencing.
        XCTAssertEqual(broker.waitForDrawEntered(timeout: 1.0), .success, "initial hw.draw must enter background drawer")

        let speech = (0..<1_600).map { Float(sin(Double($0) * 0.15) * 0.4) }
        let deliveryT0 = Date()
        for i in 0..<20 {
            clock.advance(byMs: 40)
            audio.feed(frame: AudioFrame(samples: speech, sampleRateHz: 16_000))
            if i % 4 == 0 {
                try controller.tick()
            }
        }
        let deliveryElapsed = Date().timeIntervalSince(deliveryT0)
        XCTAssertLessThan(deliveryElapsed, 0.150, "20 audio frames + tick() must never block behind slow hw.draw (took \(deliveryElapsed)s)")

        let stopT0 = Date()
        let record = try controller.stopDictation(overrideText: "instant stop")
        let stopElapsed = Date().timeIntervalSince(stopT0)
        XCTAssertEqual(record.text, "instant stop.")
        XCTAssertEqual(transcribingSeen.wait(timeout: .now() + 0.5), .success)
        XCTAssertLessThan(stopElapsed, 0.500, "stopDictation must not block behind in-flight hw.draw (took \(stopElapsed)s)")

        let events = orderEvents.items
        XCTAssertEqual(events.first, "onStateChange:transcribing", "pill must receive .transcribing before stopCapture/leaseRelease: \(events)")
        XCTAssertTrue(events.contains("stopCapture:transcribing"), "controller state must already be .transcribing when stopCapture runs: \(events)")
        XCTAssertTrue(events.contains("leaseRelease:transcribing"), "controller state must already be .transcribing when lease_release runs: \(events)")

        broker.unblockDraws()
        controller.drainPendingOverlayDraws()
        XCTAssertEqual(broker.drawAttempts, 1, "coalescing + stop fence must drop all 20 queued frames while draw #1 blocked")
    }

    private func makeMinimalTranscriptMLModelProto(predictedText: String) -> Data {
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

        // CoreML Model spec v1: Float32 multiArray input "audio_samples" [4] -> String output "text" via GLMClassifier.
        let arrayType = varintField(1, 4) + varintField(2, 65_568)
        let inputDesc = strField(1, "audio_samples") + lenDelim(3, lenDelim(5, arrayType))
        let outputDesc = strField(1, "text") + lenDelim(3, lenDelim(3, Data()))
        let modelDesc = lenDelim(1, inputDesc) + lenDelim(10, outputDesc) + strField(11, "text")

        let weightRow = doubleField(1, 0.0) + doubleField(1, 0.0) + doubleField(1, 0.0) + doubleField(1, 0.0)
        let classLabels = strField(1, "silence") + strField(1, predictedText)
        let glmClassifier = lenDelim(1, weightRow) + doubleField(2, 5.0) + lenDelim(100, classLabels)

        return varintField(1, 1) + lenDelim(2, modelDesc) + lenDelim(400, glmClassifier)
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

private final class StubOwoCtlTransport: OwoSpeakRPCTransport {
    let reply: [String: JSONValue]
    init(reply: [String: JSONValue]) { self.reply = reply }
    func sendRequest(method: String, params: [String: JSONValue]) throws -> [String: JSONValue] { reply }
}

private final class TrackingRPCTransport: OwoSpeakRPCTransport, @unchecked Sendable {
    private let lock = NSLock()
    private let failStatePublish: Bool
    private var _calledActions: [String] = []

    init(failStatePublish: Bool) {
        self.failStatePublish = failStatePublish
    }

    var calledActions: [String] { lock.withLock { _calledActions } }

    func sendRequest(method: String, params: [String: JSONValue]) throws -> [String: JSONValue] {
        if method == "state.publish" {
            if failStatePublish {
                throw OwoCtlError.remoteError(ErrorObject(
                    code: .unavailable,
                    message: "StateTable rejected speak.audio_mute",
                    retryable: true
                ))
            }
            return ["ok": .bool(true)]
        }
        if method == "service.call", let action = params["action"]?.stringValue {
            lock.withLock { _calledActions.append(action) }
            if action == "lease_acquire" {
                return [
                    "lease_id": .string("lease-failclosed-1"),
                    "tier": .int(3),
                    "tier_name": .string("overlay"),
                    "audio_policy": .string("mute"),
                    "audio_muted": .bool(true),
                    "ttl_ms": .int(30_000),
                ]
            }
            return ["ok": .bool(true)]
        }
        return ["ok": .bool(true)]
    }
}

private final class LockedStatePublishList: @unchecked Sendable {
    private let lock = NSLock()
    private var _items: [StatePublishParams] = []
    var items: [StatePublishParams] { lock.withLock { _items } }
    func append(_ item: StatePublishParams) { lock.withLock { _items.append(item) } }
}

final class MockHardwareOverlayBroker: HardwareOverlayBroker, @unchecked Sendable {
    struct State: Sendable {
        var activeLeaseID: String?
        var muxMuted = false
        var hwMuted = false
        var renewCount = 0
        var drawCallCount = 0
        var lastPublishedMuted: Bool?
    }

    private let lock = NSLock()
    private var _state = State()
    var failLease = false
    var failRenew = false
    var failMuxMute = false
    var failHWMute = false

    var state: State {
        lock.withLock { _state }
    }

    func acquireOverlayLease(
        config: OverlayLeaseConfig,
        title: String,
        activeTarget: String?,
        nowMs: UInt64,
        context: CallContext?
    ) throws -> ActiveOverlayLease {
        if failLease {
            throw HardMuteError.leaseAcquisitionFailed("injected failure")
        }
        let lease = ActiveOverlayLease(
            leaseId: "mock-lease-\(nowMs)",
            tier: config.tier,
            layer: config.layer,
            audioPolicy: config.audioPolicy,
            acquiredAtMs: nowMs,
            ttlMs: config.ttlMs
        )
        lock.withLock { _state.activeLeaseID = lease.leaseId }
        return lease
    }

    func renewOverlayLease(
        leaseId: String,
        config: OverlayLeaseConfig,
        nowMs: UInt64,
        context: CallContext?
    ) throws -> ActiveOverlayLease {
        if failRenew {
            throw HardMuteError.leaseAcquisitionFailed("injected renew failure")
        }
        lock.withLock { _state.renewCount += 1 }
        return ActiveOverlayLease(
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
            if _state.activeLeaseID == leaseId {
                _state.activeLeaseID = nil
            }
        }
    }

    func drawOverlay(leaseId: String, commands: [[String: JSONValue]]) throws {
        lock.withLock {
            if _state.activeLeaseID == leaseId, !commands.isEmpty {
                _state.drawCallCount += 1
            }
        }
    }

    func setMuxHardMute(muted: Bool, reason: String, context: CallContext?) throws {
        if muted && failMuxMute {
            throw HardMuteError.hardMuteEnforcementFailed(target: "mux", reason: "injected failure")
        }
        lock.withLock { _state.muxMuted = muted }
    }

    func setHardwareHardMute(muted: Bool, reason: String, context: CallContext?) throws {
        if muted && failHWMute {
            throw HardMuteError.hardMuteEnforcementFailed(target: "hw", reason: "injected failure")
        }
        lock.withLock { _state.hwMuted = muted }
    }

    func publishAudioMuteState(muted: Bool, reason: String, leaseId: String?) throws {
        lock.withLock { _state.lastPublishedMuted = muted }
    }
}

private final class FixedRateAudioCaptureSource: AudioCaptureSource, @unchecked Sendable {
    let lastCapturedSampleRateHz: Int
    private let samples: [Float]

    init(sampleRateHz: Int, samples: [Float]) {
        self.lastCapturedSampleRateHz = sampleRateHz
        self.samples = samples
    }

    func startCapture(onFrame: @escaping @Sendable (AudioFrame) -> Void) throws {}
    func stopCapture() -> [Float] { samples }
}

private final class SpyASREngine: ASREngine, @unchecked Sendable {
    let computeUnitsName = "spyANE"
    private let lock = NSLock()
    private let transcript: String
    private var _lastSampleRateHz: Int = 0
    private var _lastSampleCount: Int = 0

    init(transcript: String) {
        self.transcript = transcript
    }

    var lastSampleRateHz: Int { lock.withLock { _lastSampleRateHz } }
    var lastSampleCount: Int { lock.withLock { _lastSampleCount } }

    func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        lock.withLock {
            _lastSampleRateHz = sampleRateHz
            _lastSampleCount = samples.count
        }
        return TranscriptionResult(text: transcript, language: language, computeUnits: computeUnitsName, confidence: 1.0)
    }
}

private final class LockedTextList: @unchecked Sendable {
    private let lock = NSLock()
    private var _items: [String] = []
    var items: [String] { lock.withLock { _items } }
    func append(_ value: String) { lock.withLock { _items.append(value) } }
}

private final class ConfigurableHwRPCTransport: OwoSpeakRPCTransport, @unchecked Sendable {
    private let lock = NSLock()
    private let leaseError: Error?
    private var _calledActions: [String] = []
    private var _publishedMutes: [Bool] = []

    init(leaseError: Error?) {
        self.leaseError = leaseError
    }

    var calledActions: [String] { lock.withLock { _calledActions } }
    var publishedMutes: [Bool] { lock.withLock { _publishedMutes } }

    func sendRequest(method: String, params: [String: JSONValue]) throws -> [String: JSONValue] {
        if method == "state.publish" {
            if let muted = params["payload"]?.objectValue?["muted"]?.boolValue {
                lock.withLock { _publishedMutes.append(muted) }
            }
            return ["ok": .bool(true)]
        }
        if method == "service.call", let action = params["action"]?.stringValue {
            lock.withLock { _calledActions.append(action) }
            if action == "lease_acquire", let leaseError {
                throw leaseError
            }
            return ["ok": .bool(true)]
        }
        return ["ok": .bool(true)]
    }
}

private final class BlockingDrawHardwareOverlayBroker: HardwareOverlayBroker, @unchecked Sendable {
    private let lock = NSLock()
    private let drawEntered = DispatchSemaphore(value: 0)
    private let gate = DispatchSemaphore(value: 0)
    private var unblocked = false
    private var _drawAttempts = 0
    var onReleaseCalled: (@Sendable () -> Void)?

    var drawAttempts: Int { lock.withLock { _drawAttempts } }

    func waitForDrawEntered(timeout: TimeInterval) -> DispatchTimeoutResult {
        drawEntered.wait(timeout: .now() + timeout)
    }

    func unblockDraws() {
        lock.withLock { unblocked = true }
        for _ in 0..<32 { gate.signal() }
    }

    func acquireOverlayLease(
        config: OverlayLeaseConfig,
        title: String,
        activeTarget: String?,
        nowMs: UInt64,
        context: CallContext?
    ) throws -> ActiveOverlayLease {
        ActiveOverlayLease(
            leaseId: "blocking-draw-lease",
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

    func releaseOverlayLease(leaseId: String, owner: String) throws {
        onReleaseCalled?()
    }

    func drawOverlay(leaseId: String, commands: [[String: JSONValue]]) throws {
        let shouldWait = lock.withLock { () -> Bool in
            _drawAttempts += 1
            return !unblocked
        }
        drawEntered.signal()
        if shouldWait {
            _ = gate.wait(timeout: .now() + 2.0)
        }
    }

    func setMuxHardMute(muted: Bool, reason: String, context: CallContext?) throws {}
    func setHardwareHardMute(muted: Bool, reason: String, context: CallContext?) throws {}
    func publishAudioMuteState(muted: Bool, reason: String, leaseId: String?) throws {}
}

private final class DelayedStopFixtureAudioSource: AudioCaptureSource, @unchecked Sendable {
    private let lock = NSLock()
    private let stopDelaySeconds: TimeInterval
    private var callback: (@Sendable (AudioFrame) -> Void)?
    private var samples: [Float] = []
    private var sampleRateHz: Int = 16_000
    var onStopCaptureEntered: (@Sendable () -> Void)?

    init(stopDelaySeconds: TimeInterval) {
        self.stopDelaySeconds = stopDelaySeconds
    }

    var lastCapturedSampleRateHz: Int { lock.withLock { sampleRateHz } }

    func startCapture(onFrame: @escaping @Sendable (AudioFrame) -> Void) throws {
        lock.withLock {
            samples.removeAll(keepingCapacity: true)
            callback = onFrame
        }
    }

    func feed(frame: AudioFrame) {
        let cb = lock.withLock { () -> (@Sendable (AudioFrame) -> Void)? in
            samples.append(contentsOf: frame.samples)
            sampleRateHz = frame.sampleRateHz
            return callback
        }
        cb?(frame)
    }

    func stopCapture() -> [Float] {
        onStopCaptureEntered?()
        Thread.sleep(forTimeInterval: stopDelaySeconds)
        return lock.withLock {
            callback = nil
            return samples
        }
    }
}
