import AppKit
import Darwin
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
@testable import SpeakSkin
import XCTest

final class PermissionsSigningReconnectTests: XCTestCase {
    private func makeTempDir(_ prefix: String) throws -> URL {
        let dir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    private func repoRootURL() -> URL {
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
    }

    // MARK: - 1. Action-Time Mic + Speech Pre-flight & 60s PendingUserAction Auto-Resume

    func testActionTimeMicSpeechPreflightAutoResumesOnPromptGrantAndOnReturnWithinTTL() {
        let clock = ManualSpeakClock(initialMs: 10_000)
        let backend = MockPermissionBackend(
            microphone: .notDetermined,
            speech: .notDetermined,
            accessibility: .denied,
            camera: .notDetermined
        )
        let executed = LockedArray<PendingUserAction>()
        let errors = LockedArray<String>()
        let settingsOpened = LockedCounter()
        let changedCount = LockedCounter()

        let guardEngine = SpeakPermissions(
            adapter: backend,
            cameraExtension: StaticCameraExtensionPort(),
            guiCapable: true,
            clock: clock,
            activateAppForPrompt: { backend.activateAppForPrompt() },
            onOpenSettingsTab: { settingsOpened.increment() },
            onExecuteAction: { executed.append($0) },
            onPermissionError: { errors.append($0) },
            onPermissionsChanged: { changedCount.increment() }
        )

        // 1. Both notDetermined -> activates .accessory app, prompts Mic then Speech sequentially, auto-resumes on grant.
        let startedImmediately = guardEngine.runOrRequestAudio(
            for: .startDictation(activeTarget: "hotkey:cmd_shift_d", language: "en-US")
        )
        XCTAssertFalse(startedImmediately)
        XCTAssertEqual(backend.activateCount, 1)
        XCTAssertEqual(backend.micPromptCount, 1)
        XCTAssertEqual(backend.speechPromptCount, 0)
        XCTAssertEqual(executed.items, [])
        XCTAssertEqual(guardEngine.pendingAction, .startDictation(activeTarget: "hotkey:cmd_shift_d", language: "en-US"))

        // Second tap while prompt is in flight must NOT trigger denial or duplicate prompt.
        XCTAssertFalse(guardEngine.runOrRequestAudio(
            for: .startDictation(activeTarget: "hotkey:cmd_shift_d", language: "en-US")
        ))
        XCTAssertEqual(backend.micPromptCount, 1)
        XCTAssertEqual(settingsOpened.value, 0)
        XCTAssertTrue(errors.items.isEmpty)

        // Grant Mic -> triggers Speech prompt next.
        backend.completeMicPrompt(with: .granted)
        XCTAssertEqual(backend.speechPromptCount, 1)
        XCTAssertEqual(backend.activateCount, 2)
        XCTAssertEqual(executed.items, [])

        // Grant Speech -> auto-resumes immediately within 60s TTL.
        clock.advance(byMs: 4_000)
        backend.completeSpeechPrompt(with: .granted)
        XCTAssertEqual(executed.items, [.startDictation(activeTarget: "hotkey:cmd_shift_d", language: "en-US")])
        XCTAssertNil(guardEngine.pendingAction)
        XCTAssertEqual(settingsOpened.value, 0)

        // 2. Denied Mic -> opens Studio Settings + Privacy_Microphone, auto-resumes on didBecomeActive within 60s TTL.
        backend.set(microphone: .denied, speech: .granted)
        let startedDenied = guardEngine.runOrRequestAudio(
            for: .startMeeting(title: "Local Meeting", language: "en-US")
        )
        XCTAssertFalse(startedDenied)
        XCTAssertEqual(settingsOpened.value, 1)
        XCTAssertEqual(backend.openedSettingsURLs.last, SpeakSetupTarget.microphone.settingsURL)
        XCTAssertFalse(errors.items.isEmpty)
        XCTAssertEqual(guardEngine.pendingAction, .startMeeting(title: "Local Meeting", language: "en-US"))

        clock.advance(byMs: 59_000)
        backend.set(microphone: .granted, speech: .granted)
        XCTAssertTrue(guardEngine.recheckAndResumeIfReady())
        XCTAssertEqual(executed.items.last, .startMeeting(title: "Local Meeting", language: "en-US"))
        XCTAssertNil(guardEngine.pendingAction)

        // 3. Denied Speech -> expires after 60s TTL and must NOT auto-resume stale action.
        backend.set(microphone: .granted, speech: .denied)
        _ = guardEngine.runOrRequestAudio(
            for: .toggleDictation(activeTarget: "pill:status_badge", language: "en-US")
        )
        XCTAssertEqual(backend.openedSettingsURLs.last, SpeakSetupTarget.speech.settingsURL)

        clock.advance(byMs: SpeakPermissions.defaultResumeTTLMs + 1)
        backend.set(microphone: .granted, speech: .granted)
        XCTAssertFalse(guardEngine.recheckAndResumeIfReady())
        XCTAssertEqual(executed.items.count, 2)
        XCTAssertGreaterThan(changedCount.value, 0)
    }

    // MARK: - 2. Accessibility Live CGEventTap Upgrade & Auto-Paste Guidance

    @MainActor
    func testLiveHotkeyMonitorUpgradesFromNSEventFallbackToCGEventTapOnTrust() {
        final class Box {
            var trusted = false
            var fallbackInstalled = 0
            var fallbackTornDown = 0
            var tapInstallAttempts = 0
        }
        let box = Box()

        let monitor = LiveHotkeyMonitor(
            trustChecker: { box.trusted },
            eventTapInstaller: {
                box.tapInstallAttempts += 1
                return box.trusted
            },
            fallbackInstaller: { box.fallbackInstalled += 1 },
            fallbackTeardown: { box.fallbackTornDown += 1 }
        )

        var warnings: [String] = []
        let usedTapInitially = monitor.start(
            onEvent: { _ in false },
            onFallbackWarning: { warnings.append($0) }
        )
        XCTAssertFalse(usedTapInitially)
        XCTAssertFalse(monitor.isUsingEventTap)
        XCTAssertEqual(box.fallbackInstalled, 1)
        XCTAssertEqual(warnings.count, 1)

        // Still untrusted -> upgrade returns false and keeps NSEvent fallback alive.
        XCTAssertFalse(monitor.upgradeToEventTapIfTrusted())
        XCTAssertFalse(monitor.isUsingEventTap)
        XCTAssertEqual(box.fallbackTornDown, 0)

        // Grant Accessibility trust -> live upgrade tears down NSEvent fallback and installs CGEventTap.
        box.trusted = true
        XCTAssertTrue(monitor.upgradeToEventTapIfTrusted())
        XCTAssertTrue(monitor.isUsingEventTap)
        XCTAssertEqual(box.fallbackTornDown, 1)
        XCTAssertEqual(box.tapInstallAttempts, 2)

        // Second call is idempotent.
        XCTAssertFalse(monitor.upgradeToEventTapIfTrusted())
        XCTAssertTrue(monitor.isUsingEventTap)
        monitor.stop()
    }

    func testAutoPasteAccessibilityPromptRunsOncePerSessionAndCameraPromptsOnToggleOrSubscriber() {
        let backend = MockPermissionBackend(
            microphone: .granted,
            speech: .granted,
            accessibility: .denied,
            camera: .notDetermined
        )
        let settingsOpened = LockedCounter()
        let cameraGrantedCallbacks = LockedCounter()
        let guardEngine = SpeakPermissions(
            adapter: backend,
            cameraExtension: StaticCameraExtensionPort(),
            guiCapable: true,
            clock: ManualSpeakClock(initialMs: 1_000),
            activateAppForPrompt: { backend.activateAppForPrompt() },
            onOpenSettingsTab: { settingsOpened.increment() },
            onExecuteAction: { _ in }
        )

        // Auto-Paste missing Accessibility -> prompts once with prompt: true, never spams on 2nd call.
        XCTAssertFalse(guardEngine.checkAutoPasteAccessibility(isInteractive: true))
        XCTAssertEqual(backend.accessibilityPromptFlags, [true])
        XCTAssertEqual(settingsOpened.value, 1)

        XCTAssertFalse(guardEngine.checkAutoPasteAccessibility(isInteractive: true))
        XCTAssertEqual(backend.accessibilityPromptFlags, [true])

        // Camera notDetermined -> prompts and invokes onGranted callback when user approves.
        XCTAssertFalse(guardEngine.ensureCameraAccessForOverlay(isExternalSubscriber: false) {
            cameraGrantedCallbacks.increment()
        })
        XCTAssertEqual(backend.cameraPromptCount, 1)
        backend.completeCameraPrompt(with: .granted)
        XCTAssertEqual(cameraGrantedCallbacks.value, 1)

        // Camera denied + external CMIO subscriber -> opens Settings + Privacy_Camera once (debounced).
        backend.set(camera: .denied)
        XCTAssertFalse(guardEngine.ensureCameraAccessForOverlay(isExternalSubscriber: true))
        XCTAssertEqual(backend.openedSettingsURLs.last, SpeakSetupTarget.camera.settingsURL)
        let openedAfterFirst = backend.openedSettingsURLs.count
        XCTAssertFalse(guardEngine.ensureCameraAccessForOverlay(isExternalSubscriber: true))
        XCTAssertEqual(backend.openedSettingsURLs.count, openedAfterFirst)
    }

    // MARK: - 3. Error Auto-Reset (5s) + Human-Readable Pill & Studio Errors

    @MainActor
    func testErrorAutoResetsAfter5SecondsCancelsOnNextActionAndRendersHumanReadableLabels() throws {
        let timerClock = ManualSpeakClock(initialMs: 1_000)
        let fakeScheduler = FakeSpeakTimerScheduler()
        let resetCounter = LockedCounter()
        let timers = SpeakLifecycleTimerController(
            clock: timerClock,
            scheduler: fakeScheduler,
            doneResetDelayMs: 1_800,
            errorResetDelayMs: 5_000,
            onListeningTick: {},
            onResetTerminalState: { resetCounter.increment() }
        )

        timers.syncState(.error(code: .audioCaptureFailed, plainMessage: "Mic unavailable"))
        XCTAssertTrue(timers.hasPendingTerminalReset)
        XCTAssertEqual(fakeScheduler.oneShotEntries.count, 1)
        XCTAssertEqual(fakeScheduler.oneShotEntries[0].intervalMs, 5_000)

        // Firing the 5s timer triggers reset once clock reaches 5s.
        timerClock.advance(byMs: 5_000)
        fakeScheduler.oneShotEntries[0].fire()
        XCTAssertEqual(resetCounter.value, 1)
        XCTAssertFalse(timers.hasPendingTerminalReset)

        // Next action (.listening) cancels a pending .error auto-reset timer.
        timers.syncState(.error(code: .permissionDenied, plainMessage: "Permission needed"))
        XCTAssertEqual(fakeScheduler.oneShotEntries.count, 2)
        timers.syncState(.listening(rmsBands: [0.2], elapsedMs: 0, activeTarget: "test"))
        XCTAssertTrue(fakeScheduler.oneShotEntries[1].isCancelled)
        XCTAssertFalse(timers.hasPendingTerminalReset)
        timers.stop()

        // Pill skins render human-readable error strings (never raw snake_case error codes).
        let layout = SpeakSkinLayout()
        let errorState = SpeakState.error(code: .audioCaptureFailed, plainMessage: "Mic unavailable")
        let boringPrims = NativeMinimalSkin().renderPrimitives(state: errorState, layout: layout, phaseMs: 0)
        let boringTexts = boringPrims.compactMap { prim -> String? in
            if case .text(_, _, _, _, let text, _, _, _, _, _) = prim { return text }
            return nil
        }
        XCTAssertTrue(boringTexts.contains("Mic unavailable"), "got \(boringTexts)")
        XCTAssertFalse(boringTexts.contains(where: { $0.contains("audio_capture_failed") }))

        let funPrims = PixelBiomeSkin().renderPrimitives(state: errorState, layout: layout, phaseMs: 0)
        let funTexts = funPrims.compactMap { prim -> String? in
            if case .text(_, _, _, _, let text, _, _, _, _, _) = prim { return text }
            return nil
        }
        XCTAssertTrue(funTexts.contains("NO MIC"), "got \(funTexts)")
        XCTAssertFalse(funTexts.contains(where: { $0.contains("audio_capture_failed") }))

        // SpeakController.resetErrorToIdleIfNeeded transitions .error -> .idle cleanly.
        let tmpDir = try makeTempDir("owo-err-reset")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let vault = try SpeakVault(rootDirectory: tmpDir, encrypt: false, keyStore: InMemoryKeyStore())
        let clock = ManualSpeakClock(initialMs: 1_000)
        let controller = SpeakController(
            vault: vault,
            hardMute: HardMuteCoordinator(broker: StandaloneHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig()),
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        controller.surfaceError(code: .permissionDenied, plainMessage: "Microphone permission required.")
        XCTAssertEqual(controller.currentState.kindName, "error")
        XCTAssertTrue(controller.resetErrorToIdleIfNeeded())
        XCTAssertEqual(controller.currentState, .idle)
        XCTAssertFalse(controller.resetErrorToIdleIfNeeded())

        // Studio Store preserves state-driven .error message across selectTab(.settings) + refreshVault() and clears on .idle.
        let reg = SpeakSkinRegistry(initialSkin: "native-minimal")
        let disp = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: reg,
            injector: SpeakInputInjector(controller: controller, skinRegistry: reg)
        )
        let studioBackend = SpeakStudioControlBackend(
            initialSnapshot: SpeakStudioDaemonSnapshot(
                config: disp.latestConfig,
                theme: SpeakStudioThemeState(from: reg.currentSkin),
                permissions: SpeakPermissionsSnapshot(micGranted: false, speechGranted: true, accessibilityTrusted: false)
            ),
            serviceCall: { _, _ in [:] }
        )
        let store = SpeakStudioStore(backend: studioBackend, copiedFeedbackDurationNs: nil)
        store.apply(state: .error(code: .permissionDenied, plainMessage: "Microphone permission required — allow in Settings."), activeMeeting: nil)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackText, "Microphone permission required — allow in Settings.")
        store.selectTab(.settings)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackText, "Microphone permission required — allow in Settings.")
        store.apply(state: .idle, activeMeeting: nil)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .none)
    }

    // MARK: - 4. Unified StateTable `permissions` (schema_version: 1) + `speak.request_permission` + Alias

    func testPermissionsStateTableSchemaV1AndRequestPermissionWithSetupRequestAlias() throws {
        let tmpDir = try makeTempDir("owo-perms-rpc")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let vault = try SpeakVault(rootDirectory: tmpDir, encrypt: false, keyStore: InMemoryKeyStore())
        let clock = ManualSpeakClock(initialMs: 1_000)
        let published = LockedArray<StatePublishParams>()
        let controller = SpeakController(
            vault: vault,
            hardMute: HardMuteCoordinator(broker: StandaloneHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig()),
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: FixtureASREngine(),
            clock: clock,
            statePublisher: { published.append($0) }
        )
        let registry = SpeakSkinRegistry(initialSkin: "native-minimal")
        let injector = SpeakInputInjector(controller: controller, skinRegistry: registry)
        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: registry,
            injector: injector
        )

        // AbilityManifest advertises both canonical speak.request_permission and backward-compatible speak.setup_request.
        let manifest = SpeakController.buildAbilityManifest()
        try manifest.validate(forServiceID: SpeakConstants.serviceID)
        let commandNames = Set(manifest.commands.map(\.name))
        XCTAssertTrue(commandNames.contains("speak.request_permission"))
        XCTAssertTrue(commandNames.contains("speak.setup_request"))

        // Async extension completion stays pending until completion closure fires (OSSystemExtensionRequestDelegate parity).
        let adapter = FakeTccOsAdapter(
            accessibilityTrusted: false,
            postEventTrusted: false,
            microphone: .notDetermined,
            speech: .denied,
            camera: .granted,
            promptGrantsImmediately: true
        )
        let cameraPort = StaticCameraExtensionPort(
            snapshot: CameraExtensionSnapshot(extensionStatus: .notInstalled)
        )
        cameraPort.holdActivate = true
        dispatcher.permissions = dispatcher.makePermissions(
            adapter: adapter,
            cameraExtension: cameraPort,
            guiCapable: true,
            clock: clock
        )

        // Publish unified StateTable `permissions` (`schema_version: 1`)
        dispatcher.publishPermissionsSnapshot(guiCapable: true, watchingTargets: [.accessibility], checkedAtUnixMs: 1_700_000_000_000)
        let permPublish = try XCTUnwrap(published.items.last)
        XCTAssertEqual(permPublish.serviceId, "speak")
        XCTAssertEqual(permPublish.key, "permissions")
        XCTAssertEqual(permPublish.summaryState, .alert)
        XCTAssertEqual(permPublish.payload["schema_version"]?.intValue, 1)
        XCTAssertEqual(permPublish.payload["service_id"]?.stringValue, "speak")
        XCTAssertEqual(permPublish.payload["gui_capable"]?.boolValue, true)
        let items = try XCTUnwrap(permPublish.payload["items"]?.arrayValue)
        XCTAssertEqual(items.count, 5)
        let itemIDs = items.compactMap { $0.objectValue?["id"]?.stringValue }
        XCTAssertEqual(itemIDs, ["microphone", "speech", "accessibility", "camera", "camera_extension"])
        let encodedSize = try JSONValue.object(permPublish.payload).encodeUTF8().count
        XCTAssertLessThan(encodedSize, MAX_STATE_PAYLOAD_BYTES)

        // Canonical `speak.request_permission` prompts microphone and returns structured output.
        let micReply = try dispatcher.dispatchRequest(
            method: "speak.request_permission",
            params: ["permission": .string("microphone"), "mode": .string("auto")]
        )
        XCTAssertEqual(micReply["permission"]?.stringValue, "microphone")
        XCTAssertEqual(micReply["status"]?.stringValue, "granted")
        XCTAssertEqual(micReply["action_taken"]?.stringValue, "prompted")
        XCTAssertEqual(micReply["settings_url"]?.stringValue, SpeakSetupTarget.microphone.settingsURL)

        // `open_settings` mode on denied speech opens settings cleanly.
        let speechReply = try dispatcher.dispatchRequest(
            method: "speak.request_permission",
            params: ["permission": .string("speech"), "mode": .string("open_settings")]
        )
        XCTAssertEqual(speechReply["action_taken"]?.stringValue, "opened_settings")

        // `camera_extension` stays pending until delegate completion runs, and StateTable reflects watching=true.
        let extReply = try dispatcher.dispatchRequest(
            method: "speak.request_permission",
            params: ["permission": .string("camera_extension")]
        )
        XCTAssertEqual(extReply["action_taken"]?.stringValue, "activated")
        XCTAssertEqual(dispatcher.permissions?.pendingSetupTarget, .cameraExtension)
        let afterExtPublish = try XCTUnwrap(published.items.last)
        let afterExtItems = try XCTUnwrap(afterExtPublish.payload["items"]?.arrayValue)
        let extItem = try XCTUnwrap(afterExtItems.first { $0.objectValue?["id"]?.stringValue == "camera_extension" }?.objectValue)
        XCTAssertEqual(extItem["watching"]?.boolValue, true)
        let axItem = try XCTUnwrap(afterExtItems.first { $0.objectValue?["id"]?.stringValue == "accessibility" }?.objectValue)
        XCTAssertEqual(axItem["watching"]?.boolValue, true)
        XCTAssertThrowsError(try dispatcher.dispatchRequest(
            method: "speak.request_permission",
            params: ["permission": .string("speech"), "mode": .string("open_settings")]
        ))
        cameraPort.completeActivate()
        XCTAssertNil(dispatcher.permissions?.pendingSetupTarget)

        // mode == .prompt on unactivatable cameraExtension (camera not granted) returns "unavailable" (never opens Settings).
        let unready = SpeakPermissions(
            adapter: FakeTccOsAdapter(microphone: .granted, speech: .granted, camera: .notDetermined),
            cameraExtension: StaticCameraExtensionPort(snapshot: CameraExtensionSnapshot(extensionStatus: .notInstalled)),
            guiCapable: true,
            clock: clock
        )
        let unreadyReply = try unready.requestPermission(.cameraExtension, mode: .prompt)
        XCTAssertEqual(unreadyReply["action_taken"]?.stringValue, "unavailable")

        // Backward-compatible alias `speak.setup_request` still works cleanly.
        let aliasReply = try dispatcher.dispatchRequest(
            method: "speak.setup_request",
            params: ["target": .string("accessibility")]
        )
        XCTAssertEqual(aliasReply["requested"]?.stringValue, "accessibility")

        // Invalid permission / mode / extra keys fail closed.
        XCTAssertThrowsError(try dispatcher.dispatchRequest(
            method: "speak.request_permission",
            params: ["permission": .string("bogus")]
        ))
        XCTAssertThrowsError(try dispatcher.dispatchRequest(
            method: "speak.request_permission",
            params: ["permission": .string("microphone"), "mode": .string("invalid")]
        ))
        XCTAssertThrowsError(try dispatcher.dispatchRequest(
            method: "speak.request_permission",
            params: ["permission": .string("microphone"), "extra": .bool(true)]
        ))
    }

    // MARK: - 5. Single-Instance flock Lock, RMS Detach, DirWatcher, Recovery WAV & Transient Disconnect

    func testSingleInstanceFlockRejectsDuplicateAndReleasesCleanly() throws {
        let tmpDir = try makeTempDir("owo-flock")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let lockURL = InstanceLock.defaultLockURL(
            serviceId: SpeakConstants.serviceID,
            environment: ["OWO_HOME": tmpDir.path]
        )
        XCTAssertEqual(lockURL.lastPathComponent, "speak.lock")

        let first = try InstanceLock.acquire(at: lockURL, pid: 4242)
        defer { first.release() }

        var st = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(lockURL.path, &st), 0)
        XCTAssertEqual(st.st_mode & 0o777, 0o600)

        XCTAssertThrowsError(try InstanceLock.acquire(at: lockURL, pid: 4243)) { err in
            guard case InstanceLockError.alreadyRunning(let pid, _) = err else {
                return XCTFail("expected alreadyRunning, got \(err)")
            }
            XCTAssertEqual(pid, 4242)
        }

        first.release()
        let second = try InstanceLock.acquire(at: lockURL, pid: 4244)
        second.release()

        // Non-regular FIFO at lockURL must be rejected fail-closed (never hang Darwin.read).
        let fifoURL = tmpDir.appendingPathComponent("evil.fifo")
        XCTAssertEqual(Darwin.mkfifo(fifoURL.path, 0o600), 0)
        XCTAssertThrowsError(try InstanceLock.acquire(at: fifoURL, pid: 4245))

        // Symlink target must be rejected fail-closed.
        let realTarget = tmpDir.appendingPathComponent("real.lock")
        try Data().write(to: realTarget)
        let symLock = tmpDir.appendingPathComponent("sym.lock")
        try FileManager.default.createSymbolicLink(at: symLock, withDestinationURL: realTarget)
        XCTAssertThrowsError(try InstanceLock.acquire(at: symLock, pid: 4246))
    }

    func testDetachAllRmsStreamsPrevents32StreamCapLeakAndDirWatcherSignalsOnEvent() throws {
        let tmpDir = try makeTempDir("owo-rms-dir")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let vault = try SpeakVault(rootDirectory: tmpDir.appendingPathComponent("vault"), encrypt: false, keyStore: InMemoryKeyStore())
        let shmDir = tmpDir.appendingPathComponent("shm")
        let clock = ManualSpeakClock(initialMs: 1_000)
        let controller = SpeakController(
            vault: vault,
            hardMute: HardMuteCoordinator(broker: StandaloneHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig()),
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: FixtureASREngine(),
            clock: clock
        )

        for sid in UInt32(1)...UInt32(SpeakController.maxAttachedRmsStreams) {
            let (slot, _) = try RmsShmSlot.createUnlinked(in: shmDir)
            XCTAssertTrue(controller.attachRmsShmStream(streamID: sid, slot: slot))
        }
        XCTAssertEqual(controller.attachedRmsStreamCount, SpeakController.maxAttachedRmsStreams)
        let (extraSlot, _) = try RmsShmSlot.createUnlinked(in: shmDir)
        XCTAssertFalse(controller.attachRmsShmStream(streamID: 999, slot: extraSlot))

        // Detaching all streams frees all 32 slots so reconnects never leak.
        controller.detachAllRmsShmStreams()
        XCTAssertEqual(controller.attachedRmsStreamCount, 0)
        XCTAssertTrue(controller.attachRmsShmStream(streamID: 999, slot: extraSlot))
        XCTAssertEqual(controller.attachedRmsStreamCount, 1)

        // OwoKit.SocketDirectoryWatcher uses lazy .start() and fires immediately when a file appears in the watched directory.
        let sockPath = tmpDir.appendingPathComponent("owod.sock").path
        let dirEventFired = expectation(description: "dir watcher fires on file creation")
        let firedOnce = LockedCounter()
        let watcher = SocketDirectoryWatcher(socketPath: sockPath) {
            if firedOnce.incrementAndGet() == 1 {
                dirEventFired.fulfill()
            }
        }
        watcher.start()
        defer { watcher.stop() }
        try Data("wake".utf8).write(to: URL(fileURLWithPath: sockPath))
        wait(for: [dirEventFired], timeout: 2.0)

        // Direct-open ancestor walk-up + upgrade (eliminates fileExists TOCTOU when socket directory does not exist yet).
        let nestedDir = tmpDir.appendingPathComponent("nested-run", isDirectory: true)
        let nestedSockPath = nestedDir.appendingPathComponent("owod.sock").path
        let nestedCreatedFired = expectation(description: "dir watcher fires when nested socket dir is created")
        let nestedCount = LockedCounter()
        let nestedWatcher = SocketDirectoryWatcher(socketPath: nestedSockPath) {
            if nestedCount.incrementAndGet() == 1 {
                nestedCreatedFired.fulfill()
            }
        }
        nestedWatcher.start()
        defer { nestedWatcher.stop() }
        XCTAssertEqual(nestedWatcher.currentWatchedPath, tmpDir.standardizedFileURL.path)
        try FileManager.default.createDirectory(at: nestedDir, withIntermediateDirectories: true)
        wait(for: [nestedCreatedFired], timeout: 2.0)
        XCTAssertEqual(nestedWatcher.currentWatchedPath, nestedDir.standardizedFileURL.path)

        var machine = ReconnectMachine(seed: 7)
        _ = machine.onFailure()
        guard case .waitingBackoff = machine.state else {
            return XCTFail("expected waitingBackoff")
        }
        machine.onDirEvent()
        XCTAssertEqual(machine.state, .disconnected)
    }

    func testTransientDisconnectDegradesGracefullyAndHardLeaseFailureSavesRecoveryWav() throws {
        let tmpDir = try makeTempDir("owo-recovery-disconnect")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let vault = try SpeakVault(rootDirectory: tmpDir, encrypt: false, keyStore: InMemoryKeyStore())
        let clock = ManualSpeakClock(initialMs: 1_000)

        // 1. Transient EPIPE disconnect during renewOverlayLease degrades seamlessly to local lease (audio preserved!).
        let flakyTransport = FlakyRenewTransport(mode: .transientEPIPE)
        let liveBroker = OwoCtlHardwareOverlayBroker(transport: flakyTransport, stateTransport: flakyTransport)
        let leaseCfg = try OverlayLeaseConfig(ttlMs: 10_000, renewAheadMs: 2_000)
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: HardMuteCoordinator(broker: liveBroker, clock: clock, config: leaseCfg),
            audioSource: audio,
            asrEngine: FixtureASREngine(transcript: "preserved after disconnect"),
            clock: clock
        )
        _ = try controller.startDictation()
        let samples = (0..<1_600).map { Float(sin(Double($0) * 0.1) * 0.5) }
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))

        // Advance past renewAheadMs -> live renew throws EPIPE -> degrades cleanly without failing!
        clock.advance(byMs: 8_500)
        XCTAssertNoThrow(try controller.tick())
        XCTAssertTrue(controller.currentState.isListening)
        let saved = try controller.stopDictation()
        XCTAssertEqual(saved.text, "preserved after disconnect.")

        // 2. Hard lease rejection (CONFLICT) during tick saves recovery WAV before transitioning to .error!
        let conflictTransport = FlakyRenewTransport(mode: .hardConflict)
        let conflictBroker = OwoCtlHardwareOverlayBroker(transport: conflictTransport, stateTransport: conflictTransport)
        let conflictAudio = FixtureAudioCaptureSource()
        let conflictController = SpeakController(
            vault: vault,
            hardMute: HardMuteCoordinator(broker: conflictBroker, clock: clock, config: leaseCfg),
            audioSource: conflictAudio,
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        _ = try conflictController.startDictation()
        conflictAudio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        clock.advance(byMs: 8_500)
        XCTAssertThrowsError(try conflictController.tick())
        XCTAssertEqual(conflictController.currentState.kindName, "error")

        let recoveryDir = vault.rootDirectory.appendingPathComponent("recovery", isDirectory: true)
        let wavs = (try? FileManager.default.contentsOfDirectory(atPath: recoveryDir.path)) ?? []
        XCTAssertTrue(wavs.contains(where: { $0.hasSuffix(".wav") }), "expected recovery WAV in \(recoveryDir.path)")

        // 3. Mid-recording owod restart returning a new valid Tier 3 lease_id adopts cleanly without aborting capture.
        let rotatedTransport = FlakyRenewTransport(mode: .rotatedLeaseID)
        let rotatedBroker = OwoCtlHardwareOverlayBroker(transport: rotatedTransport, stateTransport: rotatedTransport)
        let dynamicBroker = DynamicHardwareOverlayBroker(live: nil)
        let dynamicAudio = FixtureAudioCaptureSource()
        let dynamicController = SpeakController(
            vault: vault,
            hardMute: HardMuteCoordinator(broker: dynamicBroker, clock: clock, config: leaseCfg),
            audioSource: dynamicAudio,
            asrEngine: FixtureASREngine(transcript: "survived reconnect"),
            clock: clock
        )
        // Start standalone, attach live broker mid-recording -> standalone lease renews seamlessly!
        _ = try dynamicController.startDictation()
        dynamicAudio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        dynamicBroker.setLiveBroker(rotatedBroker)
        clock.advance(byMs: 8_500)
        XCTAssertNoThrow(try dynamicController.tick())
        XCTAssertTrue(dynamicController.currentState.isListening)
        let dynamicSaved = try dynamicController.stopDictation()
        XCTAssertEqual(dynamicSaved.text, "survived reconnect.")

        // Live recording where owod restarts and mints a fresh Tier 3 lease_id adopts cleanly!
        _ = try dynamicController.startDictation()
        dynamicAudio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        clock.advance(byMs: 8_500)
        XCTAssertNoThrow(try dynamicController.tick())
        XCTAssertEqual(dynamicController.hardMute.snapshot.activeLease?.leaseId, "lease-live-2")
        _ = try dynamicController.stopDictation()
    }

    func testSpeakPublishQueueSerializesBackgroundPublishesOntoServeThread() throws {
        let tmpDir = try makeTempDir("owo-inbound-queue")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let sockPath = tmpDir.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let receivedKeys = LockedArray<String>()
        let serverErr = LockedArray<String>()
        let serverDone = expectation(description: "mock owod received queued state.publish frames on inbound")

        DispatchQueue.global().async {
            do {
                let (inConn, outConn) = try MockOwodWire.acceptHandshakePair(
                    on: server,
                    inSessionId: "ses_0000000000000077",
                    outSessionId: "ses_0000000000000078"
                )
                defer { inConn.close(); outConn.close() }

                // Receive queued state.publish frames flushed exclusively by serve(), then close so serve exits.
                while !receivedKeys.items.contains("permissions") {
                    let frame = try MockOwodWire.readEnv(inConn)
                    if case .req(let pid, "state.publish", let p) = frame {
                        if let k = p["key"]?.stringValue {
                            receivedKeys.append(k)
                        }
                        try MockOwodWire.writeEnv(.resOk(id: pid, result: ["ok": .bool(true)]), to: inConn)
                    } else if case .req(let eid, "events.emit", _) = frame {
                        try MockOwodWire.writeEnv(.resOk(id: eid, result: ["emitted": .bool(true)]), to: inConn)
                    }
                }
                try MockOwodWire.writeEnv(.ping(tsMs: 123), to: inConn)
                _ = try MockOwodWire.readEnv(inConn)
                inConn.close()
            } catch {
                serverErr.append(String(describing: error))
            }
            serverDone.fulfill()
        }

        let stack = try OwodProductLink.assemble(
            options: try SpeakCLIOptions.parse(["owo-speak", "--headless"]),
            socketPath: sockPath,
            vaultRoot: tmpDir.appendingPathComponent("vault"),
            lkgConfigURL: tmpDir.appendingPathComponent("lkg.json"),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmpDir.path]
        )
        defer { stack.close() }
        XCTAssertNotNil(stack.inboundSession)

        // Enqueue a permissions publish from a background thread while serve() runs on this thread.
        DispatchQueue.global().asyncAfter(deadline: .now() + .milliseconds(30)) {
            stack.dispatcher.publishPermissionsSnapshot(
                status: SpeakSetupStatus(
                    permissions: SpeakPermissionsSnapshot(micGranted: true, speechGranted: true, accessibilityTrusted: true),
                    extensionStatus: .active
                ),
                guiCapable: true
            )
        }
        try stack.serve(maxRequests: 1, pollIntervalMs: 250)
        wait(for: [serverDone], timeout: 5.0)
        XCTAssertTrue(serverErr.items.isEmpty, "server errors: \(serverErr.items)")
        XCTAssertTrue(receivedKeys.items.contains("permissions"), "received: \(receivedKeys.items)")
    }

    // MARK: - 6. Global Theme Sync (`display.biome`), `speak.skin = "auto"` Default & `speak.skin_set` Persistence

    @MainActor
    func testStudioThemeUpdatesGlobalDisplayBiomeAndSkinSetPersistsViaConfigSet() async throws {
        let tmpDir = try makeTempDir("owo-appearance")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let vault = try SpeakVault(rootDirectory: tmpDir.appendingPathComponent("vault"), encrypt: false, keyStore: InMemoryKeyStore())
        let lkgURL = tmpDir.appendingPathComponent("lkg-config.json")
        let clock = ManualSpeakClock(initialMs: 1_000)
        let controller = SpeakController(
            vault: vault,
            hardMute: HardMuteCoordinator(broker: StandaloneHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig()),
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        let registry = SpeakSkinRegistry(initialSkin: "native-minimal")
        let injector = SpeakInputInjector(controller: controller, skinRegistry: registry)

        let speakWrites = LockedArray<ConfigSetEntry>()
        let globalWrites = LockedArray<ConfigSetEntry>()
        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: registry,
            injector: injector,
            lkgConfigURL: lkgURL,
            initialConfig: SpeakRuntimeConfig(skinOverride: "native-minimal", displayBiome: "slate-dark")
        )
        // Studio Store Theme picker writes global `display.biome` (and resets stale `speak.skin` -> `"auto"`)
        // strictly through Control plane `config.set` when connected.
        let plane = SpeakFakeControlPlane(
            onWriteSpeak: { entries in
                for e in entries { speakWrites.append(e) }
            },
            onWriteGlobal: { entries in
                for e in entries { globalWrites.append(e) }
            }
        )
        SpeakTestPlanes.bind(dispatcher, plane)

        let studioBackend = SpeakStudioControlBackend(
            initialSnapshot: SpeakStudioDaemonSnapshot(
                config: dispatcher.latestConfig,
                theme: SpeakStudioThemeState(from: registry.currentSkin),
                isNativeMinimalOnlyEnforced: registry.isNativeMinimalOnlyEnforced,
                isSyncedToOwod: true,
                appliedConfigRev: 1,
                permissions: SpeakPermissionsSnapshot(micGranted: true, speechGranted: true, accessibilityTrusted: true)
            ),
            configSet: { entries, _ in
                try plane.writeGlobalConfig(entries)
                return ["config_rev": .int(2)]
            }
        )
        let store = SpeakStudioStore(backend: studioBackend, copiedFeedbackDurationNs: nil)
        if SpeakSkinGuard.isCompileTimeNativeMinimalOnly {
            let pxOk = await store.updateDisplayBiome("cyber-arcade")
            XCTAssertFalse(pxOk)
            XCTAssertTrue(globalWrites.items.isEmpty)
            XCTAssertEqual(dispatcher.latestConfig.displayBiome, "slate-dark")
            // Direct applyGlobalDisplayBiome("cyber-arcade") enforces hard floor (heals stale speak.skin without writing pixel biome).
            _ = try dispatcher.applyGlobalDisplayBiome("cyber-arcade")
            XCTAssertEqual(speakWrites.items, [ConfigSetEntry(key: "speak.skin", value: .string("auto"))])
            XCTAssertTrue(globalWrites.items.isEmpty)
            XCTAssertEqual(dispatcher.latestConfig.displayBiome, "slate-dark")
            XCTAssertNil(dispatcher.latestConfig.skinOverride)
            store.apply(config: dispatcher.latestConfig, isNativeMinimalOnlyEnforced: registry.isNativeMinimalOnlyEnforced, appliedConfigRev: 1)
            // Switching among Biome #1 color schemes writes canonical minimal + scheme and waits for authoritative reload.
            let nordOk = await store.updateDisplayBiome("nord-clean")
            XCTAssertTrue(nordOk)
            XCTAssertTrue(store.hasPendingConfigApply)
            XCTAssertEqual(globalWrites.items, [
                ConfigSetEntry(key: "display.biome", value: .string("minimal")),
                ConfigSetEntry(key: "display.color_scheme", value: .string("nord-clean")),
            ])
            let reloadedMinimal = SpeakRuntimeConfig(displayBiome: "minimal", displayColorScheme: "nord-clean", catalog: .shared)
            dispatcher.applyRuntimeConfig(reloadedMinimal)
            store.apply(config: dispatcher.latestConfig, isNativeMinimalOnlyEnforced: registry.isNativeMinimalOnlyEnforced, appliedConfigRev: 2)
            XCTAssertFalse(store.hasPendingConfigApply)
            XCTAssertEqual(store.renderState.settingsTab.activeThemeSlug, "nord-clean")
            XCTAssertEqual(registry.currentSkin.id, .nativeMinimal)
            XCTAssertEqual(registry.currentPalette, .nordClean)
        } else {
            let pxOk = await store.updateDisplayBiome("cyber-arcade")
            XCTAssertTrue(pxOk)
            XCTAssertTrue(store.hasPendingConfigApply, "Connected theme edit must wait for authoritative reload")
            XCTAssertEqual(store.renderState.settingsTab.activeThemeSlug, "slate-dark", "Must preserve LKG until config.changed reloads")
            XCTAssertEqual(globalWrites.items, [
                ConfigSetEntry(key: "display.biome", value: .string("cyber-arcade")),
                ConfigSetEntry(key: "speak.skin", value: .string("auto")),
            ])
            XCTAssertTrue(speakWrites.items.isEmpty)
            // Authoritative config.changed reload commits cyber-arcade and clears pending apply.
            let reloadedPixel = SpeakRuntimeConfig(displayBiome: "cyber-arcade", catalog: .shared)
            dispatcher.applyRuntimeConfig(reloadedPixel)
            store.apply(config: dispatcher.latestConfig, isNativeMinimalOnlyEnforced: registry.isNativeMinimalOnlyEnforced, appliedConfigRev: 2)
            XCTAssertFalse(store.hasPendingConfigApply)
            XCTAssertEqual(store.renderState.settingsTab.activeThemeSlug, "cyber-arcade")
            XCTAssertNil(dispatcher.latestConfig.skinOverride)
        }

        // `speak.skin_set` with `"native-minimal"` writes global `display.biome = "minimal"` (Biome #1).
        let setMinimalReply = try dispatcher.dispatchRequest(
            method: "speak.skin_set",
            params: ["skin": .string("native-minimal")]
        )
        XCTAssertEqual(setMinimalReply["skin"]?.stringValue, "native-minimal")
        XCTAssertEqual(setMinimalReply["display_biome"]?.stringValue, "minimal")
        XCTAssertEqual(globalWrites.items.last, ConfigSetEntry(key: "display.biome", value: .string("minimal")))
        XCTAssertEqual(dispatcher.latestConfig.displayBiome, "minimal")
        if !SpeakSkinGuard.isCompileTimeNativeMinimalOnly {
            XCTAssertTrue(speakWrites.items.isEmpty)
        }

        // `speak.skin_set` accepts Biome #1 color schemes directly and writes canonical display.biome="minimal" + display.color_scheme.
        let setPaperReply = try dispatcher.dispatchRequest(
            method: "speak.skin_set",
            params: ["skin": .string("paper-light")]
        )
        XCTAssertEqual(setPaperReply["skin"]?.stringValue, "native-minimal")
        XCTAssertEqual(setPaperReply["display_biome"]?.stringValue, "minimal")
        XCTAssertEqual(setPaperReply["display_color_scheme"]?.stringValue, "paper-light")
        XCTAssertEqual(
            Array(globalWrites.items.suffix(2)),
            [
                ConfigSetEntry(key: "display.biome", value: .string("minimal")),
                ConfigSetEntry(key: "display.color_scheme", value: .string("paper-light")),
            ]
        )
        XCTAssertEqual(dispatcher.latestConfig.displayBiome, "minimal")
        XCTAssertEqual(dispatcher.latestConfig.displayColorScheme, "paper-light")
        XCTAssertEqual(registry.currentPalette, .paperLight)

        // `speak.skin_set` with a pixel biome or `"pixel-biome"` writes global `display.biome` (unless compile-time NATIVE_MINIMAL_ONLY).
        let setPixelReply = try dispatcher.dispatchRequest(
            method: "speak.skin_set",
            params: ["skin": .string("sakura-shrine")]
        )
        if SpeakSkinGuard.isCompileTimeNativeMinimalOnly {
            XCTAssertEqual(setPixelReply["skin"]?.stringValue, "native-minimal")
            XCTAssertEqual(dispatcher.latestConfig.displayBiome, "minimal")
            XCTAssertEqual(dispatcher.latestConfig.displayColorScheme, "paper-light")
        } else {
            XCTAssertEqual(setPixelReply["skin"]?.stringValue, "pixel-biome")
            XCTAssertEqual(setPixelReply["display_biome"]?.stringValue, "sakura-shrine")
            XCTAssertEqual(globalWrites.items.last, ConfigSetEntry(key: "display.biome", value: .string("sakura-shrine")))
            XCTAssertEqual(dispatcher.latestConfig.displayBiome, "sakura-shrine")
            XCTAssertEqual(registry.currentBiome, .sakuraShrine)
        }

        // `speak.skin_set` with `"auto"` clears stale `speak.skin` without altering global `display.biome`.
        let staleDispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: SpeakSkinRegistry(initialSkin: "native-minimal"),
            injector: injector,
            lkgConfigURL: lkgURL,
            initialConfig: SpeakRuntimeConfig(skinOverride: "pixel-biome", displayBiome: "graphite")
        )
        SpeakTestPlanes.bind(staleDispatcher, SpeakFakeControlPlane(
            onWriteSpeak: { entries in
                for e in entries { speakWrites.append(e) }
            },
            onWriteGlobal: { entries in
                for e in entries { globalWrites.append(e) }
            }
        ))
        let globalCountBeforeAuto = globalWrites.items.count
        let autoReply = try staleDispatcher.dispatchRequest(
            method: "speak.skin_set",
            params: ["skin": .string("auto")]
        )
        XCTAssertEqual(autoReply["skin"]?.stringValue, "native-minimal")
        XCTAssertEqual(autoReply["display_biome"]?.stringValue, "graphite")
        XCTAssertEqual(speakWrites.items.last, ConfigSetEntry(key: "speak.skin", value: .string("auto")))
        XCTAssertEqual(globalWrites.items.count, globalCountBeforeAuto, "auto must not mutate global display.biome")
        XCTAssertNil(staleDispatcher.latestConfig.skinOverride)

        // Runtime `nativeMinimalOnly` blocks pixel biomes while allowing switching among all 4 minimal packs.
        let enforcedWrites = LockedArray<ConfigSetEntry>()
        let enforcedRegistry = SpeakSkinRegistry(
            initialSkin: "native-minimal",
            skinGuard: SpeakSkinGuard(runtimeNativeMinimalOnly: true, environment: [:])
        )
        let enforcedDispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: enforcedRegistry,
            injector: injector,
            lkgConfigURL: lkgURL,
            initialConfig: SpeakRuntimeConfig(displayBiome: "slate-dark", nativeMinimalOnly: true)
        )
        SpeakTestPlanes.bind(enforcedDispatcher, SpeakFakeControlPlane(
            onWriteGlobal: { entries in
                for e in entries { enforcedWrites.append(e) }
            }
        ))
        let enforcedReply = try enforcedDispatcher.dispatchRequest(
            method: "speak.skin_set",
            params: ["skin": .string("pixel-biome")]
        )
        XCTAssertEqual(enforcedReply["skin"]?.stringValue, "native-minimal")
        XCTAssertEqual(enforcedReply["display_biome"]?.stringValue, "slate-dark")
        XCTAssertEqual(enforcedReply["native_minimal_only"]?.boolValue, true)
        XCTAssertTrue(enforcedWrites.items.isEmpty, "nativeMinimalOnly must never write a pixel biome")
        XCTAssertEqual(enforcedDispatcher.latestConfig.displayBiome, "slate-dark")

        // Switching to another Biome #1 color scheme under nativeMinimalOnly MUST succeed and write canonical minimal + scheme.
        let enforcedMinimalReply = try enforcedDispatcher.dispatchRequest(
            method: "speak.skin_set",
            params: ["skin": .string("nord-clean")]
        )
        XCTAssertEqual(enforcedMinimalReply["skin"]?.stringValue, "native-minimal")
        XCTAssertEqual(enforcedMinimalReply["display_biome"]?.stringValue, "minimal")
        XCTAssertEqual(enforcedMinimalReply["display_color_scheme"]?.stringValue, "nord-clean")
        XCTAssertEqual(enforcedWrites.items, [
            ConfigSetEntry(key: "display.biome", value: .string("minimal")),
            ConfigSetEntry(key: "display.color_scheme", value: .string("nord-clean")),
        ])
        XCTAssertEqual(enforcedDispatcher.latestConfig.displayBiome, "minimal")
        XCTAssertEqual(enforcedDispatcher.latestConfig.displayColorScheme, "nord-clean")
        XCTAssertEqual(enforcedRegistry.currentPalette, .nordClean)

        // Direct `applyGlobalDisplayBiome("cyber-arcade")` also respects `nativeMinimalOnly` (and init syncs `initialConfig.nativeMinimalOnly`).
        let configOnlyEnforcedWrites = LockedArray<ConfigSetEntry>()
        let configOnlyEnforcedDispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: SpeakSkinRegistry(initialSkin: "pixel-biome"),
            injector: injector,
            lkgConfigURL: lkgURL,
            initialConfig: SpeakRuntimeConfig(displayBiome: "slate-dark", nativeMinimalOnly: true)
        )
        SpeakTestPlanes.bind(configOnlyEnforcedDispatcher, SpeakFakeControlPlane(
            onWriteGlobal: { entries in
                for e in entries { configOnlyEnforcedWrites.append(e) }
            }
        ))
        XCTAssertTrue(configOnlyEnforcedDispatcher.skinRegistry.isNativeMinimalOnlyEnforced)
        XCTAssertEqual(configOnlyEnforcedDispatcher.skinRegistry.currentSkin.id, .nativeMinimal)
        let enforcedDirect = try configOnlyEnforcedDispatcher.applyGlobalDisplayBiome("cyber-arcade")
        XCTAssertEqual(enforcedDirect.displayBiome, "slate-dark")
        XCTAssertTrue(configOnlyEnforcedWrites.items.isEmpty, "direct applyGlobalDisplayBiome must never write pixel biome under nativeMinimalOnly")

        // `applyLocalUserSetting(key: "speak.skin", value: "AUTO")` sends normalized `"auto"` on the wire.
        let normalizedWrites = LockedArray<ConfigSetEntry>()
        let normDispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: SpeakSkinRegistry(initialSkin: "native-minimal"),
            injector: injector,
            lkgConfigURL: lkgURL,
            initialConfig: SpeakRuntimeConfig(skinOverride: "pixel-biome", displayBiome: "slate-dark")
        )
        SpeakTestPlanes.bind(normDispatcher, SpeakFakeControlPlane(
            onWriteSpeak: { entries in
                for e in entries { normalizedWrites.append(e) }
            }
        ))
        _ = try normDispatcher.applyLocalUserSetting(key: "speak.skin", value: .string("AUTO"))
        XCTAssertEqual(normalizedWrites.items, [ConfigSetEntry(key: "speak.skin", value: .string("auto"))])

        // Writer failure rolls back cleanly without mutating live skin or config (PROG-019 exact error).
        let failingDispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: SpeakSkinRegistry(initialSkin: "native-minimal"),
            injector: injector,
            lkgConfigURL: lkgURL,
            initialConfig: SpeakRuntimeConfig(skinOverride: "pixel-biome", displayBiome: "slate-dark")
        )
        SpeakTestPlanes.bind(failingDispatcher, SpeakFakeControlPlane(
            onWriteGlobal: { _ in throw OwoCtlError.ioError(context: "config.set", code: EPIPE, message: "simulated write error") }
        ))
        if !SpeakSkinGuard.isCompileTimeNativeMinimalOnly {
            XCTAssertThrowsError(try failingDispatcher.dispatchRequest(
                method: "speak.skin_set",
                params: ["skin": .string("pixel-biome")]
            )) { err in
                guard case OwoCtlError.ioError(let ctx, let code, _) = err else {
                    XCTFail("expected OwoCtlError.ioError(EPIPE), got \(err)")
                    return
                }
                XCTAssertEqual(ctx, "config.set")
                XCTAssertEqual(code, EPIPE)
            }
            XCTAssertEqual(failingDispatcher.skinRegistry.currentSkin.id, .nativeMinimal)
            XCTAssertEqual(failingDispatcher.latestConfig.displayBiome, "slate-dark")
        }
        // Outage / unwired writer in connected mode must fail closed with ENOTCONN (no silent in-memory bypass).
        let disconnectedDispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: SpeakSkinRegistry(initialSkin: "native-minimal"),
            injector: injector,
            lkgConfigURL: lkgURL,
            initialConfig: SpeakRuntimeConfig(skinOverride: "pixel-biome", displayBiome: "slate-dark")
        )
        SpeakTestPlanes.bind(disconnectedDispatcher, SpeakFakeControlPlane(
            standalone: false,
            onWriteSpeak: { _ in
                throw OwoCtlError.ioError(context: "config.set", code: ENOTCONN, message: "owod config writer unavailable")
            },
            onWriteGlobal: { _ in
                throw OwoCtlError.ioError(context: "config.set", code: ENOTCONN, message: "owod global config writer unavailable")
            }
        ))
        XCTAssertThrowsError(try disconnectedDispatcher.dispatchRequest(
            method: "speak.skin_set",
            params: ["skin": .string("native-minimal")]
        )) { err in
            guard case OwoCtlError.ioError(let ctx, let code, _) = err else {
                XCTFail("expected OwoCtlError.ioError(ENOTCONN), got \(err)")
                return
            }
            XCTAssertEqual(ctx, "config.set")
            XCTAssertEqual(code, ENOTCONN)
        }
        XCTAssertThrowsError(try disconnectedDispatcher.dispatchRequest(
            method: "speak.skin_set",
            params: ["skin": .string("auto")]
        )) { err in
            guard case OwoCtlError.ioError(let ctx, let code, _) = err else {
                XCTFail("expected OwoCtlError.ioError(ENOTCONN), got \(err)")
                return
            }
            XCTAssertEqual(ctx, "config.set")
            XCTAssertEqual(code, ENOTCONN)
        }
        XCTAssertEqual(disconnectedDispatcher.latestConfig.skinOverride, "pixel-biome")

        // Invalid skin/biome values (including removed "boring"/"fun") fail closed with invalidParams before touching writer.
        for badValue in ["unknown-skin", "boring", "fun"] {
            XCTAssertThrowsError(try failingDispatcher.dispatchRequest(
                method: "speak.skin_set",
                params: ["skin": .string(badValue)]
            )) { err in
                guard case OwoCtlError.invalidParams(let msg) = err else {
                    XCTFail("expected OwoCtlError.invalidParams for '\(badValue)', got \(err)")
                    return
                }
                XCTAssertTrue(msg.contains(badValue))
            }
        }

        // `owo-component.json` must NOT expose `speak.skin` as a per-product override knob.
        let compData = try Data(contentsOf: repoRootURL().appendingPathComponent("owo-component.json"))
        let compJSON = try JSONDecoder().decode(JSONValue.self, from: compData)
        let props = try XCTUnwrap(compJSON.objectValue?["settings_meta"]?.objectValue?["properties"]?.objectValue)
        XCTAssertNil(props["speak.skin"], "owo-component.json must not advertise speak.skin")
    }

    func testRefreshRuntimeConfigAutoHealsStaleSpeakSkinRecoversOnErrorAndHotReloadsDisplayBiome() throws {
        let tmpDir = try makeTempDir("owo-heal-refresh")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let vault = try SpeakVault(rootDirectory: tmpDir.appendingPathComponent("vault"), encrypt: false, keyStore: InMemoryKeyStore())
        let lkgURL = tmpDir.appendingPathComponent("lkg-config.json")
        let clock = ManualSpeakClock(initialMs: 1_000)
        let controller = SpeakController(
            vault: vault,
            hardMute: HardMuteCoordinator(broker: StandaloneHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig()),
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        let registry = SpeakSkinRegistry(initialSkin: "pixel-biome")
        let injector = SpeakInputInjector(controller: controller, skinRegistry: registry)

        let remoteState = LockedConfigBox(SpeakRuntimeConfig(
            skinOverride: "pixel-biome",
            displayBiome: "nord-clean"
        ))
        let healedWrites = LockedArray<ConfigSetEntry>()
        let skinHistory = LockedArray<SpeakSkinID>()

        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: registry,
            injector: injector,
            lkgConfigURL: lkgURL,
            initialConfig: SpeakRuntimeConfig(skinOverride: "pixel-biome", displayBiome: "slate-dark")
        )
        SpeakTestPlanes.bind(dispatcher, SpeakFakeControlPlane(
            onFetch: { remoteState.get() },
            onWriteSpeak: { entries in
                for e in entries { healedWrites.append(e) }
                if entries.contains(where: { $0.key == "speak.skin" && $0.value == .string("auto") }) {
                    remoteState.set(remoteState.get().clearingSkinOverride())
                }
            }
        ))
        dispatcher.onSkinChange = { skin in
            skinHistory.append(skin.id)
        }

        // 1. First refresh observes stale speak.skin="pixel-biome" + display.biome="nord-clean" -> resolves native-minimal & auto-clears once.
        let refreshed1 = try dispatcher.refreshRuntimeConfig()
        XCTAssertEqual(refreshed1.displayBiome, "nord-clean")
        XCTAssertEqual(refreshed1.displayPalette, "nord-clean")
        XCTAssertEqual(refreshed1.skin, "native-minimal")
        XCTAssertNil(refreshed1.skinOverride)
        XCTAssertEqual(registry.currentSkin.id, .nativeMinimal)
        XCTAssertEqual(registry.currentPalette, .nordClean)
        XCTAssertEqual(healedWrites.items, [ConfigSetEntry(key: "speak.skin", value: .string("auto"))])

        // 2. Switch display.biome -> "space" via config.changed notification -> hot-reloads cleanly with no extra heal writes.
        remoteState.set(SpeakRuntimeConfig(
            skinOverride: nil,
            displayBiome: "space",
            displayPalette: "nord-clean"
        ))
        XCTAssertTrue(SpeakServiceDispatcher.isConfigChangedNotification(
            method: "config.changed",
            params: ["changed_keys": .array([.string("display.biome")])]
        ))
        _ = try dispatcher.refreshRuntimeConfig()
        let expectedFunSkin: SpeakSkinID = SpeakSkinGuard.isCompileTimeNativeMinimalOnly ? .nativeMinimal : .pixelBiome
        XCTAssertEqual(registry.currentSkin.id, expectedFunSkin)
        XCTAssertEqual(registry.currentBiome, .space)
        XCTAssertEqual(healedWrites.items.count, 1)

        // 3. Switch display.biome -> "paper-light" -> hot-reloads back to native-minimal with light appearance.
        remoteState.set(SpeakRuntimeConfig(
            skinOverride: nil,
            displayBiome: "paper-light"
        ))
        _ = try dispatcher.refreshRuntimeConfig()
        XCTAssertEqual(registry.currentSkin.id, .nativeMinimal)
        XCTAssertEqual(registry.currentPalette, .paperLight)
        XCTAssertEqual(skinHistory.items, [.nativeMinimal, expectedFunSkin, .nativeMinimal])

        // 4. Auto-heal error recovery (RULE-025): writer failure logs error, still applies minimal display.biome, and avoids write loops.
        let healAttempts = LockedArray<ConfigSetEntry>()
        let refreshErrors = LockedArray<String>()
        let errDispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: SpeakSkinRegistry(initialSkin: "pixel-biome"),
            injector: injector,
            lkgConfigURL: lkgURL
        )
        SpeakTestPlanes.bind(errDispatcher, SpeakFakeControlPlane(
            onFetch: {
                SpeakRuntimeConfig(
                    skinOverride: "pixel-biome",
                    displayBiome: "nord-clean"
                )
            },
            onWriteSpeak: { entries in
                for e in entries { healAttempts.append(e) }
                throw OwoCtlError.ioError(context: "config.set", code: EPIPE, message: "heal write failed")
            }
        ))
        errDispatcher.onConfigRefreshError = { err in
            refreshErrors.append(String(describing: err))
        }

        let errRefreshed1 = try errDispatcher.refreshRuntimeConfig()
        XCTAssertEqual(errRefreshed1.skin, "native-minimal")
        XCTAssertEqual(errDispatcher.skinRegistry.currentSkin.id, .nativeMinimal)
        XCTAssertEqual(healAttempts.items.count, 1)
        XCTAssertEqual(refreshErrors.items.count, 1)

        // Second refresh while stale must NOT retry-loop.
        let errRefreshed2 = try errDispatcher.refreshRuntimeConfig()
        XCTAssertEqual(errRefreshed2.skin, "native-minimal")
        XCTAssertEqual(healAttempts.items.count, 1, "must not retry-loop stale speak.skin heal on repeated refresh")

        // 5. Loop guard when writer SUCCEEDS but remote still returns stale speak.skin (e.g., higher-precedence layer or race).
        let persistentHealWrites = LockedArray<ConfigSetEntry>()
        let persistentStaleDispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: SpeakSkinRegistry(initialSkin: "pixel-biome"),
            injector: injector,
            lkgConfigURL: lkgURL
        )
        SpeakTestPlanes.bind(persistentStaleDispatcher, SpeakFakeControlPlane(
            onFetch: {
                SpeakRuntimeConfig(
                    skinOverride: "pixel-biome",
                    displayBiome: "nord-clean"
                )
            },
            onWriteSpeak: { entries in
                for e in entries { persistentHealWrites.append(e) }
            }
        ))
        _ = try persistentStaleDispatcher.refreshRuntimeConfig()
        _ = try persistentStaleDispatcher.refreshRuntimeConfig()
        _ = try persistentStaleDispatcher.refreshRuntimeConfig()
        XCTAssertEqual(
            persistentHealWrites.items.count,
            1,
            "successful heal write must NOT loop when remote config.get continues returning stale speak.skin"
        )
        XCTAssertEqual(persistentStaleDispatcher.skinRegistry.currentSkin.id, .nativeMinimal)
    }

    // MARK: - 7. Dev HR Entitlements, Unified Signing Scripts, Bundle Version & --doctor 5 States

    func testDevEntitlementsSigningScriptsRuntimeVersionAndDoctorReport() throws {
        // 1. OwOSpeak-Dev.entitlements strictly contains ONLY non-restricted audio-input + camera.
        let devEntURL = repoRootURL().appendingPathComponent("Packaging/OwOSpeak-Dev.entitlements")
        let devEntData = try Data(contentsOf: devEntURL)
        let devEntDict = try XCTUnwrap(
            PropertyListSerialization.propertyList(from: devEntData, options: [], format: nil) as? [String: Any]
        )
        XCTAssertEqual(Set(devEntDict.keys), [
            "com.apple.security.device.audio-input",
            "com.apple.security.device.camera",
        ])
        XCTAssertEqual(devEntDict["com.apple.security.device.audio-input"] as? Bool, true)
        XCTAssertEqual(devEntDict["com.apple.security.device.camera"] as? Bool, true)

        // 2. bundle-app.sh --print-signing-plan puts --sign BEFORE --options runtime, attaches Dev entitlements & unified DR.
        let signTmpDir = try makeTempDir("owo-speak-sign-plan")
        defer { try? FileManager.default.removeItem(at: signTmpDir) }
        let signFakeSecurity = signTmpDir.appendingPathComponent("security")
        try """
        #!/usr/bin/env bash
        set -euo pipefail
        if [ "${1:-}" = "find-identity" ]; then
          printf '  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA "Developer ID Application: Test Org (AB12CD34EF)"\\n'
          exit 0
        fi
        exit 1
        """.write(to: signFakeSecurity, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: signFakeSecurity.path)

        let bundleScript = repoRootURL().appendingPathComponent("scripts/bundle-app.sh").path
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/bash")
        proc.arguments = [bundleScript, "--print-signing-plan", "--hardened-runtime"]
        var env = ProcessInfo.processInfo.environment
        for key in ["OWO_TEAM_ID", "OWO_DEVELOPMENT_TEAM", "APPLE_TEAM_ID", "OWO_DEV_CERT"] {
            env.removeValue(forKey: key)
        }
        let basePath = env["PATH"] ?? "/usr/bin:/bin"
        env["PATH"] = "\(signTmpDir.path):\(basePath)"
        env["OWO_CODESIGN_IDENTITY"] = "Developer ID Application: Test Org (AB12CD34EF)"
        proc.environment = env
        let outPipe = Pipe()
        proc.standardOutput = outPipe
        try proc.run()
        proc.waitUntilExit()
        XCTAssertEqual(proc.terminationStatus, 0)
        let plan = try XCTUnwrap(String(data: outPipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8))
        let signRange = try XCTUnwrap(plan.range(of: "--sign "))
        let runtimeRange = try XCTUnwrap(plan.range(of: "--options runtime"))
        XCTAssertLessThan(signRange.lowerBound, runtimeRange.lowerBound, "--sign must precede --options runtime")
        XCTAssertTrue(plan.contains("Packaging/OwOSpeak-Dev.entitlements"), plan)
        XCTAssertTrue(plan.contains("--identifier dev.owo-workshop.owo-speak"), plan)
        XCTAssertTrue(plan.contains("dry-run: dr==designated =>"), plan)
        XCTAssertTrue(plan.contains("certificate leaf[subject.OU] = \"AB12CD34EF\""), plan)
        XCTAssertTrue(plan.contains("1.2.840.113635.100.6.2.6"), plan)
        XCTAssertTrue(plan.contains("1.2.840.113635.100.6.2.1"), plan)

        // Ratchet: verify macOS csreq compiles the emitted DR requirement literal cleanly.
        if let drLine = plan.split(separator: "\n").first(where: { $0.hasPrefix("dry-run: dr==") }) {
            let drExpr = String(drLine.dropFirst("dry-run: dr==".count)).trimmingCharacters(in: .whitespacesAndNewlines)
            let csreq = Process()
            csreq.executableURL = URL(fileURLWithPath: "/usr/bin/csreq")
            csreq.arguments = ["-r", "=\(drExpr)", "-t"]
            csreq.standardOutput = Pipe()
            csreq.standardError = Pipe()
            try csreq.run()
            csreq.waitUntilExit()
            XCTAssertEqual(csreq.terminationStatus, 0, "csreq rejected emitted DR: \(drExpr)")
        } else {
            XCTFail("expected dry-run: dr==designated => in signing plan: \(plan)")
        }

        // Ratchet: invalid --team-id must fail closed with exit 2.
        let badTeamProc = Process()
        badTeamProc.executableURL = URL(fileURLWithPath: "/bin/bash")
        badTeamProc.arguments = [bundleScript, "--print-signing-plan", "--team-id", "bad\"inject"]
        badTeamProc.standardOutput = Pipe()
        badTeamProc.standardError = Pipe()
        try badTeamProc.run()
        badTeamProc.waitUntilExit()
        XCTAssertEqual(badTeamProc.terminationStatus, 2)

        // 3. build-release-app.sh places --sign BEFORE --options runtime, uses --timestamp for Developer ID, and defines =designated unified DR.
        let releaseProc = Process()
        releaseProc.executableURL = URL(fileURLWithPath: "/bin/bash")
        releaseProc.arguments = [repoRootURL().appendingPathComponent("scripts/build-release-app.sh").path, "--print-signing-plan"]
        releaseProc.environment = env
        let releaseOut = Pipe()
        releaseProc.standardOutput = releaseOut
        try releaseProc.run()
        releaseProc.waitUntilExit()
        XCTAssertEqual(releaseProc.terminationStatus, 0)
        let releasePlan = try XCTUnwrap(String(data: releaseOut.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8))
        let relSignRange = try XCTUnwrap(releasePlan.range(of: "--sign "))
        let relRuntimeRange = try XCTUnwrap(releasePlan.range(of: "--options runtime"))
        XCTAssertLessThan(relSignRange.lowerBound, relRuntimeRange.lowerBound)
        XCTAssertTrue(releasePlan.contains("--options runtime --timestamp "), releasePlan)
        XCTAssertFalse(releasePlan.contains("--timestamp=none"), releasePlan)
        XCTAssertTrue(releasePlan.contains("dry-run: dr==designated =>"), releasePlan)
        XCTAssertTrue(releasePlan.contains("1.2.840.113635.100.6.2.6"), releasePlan)
        XCTAssertTrue(releasePlan.contains("1.2.840.113635.100.6.1.13"), releasePlan)
        XCTAssertTrue(releasePlan.contains("1.2.840.113635.100.6.2.1"), releasePlan)
        XCTAssertTrue(releasePlan.contains("1.2.840.113635.100.6.1.2"), releasePlan)

        // 4. SpeakConstants.resolveRuntimeVersion reads Bundle Info.plist version and falls back cleanly.
        let tmpDir = try makeTempDir("owo-ver-bundle")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let bundleURL = tmpDir.appendingPathComponent("Test.bundle", isDirectory: true)
        let contentsDir = bundleURL.appendingPathComponent("Contents", isDirectory: true)
        try FileManager.default.createDirectory(at: contentsDir, withIntermediateDirectories: true)
        let plist: [String: Any] = [
            "CFBundleIdentifier": "dev.owo-workshop.owo-speak.test",
            "CFBundleShortVersionString": "2.4.9",
        ]
        let plistData = try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
        try plistData.write(to: contentsDir.appendingPathComponent("Info.plist"))
        let testBundle = try XCTUnwrap(Bundle(url: bundleURL))
        XCTAssertEqual(SpeakConstants.resolveRuntimeVersion(bundle: testBundle), "2.4.9")

        // 5. --doctor report formats all 5 permission/extension states.
        let docStatus = SpeakSetupStatus(
            permissions: SpeakPermissionsSnapshot(
                microphone: .granted,
                speech: .notDetermined,
                accessibility: .denied,
                camera: .denied
            ),
            extensionStatus: .devBuildNoExtension
        )
        let lines = SpeakDoctorReport.formatPermissionLines(status: docStatus)
        XCTAssertEqual(lines.count, 5)
        XCTAssertTrue(lines.contains(where: { $0.contains("permission microphone=granted") }))
        XCTAssertTrue(lines.contains(where: { $0.contains("permission speech=not_determined") }))
        XCTAssertTrue(lines.contains(where: { $0.contains("permission accessibility=denied") }))
        XCTAssertTrue(lines.contains(where: { $0.contains("permission camera=denied") }))
        XCTAssertTrue(lines.contains(where: { $0.contains("permission camera_extension=") && $0.contains("dev_build_no_extension") }))
    }

    func testSigningScriptsResolveTeamIDFromCertSubjectOUBeforeCNSuffix() throws {
        let tmpDir = try makeTempDir("owo-signing-team-id")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let binDir = tmpDir.appendingPathComponent("bin", isDirectory: true)
        try FileManager.default.createDirectory(at: binDir, withIntermediateDirectories: true)

        func makeSelfSignedCert(name: String, subject: String) throws -> URL {
            let keyURL = tmpDir.appendingPathComponent("\(name)-key.pem")
            let certURL = tmpDir.appendingPathComponent("\(name)-cert.pem")
            let keyProc = Process()
            keyProc.executableURL = URL(fileURLWithPath: "/usr/bin/openssl")
            keyProc.arguments = ["ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", keyURL.path]
            keyProc.standardError = Pipe()
            try keyProc.run()
            keyProc.waitUntilExit()
            XCTAssertEqual(keyProc.terminationStatus, 0, "failed generating ephemeral EC key")

            let reqProc = Process()
            reqProc.executableURL = URL(fileURLWithPath: "/usr/bin/openssl")
            reqProc.arguments = ["req", "-new", "-x509", "-key", keyURL.path, "-out", certURL.path, "-days", "1", "-subj", subject]
            reqProc.standardError = Pipe()
            try reqProc.run()
            reqProc.waitUntilExit()
            XCTAssertEqual(reqProc.terminationStatus, 0, "failed generating ephemeral cert for \(subject)")
            return certURL
        }

        let targetIdentity = "Apple Development: Test User (USERID1234)"
        let targetSHA = "0123456789ABCDEF0123456789ABCDEF01234567"
        let decoySHA = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
        let decoyCert = try makeSelfSignedCert(
            name: "decoy",
            subject: "/CN=\(targetIdentity)/OU=WRONGTEAM0/O=Expired Org"
        )
        let targetCert = try makeSelfSignedCert(
            name: "target",
            subject: "/CN=\(targetIdentity)/O=Acme,OU=ORGFAKE123/OU=TEAMID5678"
        )

        let fakeSecurity = binDir.appendingPathComponent("security")
        let shimBody = """
        #!/usr/bin/env bash
        set -euo pipefail
        if [ "${1:-}" = "find-identity" ]; then
          printf '  1) %s "%s"\\n' "\(targetSHA)" "\(targetIdentity)"
          if [ "${FAKE_INCLUDE_DEVID:-0}" = "1" ]; then
            printf '  2) DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD "Developer ID Application: Test Org (AB12CD34EF)"\\n'
          fi
          if [ "${FAKE_INCLUDE_NO_PAREN:-0}" = "1" ]; then
            printf '  3) EEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE "Developer ID Application: No Paren Org"\\n'
          fi
          exit 0
        fi
        if [ "${1:-}" = "find-certificate" ]; then
          if [[ " $* " == *" -Z "* ]]; then
            printf 'SHA-256 hash: 1111111111111111111111111111111111111111111111111111111111111111\\n'
            printf 'SHA-1 hash: %s\\n' "\(decoySHA)"
            cat "\(decoyCert.path)"
            printf 'SHA-256 hash: 2222222222222222222222222222222222222222222222222222222222222222\\n'
            printf 'SHA-1 hash: %s\\n' "\(targetSHA)"
            cat "\(targetCert.path)"
            exit 0
          fi
          if [ "${2:-}" = "-c" ] && [ "${3:-}" = "\(targetIdentity)" ]; then
            # Simulates an older expired same-CN cert appearing first in raw -c Keychain order.
            cat "\(decoyCert.path)"
            exit 0
          fi
          exit 44
        fi
        exit 1
        """
        try Data(shimBody.utf8).write(to: fakeSecurity)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeSecurity.path)

        func runSigningPlan(scriptRelativePath: String, extraArgs: [String] = [], envOverrides: [String: String]) throws -> (Int32, String, String) {
            let scriptPath = repoRootURL().appendingPathComponent(scriptRelativePath).path
            let proc = Process()
            proc.executableURL = URL(fileURLWithPath: "/bin/bash")
            proc.arguments = [scriptPath, "--print-signing-plan"] + extraArgs
            var env = ProcessInfo.processInfo.environment
            for key in ["OWO_TEAM_ID", "OWO_DEVELOPMENT_TEAM", "APPLE_TEAM_ID", "OWO_CODESIGN_IDENTITY", "OWO_DEV_CERT"] {
                env.removeValue(forKey: key)
            }
            let basePath = env["PATH"] ?? "/usr/bin:/bin"
            env["PATH"] = "\(binDir.path):\(basePath)"
            for (k, v) in envOverrides {
                env[k] = v
            }
            proc.environment = env
            let outPipe = Pipe()
            let errPipe = Pipe()
            proc.standardOutput = outPipe
            proc.standardError = errPipe
            try proc.run()
            proc.waitUntilExit()
            let out = String(data: outPipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
            let err = String(data: errPipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
            return (proc.terminationStatus, out, err)
        }

        let scripts: [(path: String, extraArgs: [String])] = [
            ("scripts/bundle-app.sh", ["--hardened-runtime"]),
            ("scripts/build-release-app.sh", []),
        ]

        for entry in scripts {
            // 0. Default auto-discovery (no OWO_CODESIGN_IDENTITY) uses find-identity -> SHA-1 -> subject.OU and defaults --timestamp=none for Apple Dev.
            let (autoStatus, autoPlan, autoErr) = try runSigningPlan(
                scriptRelativePath: entry.path,
                extraArgs: entry.extraArgs,
                envOverrides: [:]
            )
            XCTAssertEqual(autoStatus, 0, "\(entry.path) auto-discovery failed: \(autoErr)")
            XCTAssertTrue(autoPlan.contains("certificate leaf[subject.OU] = \"TEAMID5678\""), "\(entry.path) auto plan: \(autoPlan)")
            XCTAssertTrue(autoPlan.contains("--timestamp=none"), "\(entry.path) Apple Dev should default to --timestamp=none: \(autoPlan)")
            XCTAssertFalse(autoPlan.contains("--timestamp "), "\(entry.path) Apple Dev must not pass bare --timestamp by default: \(autoPlan)")
            XCTAssertFalse(autoPlan.contains("ORGFAKE123"), "\(entry.path) fooled by comma in O=: \(autoPlan)")
            XCTAssertFalse(autoPlan.contains("WRONGTEAM0"), "\(entry.path) picked expired same-CN cert: \(autoPlan)")

            // 1. Apple Development CN lookup prefers valid find-identity SHA-1 over expired -c cert, ignores comma-spoofed O=, and never uses CN user ID.
            let (cnStatus, cnPlan, cnErr) = try runSigningPlan(
                scriptRelativePath: entry.path,
                extraArgs: entry.extraArgs,
                envOverrides: ["OWO_CODESIGN_IDENTITY": targetIdentity]
            )
            XCTAssertEqual(cnStatus, 0, "\(entry.path) CN lookup failed: \(cnErr)")
            XCTAssertTrue(cnPlan.contains("certificate leaf[subject.OU] = \"TEAMID5678\""), "\(entry.path) plan: \(cnPlan)")
            XCTAssertTrue(cnPlan.contains("--timestamp=none"), "\(entry.path) Apple Dev CN should default to --timestamp=none: \(cnPlan)")
            XCTAssertFalse(cnPlan.contains("subject.OU] = \"USERID1234\""), "\(entry.path) leaked CN user ID: \(cnPlan)")
            XCTAssertFalse(cnPlan.contains("ORGFAKE123"), "\(entry.path) fooled by escaped comma in O=: \(cnPlan)")
            XCTAssertFalse(cnPlan.contains("WRONGTEAM0"), "\(entry.path) picked expired same-CN cert: \(cnPlan)")

            // 1b. Explicit --timestamp opts Apple Development cert into Apple TSA timestamping.
            let (tsStatus, tsPlan, tsErr) = try runSigningPlan(
                scriptRelativePath: entry.path,
                extraArgs: entry.extraArgs + ["--timestamp"],
                envOverrides: ["OWO_CODESIGN_IDENTITY": targetIdentity]
            )
            XCTAssertEqual(tsStatus, 0, "\(entry.path) explicit --timestamp failed: \(tsErr)")
            XCTAssertTrue(tsPlan.contains("--options runtime --timestamp "), "\(entry.path) explicit --timestamp missing: \(tsPlan)")
            XCTAssertFalse(tsPlan.contains("--timestamp=none"), "\(entry.path) explicit --timestamp must not keep --timestamp=none: \(tsPlan)")

            // 2. SHA-1 hex lookup selects the matching cert's subject.OU (case-insensitive) over earlier certs and defaults --timestamp=none for Apple Dev.
            let (shaStatus, shaPlan, shaErr) = try runSigningPlan(
                scriptRelativePath: entry.path,
                extraArgs: entry.extraArgs,
                envOverrides: ["OWO_CODESIGN_IDENTITY": targetSHA.lowercased()]
            )
            XCTAssertEqual(shaStatus, 0, "\(entry.path) SHA-1 lookup failed: \(shaErr)")
            XCTAssertTrue(shaPlan.contains("certificate leaf[subject.OU] = \"TEAMID5678\""), "\(entry.path) plan: \(shaPlan)")
            XCTAssertTrue(shaPlan.contains("--timestamp=none"), "\(entry.path) Apple Dev SHA-1 should default to --timestamp=none: \(shaPlan)")
            XCTAssertFalse(shaPlan.contains("WRONGTEAM0"), "\(entry.path) matched wrong cert: \(shaPlan)")

            // 3. Explicit --team-id and OWO_TEAM_ID / OWO_DEVELOPMENT_TEAM / APPLE_TEAM_ID precedence (when cert OU is absent).
            let (explicitStatus, explicitPlan, explicitErr) = try runSigningPlan(
                scriptRelativePath: entry.path,
                extraArgs: entry.extraArgs,
                envOverrides: [
                    "OWO_CODESIGN_IDENTITY": "Developer ID Application: No Paren Org",
                    "FAKE_INCLUDE_NO_PAREN": "1",
                    "OWO_TEAM_ID": "EXPLICIT99",
                    "OWO_DEVELOPMENT_TEAM": "DEVTEAM888",
                    "APPLE_TEAM_ID": "APPLETEAM7",
                ]
            )
            XCTAssertEqual(explicitStatus, 0, "\(entry.path) OWO_TEAM_ID override failed: \(explicitErr)")
            XCTAssertTrue(explicitPlan.contains("certificate leaf[subject.OU] = \"EXPLICIT99\""), "\(entry.path) plan: \(explicitPlan)")

            let (flagStatus, flagPlan, flagErr) = try runSigningPlan(
                scriptRelativePath: entry.path,
                extraArgs: entry.extraArgs + ["--team-id", "FLAGTEAM11"],
                envOverrides: [
                    "OWO_CODESIGN_IDENTITY": "Developer ID Application: No Paren Org",
                    "FAKE_INCLUDE_NO_PAREN": "1",
                    "OWO_TEAM_ID": "EXPLICIT99",
                ]
            )
            XCTAssertEqual(flagStatus, 0, "\(entry.path) --team-id override failed: \(flagErr)")
            XCTAssertTrue(flagPlan.contains("certificate leaf[subject.OU] = \"FLAGTEAM11\""), "\(entry.path) plan: \(flagPlan)")

            // 3b. Cross-team --team-id mismatch against a cert whose X.509 subject.OU is known fails closed.
            let (mismatchStatus, _, _) = try runSigningPlan(
                scriptRelativePath: entry.path,
                extraArgs: entry.extraArgs + ["--team-id", "FLAGTEAM11"],
                envOverrides: [
                    "OWO_CODESIGN_IDENTITY": targetIdentity,
                ]
            )
            XCTAssertNotEqual(mismatchStatus, 0, "\(entry.path) must fail closed when --team-id conflicts with cert X.509 subject.OU")

            // 4. Apple Development identity missing from Keychain never falls back to CN parenthesized user ID and fails closed (no silent missing DR).
            let (missingStatus, missingPlan, missingErr) = try runSigningPlan(
                scriptRelativePath: entry.path,
                extraArgs: entry.extraArgs,
                envOverrides: ["OWO_CODESIGN_IDENTITY": "Apple Development: Missing User (USERID9999)"]
            )
            XCTAssertNotEqual(missingStatus, 0, "\(entry.path) must fail closed when identity cannot be resolved; stdout=\(missingPlan)")
            XCTAssertFalse(missingErr.isEmpty, "\(entry.path) missing error diagnostic")
            XCTAssertFalse(missingPlan.contains("USERID9999"), "\(entry.path) must not emit CN suffix: \(missingPlan)")
            XCTAssertFalse(missingPlan.contains("dry-run: dr=="), "\(entry.path) must not emit signing plan on failure: \(missingPlan)")

            // 5. Developer ID Application identity in Keychain uses CN Team ID fallback and defaults to --timestamp.
            let (devIDStatus, devIDPlan, devIDErr) = try runSigningPlan(
                scriptRelativePath: entry.path,
                extraArgs: entry.extraArgs,
                envOverrides: [
                    "OWO_CODESIGN_IDENTITY": "Developer ID Application: Test Org (AB12CD34EF)",
                    "FAKE_INCLUDE_DEVID": "1",
                ]
            )
            XCTAssertEqual(devIDStatus, 0, "\(entry.path) Developer ID fallback failed: \(devIDErr)")
            XCTAssertTrue(devIDPlan.contains("certificate leaf[subject.OU] = \"AB12CD34EF\""), "\(entry.path) plan: \(devIDPlan)")
            XCTAssertTrue(devIDPlan.contains("--options runtime --timestamp "), "\(entry.path) Developer ID must use --timestamp: \(devIDPlan)")
            XCTAssertFalse(devIDPlan.contains("--timestamp=none"), "\(entry.path) Developer ID must not use --timestamp=none: \(devIDPlan)")

            // 6. Invalid OWO_TEAM_ID and empty/invalid --team-id fail closed with exit 2.
            let (badEnvStatus, _, _) = try runSigningPlan(
                scriptRelativePath: entry.path,
                extraArgs: entry.extraArgs,
                envOverrides: [
                    "OWO_CODESIGN_IDENTITY": targetIdentity,
                    "OWO_TEAM_ID": "bad\"inject",
                ]
            )
            XCTAssertEqual(badEnvStatus, 2, "\(entry.path) must reject invalid OWO_TEAM_ID with exit 2")

            let (emptyFlagStatus, _, _) = try runSigningPlan(
                scriptRelativePath: entry.path,
                extraArgs: entry.extraArgs + ["--team-id", ""],
                envOverrides: ["OWO_CODESIGN_IDENTITY": targetIdentity]
            )
            XCTAssertEqual(emptyFlagStatus, 2, "\(entry.path) must reject empty --team-id with exit 2")

            let (badFlagStatus, _, _) = try runSigningPlan(
                scriptRelativePath: entry.path,
                extraArgs: entry.extraArgs + ["--team-id", "bad\"inject"],
                envOverrides: ["OWO_CODESIGN_IDENTITY": targetIdentity]
            )
            XCTAssertEqual(badFlagStatus, 2, "\(entry.path) must reject invalid --team-id with exit 2")
        }
    }

    // MARK: - 8. #94 owod RPC Non-Prompting Guard, Cold-Launch Silence, auth.perm_report & -v DR Verification

    func testOwodRPCActionsRouteThroughNonPromptingPermissionGuardWithStructuredErrors() throws {
        let tmpDir = try makeTempDir("owo-rpc-guard")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let vault = try SpeakVault(rootDirectory: tmpDir, encrypt: false, keyStore: InMemoryKeyStore())
        let clock = ManualSpeakClock(initialMs: 1_000)
        let controller = SpeakController(
            vault: vault,
            hardMute: HardMuteCoordinator(broker: StandaloneHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig()),
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        let registry = SpeakSkinRegistry(initialSkin: "native-minimal")
        let injector = SpeakInputInjector(controller: controller, skinRegistry: registry)
        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: registry,
            injector: injector
        )

        let backend = MockPermissionBackend(
            microphone: .denied,
            speech: .notDetermined,
            accessibility: .denied,
            camera: .notDetermined
        )
        let settingsOpened = LockedCounter()
        let permChanged = LockedCounter()
        let guardEngine = SpeakPermissions(
            adapter: backend,
            cameraExtension: StaticCameraExtensionPort(),
            guiCapable: true,
            clock: clock,
            activateAppForPrompt: { backend.activateAppForPrompt() },
            onOpenSettingsTab: { settingsOpened.increment() },
            onExecuteAction: { _ in XCTFail("RPC pre-flight must never dispatch deferred UI actions") },
            onPermissionsChanged: { permChanged.increment() }
        )
        dispatcher.permissions = guardEngine

        func sendServiceCall(id: UInt64, action: String, arguments: [String: JSONValue] = [:]) -> WireEnvelope {
            do {
                let result = try dispatcher.dispatchRequest(
                    method: "service.call",
                    params: [
                        "service_id": .string("speak"),
                        "action": .string(action),
                        "arguments": .object(arguments),
                    ]
                )
                return .resOk(id: id, result: result)
            } catch let permErr as SpeakPermissionDeniedError {
                return .resErr(id: id, error: permErr.errorObject)
            } catch let ctlErr as OwoCtlError {
                return .resErr(id: id, error: ErrorObject(code: ctlErr.errorCode, message: ctlErr.description, retryable: false))
            } catch {
                return .resErr(id: id, error: ErrorObject(code: .internalError, message: String(describing: error), retryable: false))
            }
        }

        // 1. dictation_start, dictation_toggle (idle), and meeting_start fail closed with structured ErrorCode.forbidden & zero prompts.
        for (idx, action) in ["dictation_start", "dictation_toggle", "meeting_start"].enumerated() {
            let reply = sendServiceCall(id: UInt64(idx + 1), action: action)
            guard case .resErr(let rid, let errObj) = reply else {
                return XCTFail("expected resErr for \(action), got \(String(describing: reply))")
            }
            XCTAssertEqual(rid, UInt64(idx + 1))
            XCTAssertEqual(errObj.code, .forbidden)
            XCTAssertFalse(errObj.retryable)
            XCTAssertNoThrow(try errObj.validate())
            let data = try XCTUnwrap(errObj.data)
            XCTAssertEqual(data["error_code"]?.stringValue, "permission_denied")
            XCTAssertEqual(data["action"]?.stringValue, "speak.\(action)")
            let missing = data["missing_permissions"]?.arrayValue?.compactMap(\.stringValue)
            XCTAssertEqual(missing, ["microphone", "speech"])
            let permMap = try XCTUnwrap(data["permissions"]?.objectValue)
            XCTAssertEqual(permMap["microphone"]?.stringValue, "denied")
            XCTAssertEqual(permMap["speech"]?.stringValue, "not_determined")
            let urls = data["settings_urls"]?.arrayValue?.compactMap(\.stringValue)
            XCTAssertEqual(urls, [SpeakSetupTarget.microphone.settingsURL, SpeakSetupTarget.speech.settingsURL])
            XCTAssertFalse((data["remediation"]?.stringValue ?? "").isEmpty)
        }
        XCTAssertEqual(controller.currentState, .idle)
        XCTAssertEqual(backend.activateCount, 0)
        XCTAssertEqual(backend.micPromptCount, 0)
        XCTAssertEqual(backend.speechPromptCount, 0)
        XCTAssertTrue(backend.openedSettingsURLs.isEmpty)
        XCTAssertEqual(settingsOpened.value, 0)
        XCTAssertNil(guardEngine.pendingAction)
        XCTAssertGreaterThanOrEqual(permChanged.value, 3)

        // 1b. speak.inject dictation-starting events also route through non-prompting guard; cancel/non-starting events stay unblocked.
        let injectStartReply = sendServiceCall(id: 9, action: "inject", arguments: [
            "surface": .string("speak"),
            "events": .array([.object(["kind": .string("key_down"), "key": .string("fn")])]),
        ])
        guard case .resErr(9, let injectErr) = injectStartReply else {
            return XCTFail("expected resErr for speak.inject key_down fn, got \(String(describing: injectStartReply))")
        }
        XCTAssertEqual(injectErr.code, .forbidden)
        XCTAssertEqual(injectErr.data?["action"]?.stringValue, "speak.inject")
        XCTAssertEqual(controller.currentState, .idle)

        let injectCancelReply = sendServiceCall(id: 8, action: "inject", arguments: [
            "surface": .string("speak"),
            "events": .array([.object(["kind": .string("key_tap"), "key": .string("escape")])]),
        ])
        guard case .resOk(8, _) = injectCancelReply else {
            return XCTFail("non-starting speak.inject escape must remain unblocked, got \(String(describing: injectCancelReply))")
        }

        // 2. camera_overlay_set(enabled: true) fails closed with structured ErrorCode.forbidden when Camera not granted; enabled: false succeeds.
        let camDeniedReply = sendServiceCall(id: 10, action: "camera_overlay_set", arguments: ["enabled": .bool(true)])
        guard case .resErr(10, let camErr) = camDeniedReply else {
            return XCTFail("expected resErr for camera_overlay_set(true), got \(String(describing: camDeniedReply))")
        }
        XCTAssertEqual(camErr.code, .forbidden)
        XCTAssertEqual(camErr.data?["missing_permissions"]?.arrayValue?.compactMap(\.stringValue), ["camera"])
        XCTAssertEqual(camErr.data?["settings_urls"]?.arrayValue?.compactMap(\.stringValue), [SpeakSetupTarget.camera.settingsURL])
        XCTAssertEqual(backend.cameraPromptCount, 0)
        XCTAssertTrue(backend.openedSettingsURLs.isEmpty)
        XCTAssertFalse(controller.isCameraOverlayEnabled)

        let camDisableReply = sendServiceCall(id: 11, action: "camera_overlay_set", arguments: ["enabled": .bool(false)])
        guard case .resOk(11, _) = camDisableReply else {
            return XCTFail("expected resOk for camera_overlay_set(false), got \(String(describing: camDisableReply))")
        }

        // 3. Grant Mic + Speech -> dictation_start succeeds; revoking Mic mid-recording never blocks dictation_toggle (stop) or stop/cancel.
        backend.set(microphone: .granted, speech: .granted)
        let startReply = sendServiceCall(id: 20, action: "dictation_start", arguments: ["active_target": .string("cli")])
        guard case .resOk(20, let startRes) = startReply else {
            return XCTFail("expected resOk for dictation_start once granted, got \(String(describing: startReply))")
        }
        XCTAssertEqual(startRes["state"]?.stringValue, "listening")
        XCTAssertTrue(controller.currentState.isListening)

        backend.set(microphone: .denied)
        let stopToggleReply = sendServiceCall(id: 21, action: "dictation_toggle", arguments: ["override_text": .string("stopped cleanly")])
        guard case .resOk(21, let stopRes) = stopToggleReply else {
            return XCTFail("stopping active dictation via dictation_toggle must not be blocked, got \(String(describing: stopToggleReply))")
        }
        XCTAssertEqual(stopRes["toggled_to"]?.stringValue, "done")

        // 4. Grant Camera -> camera_overlay_set(enabled: true) succeeds cleanly without prompting.
        backend.set(camera: .granted)
        let camEnableReply = sendServiceCall(id: 30, action: "camera_overlay_set", arguments: ["enabled": .bool(true)])
        guard case .resOk(30, _) = camEnableReply else {
            return XCTFail("expected resOk for camera_overlay_set(true) once camera granted, got \(String(describing: camEnableReply))")
        }
        XCTAssertTrue(controller.isCameraOverlayEnabled)
        XCTAssertEqual(backend.cameraPromptCount, 0)
    }

    func testColdLaunchNeverOpensSettingsUnprompted() throws {
        let tmpDir = try makeTempDir("owo-cold-launch-progressive")
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let clock = ManualSpeakClock(initialMs: 1_000)
        let vault = try SpeakVault(rootDirectory: tmpDir.appendingPathComponent("vault"), encrypt: false, keyStore: InMemoryKeyStore())
        let controller = SpeakController(
            vault: vault,
            hardMute: HardMuteCoordinator(broker: StandaloneHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig()),
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        let backend = MockPermissionBackend(
            microphone: .notDetermined,
            speech: .notDetermined,
            accessibility: .denied,
            camera: .notDetermined
        )
        let settingsOpened = LockedCounter()
        let coordinator = SpeakInteractionCoordinator(
            controller: controller,
            timerScheduler: FakeSpeakTimerScheduler()
        )
        let guardEngine = SpeakPermissions(
            adapter: backend,
            cameraExtension: StaticCameraExtensionPort(),
            guiCapable: true,
            clock: clock,
            activateAppForPrompt: { backend.activateAppForPrompt() },
            onOpenSettingsTab: { settingsOpened.increment() },
            onExecuteAction: { coordinator.executePendingUserAction($0) }
        )
        coordinator.permissions = guardEngine
        coordinator.syncFromController()

        let registry = SpeakSkinRegistry(initialSkin: "native-minimal")
        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: registry,
            injector: SpeakInputInjector(coordinator: coordinator, skinRegistry: registry)
        )
        dispatcher.permissions = guardEngine

        // 1. Cold coordinator + dispatcher initialization with undetermined/denied permissions never opens Settings or prompts.
        XCTAssertEqual(settingsOpened.value, 0)
        XCTAssertEqual(backend.micPromptCount, 0)
        XCTAssertEqual(backend.speechPromptCount, 0)
        XCTAssertEqual(backend.cameraPromptCount, 0)
        XCTAssertTrue(backend.openedSettingsURLs.isEmpty)

        // 2. Non-interactive owod speak.camera_overlay_set(enabled: true) fails closed without prompting or opening Settings.
        XCTAssertThrowsError(try dispatcher.dispatchRequest(
            method: "service.call",
            params: [
                "service_id": .string("speak"),
                "action": .string("camera_overlay_set"),
                "arguments": .object(["enabled": .bool(true)]),
            ]
        )) { error in
            guard let permErr = error as? SpeakPermissionDeniedError else {
                return XCTFail("expected SpeakPermissionDeniedError for camera_overlay_set, got \(error)")
            }
            XCTAssertEqual(permErr.errorObject.code, .forbidden)
        }
        XCTAssertEqual(settingsOpened.value, 0)
        XCTAssertEqual(backend.cameraPromptCount, 0)
        XCTAssertTrue(backend.openedSettingsURLs.isEmpty)
        coordinator.stop()
    }

    func testAuthPermReportSchemaDeduplicationFailSoftAndTier5MockOwodParity() throws {
        // 1. Canonical owo-authd PermReportRequest schema (`#[serde(deny_unknown_fields)]`, `speech_recognition` slug,
        //    reserved `code_signing` filtered, and optional `!required` `.notDetermined` camera omitted so healthy Macs do not pin auth:permissions.local to Alert).
        let authReportArgs: (SpeakPermissionsSnapshot) -> [String: JSONValue] = { permissions in
            let snapV1 = SpeakSetupStatus(permissions: permissions, extensionStatus: .devBuildNoExtension)
                .permissionsSnapshotV1(guiCapable: true, checkedAtUnixMs: 1_700_000_000_000)
            return AuthPermReport.arguments(
                bundleId: SpeakPermissionsSnapshot.canonicalBundleId,
                snapshot: snapV1,
                permissionId: { SpeakSetupTarget(rawValue: $0.id)?.authdPermissionID }
            )
        }

        let snap = SpeakPermissionsSnapshot(
            microphone: .granted,
            speech: .notDetermined,
            accessibility: .denied,
            camera: .restricted
        )
        let args = authReportArgs(snap)
        XCTAssertEqual(Set(args.keys), ["bundle_id", "permissions"])
        XCTAssertEqual(args["bundle_id"]?.stringValue, "dev.owo-workshop.owo-speak")
        let entries = try XCTUnwrap(args["permissions"]?.arrayValue)
        XCTAssertEqual(entries.count, 4)
        let pairs: [(String, String)] = entries.compactMap { item in
            guard let obj = item.objectValue,
                  Set(obj.keys) == ["permission", "status"],
                  let p = obj["permission"]?.stringValue,
                  let s = obj["status"]?.stringValue
            else { return nil }
            return (p, s)
        }
        XCTAssertEqual(pairs.map(\.0), ["microphone", "speech_recognition", "accessibility", "camera"])
        XCTAssertEqual(pairs.map(\.1), ["granted", "not_determined", "denied", "restricted"])

        // Optional camera == .notDetermined is omitted while required speech == .notDetermined is always reported.
        let healthyNoCam = SpeakPermissionsSnapshot(
            microphone: .granted,
            speech: .granted,
            accessibility: .granted,
            camera: .notDetermined
        )
        let healthyNoCamSnap = SpeakSetupStatus(permissions: healthyNoCam, extensionStatus: .devBuildNoExtension)
            .permissionsSnapshotV1(guiCapable: true, checkedAtUnixMs: 1_700_000_000_000)
        let healthyEntries = try XCTUnwrap(authReportArgs(healthyNoCam)["permissions"]?.arrayValue)
        let healthyIds = healthyEntries.compactMap { $0.objectValue?["permission"]?.stringValue }
        XCTAssertEqual(healthyIds, ["microphone", "speech_recognition", "accessibility"])
        let healthyPairs = AuthPermReport.filteredPairs(
            from: healthyNoCamSnap,
            permissionId: { SpeakSetupTarget(rawValue: $0.id)?.authdPermissionID }
        )
        let deniedCamSnap = SpeakSetupStatus(
            permissions: SpeakPermissionsSnapshot(microphone: .granted, speech: .granted, accessibility: .granted, camera: .denied),
            extensionStatus: .devBuildNoExtension
        ).permissionsSnapshotV1(guiCapable: true, checkedAtUnixMs: 1_700_000_000_000)
        XCTAssertNotEqual(
            healthyPairs,
            AuthPermReport.filteredPairs(from: deniedCamSnap, permissionId: { SpeakSetupTarget(rawValue: $0.id)?.authdPermissionID })
        )
        // Reserved `code_signing` is always filtered out by OwoKit.AuthPermReport.
        XCTAssertTrue(AuthPermReport.filteredPairs(from: [
            AuthPermReportEntry(permission: AuthPermReport.reservedCodeSigningId, status: .denied, required: true),
        ]).isEmpty)

        // 2. Dispatcher deduplication, fail-soft error recovery, and standalone suppression.
        let tmpDir = try makeTempDir("owo-auth-perm-report")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let vault = try SpeakVault(rootDirectory: tmpDir.appendingPathComponent("vault"), encrypt: false, keyStore: InMemoryKeyStore())
        let clock = ManualSpeakClock(initialMs: 1_000)
        let publishedStates = LockedArray<StatePublishParams>()
        let controller = SpeakController(
            vault: vault,
            hardMute: HardMuteCoordinator(broker: StandaloneHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig()),
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: FixtureASREngine(),
            clock: clock,
            statePublisher: { publishedStates.append($0) }
        )
        let registry = SpeakSkinRegistry(initialSkin: "native-minimal")
        let injector = SpeakInputInjector(controller: controller, skinRegistry: registry)
        let reportedPayloads = LockedArray<[String: JSONValue]>()
        let reportErrors = LockedArray<String>()
        let failNextReport = LockedFlag(false)
        let standaloneFlag = LockedFlag(false)

        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: registry,
            injector: injector,
            authReportQueue: nil
        )
        let reportPlane = SpeakFakeControlPlane(
            standalone: standaloneFlag.get(),
            onReport: { payload in
                if failNextReport.get() {
                    throw OwoCtlError.remoteError(ErrorObject(code: .unavailable, message: "auth restarting", retryable: true))
                }
                reportedPayloads.append(payload)
            }
        )
        SpeakTestPlanes.bind(dispatcher, reportPlane)
        dispatcher.onAuthPermReportError = { err in reportErrors.append(String(describing: err)) }
        dispatcher.permissions = dispatcher.makePermissions(
            adapter: MockPermissionBackend(microphone: .granted, speech: .notDetermined, accessibility: .denied, camera: .restricted),
            cameraExtension: StaticCameraExtensionPort(),
            guiCapable: true,
            clock: clock
        )

        let status1 = SpeakSetupStatus(permissions: snap, extensionStatus: .devBuildNoExtension)
        dispatcher.publishPermissionsSnapshot(status: status1, guiCapable: true)
        dispatcher.publishPermissionsSnapshot(status: status1, guiCapable: true)
        XCTAssertEqual(reportedPayloads.items.count, 1, "identical snapshots must deduplicate auth.perm_report")
        XCTAssertEqual(reportedPayloads.items.first, args)

        // Fail soft when authd returns remoteError -> StateTable still publishes, error logged, next call retries.
        let snap2 = SpeakPermissionsSnapshot(microphone: .granted, speech: .granted, accessibility: .denied, camera: .denied)
        let status2 = SpeakSetupStatus(permissions: snap2, extensionStatus: .devBuildNoExtension)
        failNextReport.set(true)
        let stateCountBefore = publishedStates.items.count
        dispatcher.publishPermissionsSnapshot(status: status2, guiCapable: true)
        XCTAssertEqual(publishedStates.items.count, stateCountBefore + 1)
        XCTAssertEqual(reportErrors.items.count, 1)
        XCTAssertEqual(reportedPayloads.items.count, 1)

        failNextReport.set(false)
        dispatcher.publishPermissionsSnapshot(status: status2, guiCapable: true)
        XCTAssertEqual(reportedPayloads.items.count, 2, "failed auth.perm_report must not latch dedup cache")
        XCTAssertEqual(reportedPayloads.items.last, authReportArgs(snap2))

        // Standalone mode skips auth.perm_report cleanly.
        standaloneFlag.set(true)
        reportPlane.standalone = true
        let snap3 = SpeakPermissionsSnapshot(microphone: .granted, speech: .granted, accessibility: .granted, camera: .granted)
        dispatcher.publishPermissionsSnapshot(status: SpeakSetupStatus(permissions: snap3, extensionStatus: .active), guiCapable: true)
        XCTAssertEqual(reportedPayloads.items.count, 2)

        // 2b. Resetting generation cancels any pending async auth.perm_report retry so stale pre-reconnect state cannot overwrite fresh state.
        let retryQueue = DispatchQueue(label: "dev.owo-workshop.owo-speak.test-auth-retry")
        let retryReports = LockedArray<[String: JSONValue]>()
        let retryAttempts = LockedCounter()
        let retryErrors = LockedCounter()
        let firstFailSeen = expectation(description: "initial async auth.perm_report failed before scheduling retry")
        let proceedAfterReset = DispatchSemaphore(value: 0)
        defer { proceedAfterReset.signal() }
        let retryFail = LockedFlag(true)
        let retryDispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: registry,
            injector: injector,
            authReportQueue: retryQueue
        )
        SpeakTestPlanes.bind(retryDispatcher, SpeakFakeControlPlane(
            standalone: false,
            onReport: { payload in
                retryAttempts.increment()
                if retryFail.get() {
                    throw OwoCtlError.remoteError(ErrorObject(code: .unavailable, message: "auth starting", retryable: true))
                }
                retryReports.append(payload)
            }
        ))
        // Pause serial retryQueue inside onAuthPermReportError so slow CI runners cannot fire the retry before resetAuthPermReportGuard().
        retryDispatcher.onAuthPermReportError = { _ in
            if retryErrors.incrementAndGet() == 1 {
                firstFailSeen.fulfill()
                _ = proceedAfterReset.wait(timeout: .now() + .seconds(5))
            }
        }
        let retryPermissions = retryDispatcher.makePermissions(
            adapter: MockPermissionBackend(microphone: .granted, speech: .notDetermined, accessibility: .denied, camera: .restricted),
            cameraExtension: StaticCameraExtensionPort(),
            guiCapable: true,
            clock: clock
        )
        retryPermissions.authPermRetryDelaysSec = [0.04]
        retryDispatcher.permissions = retryPermissions
        retryDispatcher.publishPermissionsSnapshot(status: status1, guiCapable: true)
        wait(for: [firstFailSeen], timeout: 5.0)
        XCTAssertEqual(retryAttempts.value, 1)
        retryFail.set(false)
        retryDispatcher.resetAuthPermReportGuard()
        proceedAfterReset.signal()
        Thread.sleep(forTimeInterval: 0.12)
        retryQueue.sync {}
        XCTAssertEqual(retryAttempts.value, 1, "resetAuthPermReportGuard must fence pending retries from prior generation")
        XCTAssertTrue(retryReports.items.isEmpty)

        // Fresh publish in the new generation succeeds cleanly without interference from the fenced retry.
        retryDispatcher.publishPermissionsSnapshot(status: status2, guiCapable: true)
        retryQueue.sync {}
        XCTAssertEqual(retryAttempts.value, 2)
        XCTAssertEqual(retryReports.items, [authReportArgs(snap2)])

        // 3. Tier 5 live mock-owod AF_UNIX parity: verifies outbound auth.perm_report + inbound guarded dictation_start + reconnect re-report.
        let sockPath = tmpDir.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let receivedPermReports = LockedArray<[String: JSONValue]>()
        let inboundRpcReplies = LockedArray<WireEnvelope>()
        let reconnectGuiCapable = LockedArray<Bool>()
        let serverErr = LockedArray<String>()
        let firstReportReceived = expectation(description: "mock owod received initial auth.perm_report")
        let reconnectReportReceived = expectation(description: "mock owod received post-reconnect auth.perm_report")
        let rpcReplyReceived = expectation(description: "mock owod received guarded dictation_start FORBIDDEN reply")
        let serverDone = expectation(description: "mock owod background server completed cleanly")

        let serverStopping = LockedFlag(false)
        let authClientGroup = DispatchGroup()

        DispatchQueue.global().async {
            defer { serverDone.fulfill() }
            do {
                let (in1, out1) = try MockOwodWire.acceptHandshakePair(
                    on: server,
                    inSessionId: "ses_0000000000000091",
                    outSessionId: "ses_0000000000000092"
                )
                defer { in1.close(); out1.close() }

                let authClient1Box = UncheckedStreamBox(try server.acceptVerified(timeoutMs: 5_000))
                defer { authClient1Box.stream.close() }
                defer {
                    serverStopping.set(true)
                    authClient1Box.stream.shutdown()
                    if authClientGroup.wait(timeout: .now() + 5.0) != .success {
                        serverErr.append("auth-reconnect reader timed out during teardown")
                    }
                }
                guard case .req(let ah1, "hello", let ah1Params) = try MockOwodWire.readEnv(authClient1Box.stream),
                      ah1Params["role"]?.stringValue == "client"
                else {
                    throw OwoCtlError.invalidFrame("expected role=client hello on auth slot")
                }
                try MockOwodWire.writeEnv(.resOk(id: ah1, result: [
                    "protocol": .string("owo-ctl"),
                    "negotiated_protocol_version": .string("2.0.0"),
                    "server_protocol_version": .string("2.0.0"),
                    "server_min_protocol_version": .string("2.0.0"),
                    "daemon_version": .string("2.0.0"),
                    "session_id": .string("ses_0000000000000095"),
                    "max_frame_bytes": .int(262_144),
                    "ping_interval_ms": .int(0),
                    "idle_timeout_ms": .int(45_000),
                    "capabilities": .array([.string("commands")]),
                    "snapshot": .object(["config_rev": .int(1)]),
                    "features": .array([.string(FEATURE_INBAND_STREAMS)]),
                    "hub_epoch": .int(1),
                ]), to: authClient1Box.stream)

                let outReq = try MockOwodWire.readEnv(authClient1Box.stream)
                if case .req(let oid, "service.call", let params) = outReq,
                   params["service_id"]?.stringValue == "auth",
                   params["action"]?.stringValue == "perm_report",
                   params["call_stack"]?.arrayValue?.compactMap(\.stringValue) == [SpeakConstants.serviceID],
                   let argObj = params["arguments"]?.objectValue {
                    receivedPermReports.append(argObj)
                    try MockOwodWire.writeEnv(.resOk(id: oid, result: ["reported_count": .int(3)]), to: authClient1Box.stream)
                    firstReportReceived.fulfill()
                } else {
                    throw OwoCtlError.invalidFrame("unexpected auth-slot frame: \(outReq)")
                }

                // Send inbound service.call speak.dictation_start while mic is denied -> expect FORBIDDEN reply.
                try MockOwodWire.writeEnv(.req(id: 901, method: "service.call", params: [
                    "service_id": .string("speak"),
                    "action": .string("dictation_start"),
                    "arguments": .object([:]),
                ]), to: in1)
                while true {
                    let frame = try MockOwodWire.readEnv(in1)
                    if case .req(let pid, "state.publish", _) = frame {
                        try MockOwodWire.writeEnv(.resOk(id: pid, result: ["ok": .bool(true)]), to: in1)
                        continue
                    }
                    if case .req(let eid, "events.emit", _) = frame {
                        try MockOwodWire.writeEnv(.resOk(id: eid, result: ["emitted": .bool(true)]), to: in1)
                        continue
                    }
                    inboundRpcReplies.append(frame)
                    rpcReplyReceived.fulfill()
                    break
                }

                // Accept reconnected product session; reconnectToOwod preserves the pooled "auth" slot on authClient1Box.
                let (in2, out2) = try MockOwodWire.acceptHandshakePair(
                    on: server,
                    inSessionId: "ses_0000000000000093",
                    outSessionId: "ses_0000000000000094"
                )
                defer { in2.close(); out2.close() }

                authClientGroup.enter()
                DispatchQueue.global().async {
                    defer { authClientGroup.leave() }
                    do {
                        let outReq2 = try MockOwodWire.readEnv(authClient1Box.stream)
                        if case .req(let oid2, "service.call", let params2) = outReq2,
                           params2["service_id"]?.stringValue == "auth",
                           params2["action"]?.stringValue == "perm_report",
                           params2["call_stack"]?.arrayValue?.compactMap(\.stringValue) == [SpeakConstants.serviceID],
                           let argObj2 = params2["arguments"]?.objectValue {
                            receivedPermReports.append(argObj2)
                            try MockOwodWire.writeEnv(.resOk(id: oid2, result: ["reported_count": .int(3)]), to: authClient1Box.stream)
                            reconnectReportReceived.fulfill()
                        } else {
                            throw OwoCtlError.invalidFrame("unexpected post-reconnect auth-slot frame: \(outReq2)")
                        }
                    } catch {
                        if !serverStopping.get() {
                            serverErr.append("auth-reconnect: \(error)")
                        }
                    }
                }

                while reconnectGuiCapable.items.isEmpty {
                    let frame = try MockOwodWire.readEnv(in2)
                    if case .req(let pid, "state.publish", let p) = frame {
                        if p["key"]?.stringValue == "permissions",
                           let gui = p["payload"]?.objectValue?["gui_capable"]?.boolValue {
                            reconnectGuiCapable.append(gui)
                        }
                        try MockOwodWire.writeEnv(.resOk(id: pid, result: ["ok": .bool(true)]), to: in2)
                    } else if case .req(let eid, "events.emit", _) = frame {
                        try MockOwodWire.writeEnv(.resOk(id: eid, result: ["emitted": .bool(true)]), to: in2)
                    }
                }
                if authClientGroup.wait(timeout: .now() + 5.0) != .success {
                    throw OwoCtlError.timeout("post-reconnect auth.perm_report timed out")
                }
                try MockOwodWire.writeEnv(.ping(tsMs: 456), to: in2)
                _ = try MockOwodWire.readEnv(in2)
                serverStopping.set(true)
                in2.close()
            } catch {
                serverErr.append(String(describing: error))
            }
        }

        let stack = try OwodProductLink.assemble(
            options: try SpeakCLIOptions.parse(["owo-speak", "--headless"]),
            socketPath: sockPath,
            vaultRoot: tmpDir.appendingPathComponent("live-vault"),
            lkgConfigURL: tmpDir.appendingPathComponent("live-lkg.json"),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmpDir.path]
        )
        defer { stack.close() }

        let mockBackend = MockPermissionBackend(microphone: .denied, speech: .granted, accessibility: .denied, camera: .notDetermined)
        stack.dispatcher.permissions = stack.dispatcher.makePermissions(
            adapter: mockBackend,
            cameraExtension: StaticCameraExtensionPort(
                snapshot: CameraExtensionSnapshot(extensionStatus: .devBuildNoExtension)
            ),
            guiCapable: false,
            clock: stack.controller.clock
        )
        stack.dispatcher.publishPermissionsSnapshot(guiCapable: false, watchingTargets: [])

        wait(for: [firstReportReceived], timeout: 5.0)
        XCTAssertNotNil(stack.inboundSession)
        try stack.serve(maxRequests: 1, pollIntervalMs: 250)
        wait(for: [rpcReplyReceived], timeout: 5.0)

        guard case .resErr(901, let wireErr) = inboundRpcReplies.items.first else {
            return XCTFail("expected FORBIDDEN wire reply for dictation_start, got \(inboundRpcReplies.items)")
        }
        XCTAssertEqual(wireErr.code, .forbidden)
        XCTAssertEqual(wireErr.data?["missing_permissions"]?.arrayValue?.compactMap(\.stringValue), ["microphone"])

        // Reconnect directly (testing reconnectToOwod self-resetting dedup guard) -> re-sends auth.perm_report and preserves gui_capable=false!
        var reconnectMachine = ReconnectMachine(seed: 42)
        _ = try stack.reconnectToOwod(machine: &reconnectMachine)
        try stack.serve(maxRequests: 1, pollIntervalMs: 250)
        wait(for: [reconnectReportReceived, serverDone], timeout: 5.0)

        XCTAssertTrue(serverErr.items.isEmpty, "mock owod errors: \(serverErr.items)")
        XCTAssertEqual(reconnectGuiCapable.items, [false], "headless reconnect must keep gui_capable=false")
        XCTAssertEqual(receivedPermReports.items.count, 2)
        XCTAssertEqual(receivedPermReports.items[0], authReportArgs(mockBackend.snapshot()))
        XCTAssertEqual(receivedPermReports.items[1], authReportArgs(mockBackend.snapshot()))
    }

    func testOwoMacrosPinStaysInSyncAcrossPackageSwiftAndResolvedFiles() throws {
        let root = repoRootURL()
        let packageSwift = try String(contentsOf: root.appendingPathComponent("Package.swift"), encoding: .utf8)
        XCTAssertTrue(
            packageSwift.contains(#".package(path: "../owo-sdk")"#),
            "Package.swift must use local monorepo path dependency .package(path: \"../owo-sdk\")"
        )
        XCTAssertFalse(
            packageSwift.contains("owo-macros.git"),
            "Package.swift must not reference remote owo-macros.git URL"
        )
        XCTAssertFalse(
            packageSwift.contains(#".package(path: "../owo-macros")"#),
            "Package.swift must not host the shared SDK through owo-macros"
        )

        for relPath in [
            "Package.resolved",
            "Xcode/OwOSpeak.xcodeproj/project.xcworkspace/xcshareddata/swiftpm/Package.resolved",
        ] {
            let resolvedURL = root.appendingPathComponent(relPath)
            XCTAssertFalse(
                FileManager.default.fileExists(atPath: resolvedURL.path),
                "stale Package.resolved must be removed in monorepo: \(relPath)"
            )
        }
    }

    func testLocalDevBundleDefaultsHardenedRuntimeAndEnforcesVerboseVerify() throws {
        let tmpDir = try makeTempDir("owo-speak-hr-verify")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let fakeSecurity = tmpDir.appendingPathComponent("security")
        try """
        #!/usr/bin/env bash
        set -euo pipefail
        if [ "${1:-}" = "find-identity" ]; then
          printf '  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA "Developer ID Application: Test Org (AB12CD34EF)"\\n'
          exit 0
        fi
        exit 1
        """.write(to: fakeSecurity, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeSecurity.path)

        // 1. Default `scripts/bundle-app.sh --print-signing-plan` (WITHOUT --hardened-runtime) preserves --options runtime.
        let bundleScript = repoRootURL().appendingPathComponent("scripts/bundle-app.sh").path
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/bash")
        proc.arguments = [bundleScript, "--print-signing-plan"]
        var env = ProcessInfo.processInfo.environment
        for key in ["OWO_TEAM_ID", "OWO_DEVELOPMENT_TEAM", "APPLE_TEAM_ID", "OWO_DEV_CERT"] {
            env.removeValue(forKey: key)
        }
        let basePath = env["PATH"] ?? "/usr/bin:/bin"
        env["PATH"] = "\(tmpDir.path):\(basePath)"
        env["OWO_CODESIGN_IDENTITY"] = "Developer ID Application: Test Org (AB12CD34EF)"
        proc.environment = env
        let outPipe = Pipe()
        proc.standardOutput = outPipe
        try proc.run()
        proc.waitUntilExit()
        XCTAssertEqual(proc.terminationStatus, 0)
        let defaultPlan = try XCTUnwrap(String(data: outPipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8))
        let signRange = try XCTUnwrap(defaultPlan.range(of: "--sign "))
        let runtimeRange = try XCTUnwrap(defaultPlan.range(of: "--options runtime"))
        XCTAssertLessThan(signRange.lowerBound, runtimeRange.lowerBound)

        // 2. Both signing scripts delegate to unified root scripts/codesign-owo.sh (signing-common.sh deleted),
        //    and root scripts/codesign-owo.sh enforces `codesign --verify --deep --strict -v` + 4-OID DR + zero cdhash.
        XCTAssertFalse(
            FileManager.default.fileExists(atPath: repoRootURL().appendingPathComponent("scripts/signing-common.sh").path),
            "swift/owo-speak/scripts/signing-common.sh must be deleted in favor of root scripts/codesign-owo.sh"
        )
        let bundleSrc = try String(contentsOfFile: bundleScript, encoding: .utf8)
        let releaseSrc = try String(contentsOf: repoRootURL().appendingPathComponent("scripts/build-release-app.sh"), encoding: .utf8)
        let rootCodesignURL = repoRootURL()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("scripts/codesign-owo.sh")
        let rootCodesignSrc = try String(contentsOf: rootCodesignURL, encoding: .utf8)
        XCTAssertTrue(bundleSrc.contains("scripts/codesign-owo.sh"))
        XCTAssertTrue(releaseSrc.contains("scripts/codesign-owo.sh"))
        XCTAssertTrue(rootCodesignSrc.contains("codesign --verify --deep --strict -v"))
        XCTAssertTrue(rootCodesignSrc.contains("1.2.840.113635.100.6.2.6"))
        XCTAssertTrue(rootCodesignSrc.contains("1.2.840.113635.100.6.1.13"))
        XCTAssertTrue(rootCodesignSrc.contains("1.2.840.113635.100.6.2.1"))
        XCTAssertTrue(rootCodesignSrc.contains("1.2.840.113635.100.6.1.2"))
        XCTAssertTrue(rootCodesignSrc.contains("cdhash"))
    }

    func testSigningHardeningAdhocGateBundleVersionHardenedRuntimeAndXPCVerify() throws {
        let tmpDir = try makeTempDir("owo-sign-harden")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        let binDir = tmpDir.appendingPathComponent("bin", isDirectory: true)
        try FileManager.default.createDirectory(at: binDir, withIntermediateDirectories: true)

        let bundleScript = repoRootURL().appendingPathComponent("scripts/bundle-app.sh").path
        let releaseScript = repoRootURL().appendingPathComponent("scripts/build-release-app.sh").path

        let owoDevSHA = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"
        let devIdSHA = "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC"
        let fakeSecurity = binDir.appendingPathComponent("security")
        let securityBody = """
        #!/usr/bin/env bash
        set -euo pipefail
        mode="${FAKE_SECURITY_MODE:-empty}"
        if [ "${1:-}" = "find-identity" ]; then
          if [ "$mode" = "owodev" ]; then
            printf '  1) %s "OwO Dev"\\n' "\(owoDevSHA)"
            exit 0
          fi
          if [ "$mode" = "devid" ]; then
            printf '  1) %s "Developer ID Application: Test Org (AB12CD34EF)"\\n' "\(devIdSHA)"
            exit 0
          fi
        fi
        exit 0
        """
        try Data(securityBody.utf8).write(to: fakeSecurity)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeSecurity.path)

        let xcodeSentinel = tmpDir.appendingPathComponent("xcodebuild-invoked")
        let xcodeArgsLog = tmpDir.appendingPathComponent("xcodebuild-args.log")
        let fakeXcodebuild = binDir.appendingPathComponent("xcodebuild")
        let appPlistTemplate = repoRootURL().appendingPathComponent("Packaging/Info.plist").path
        let xpcPlistTemplate = repoRootURL().appendingPathComponent("Packaging/XPC-Info.plist").path
        let componentTemplate = repoRootURL().appendingPathComponent("owo-component.json").path
        let xcodeBody = """
        #!/usr/bin/env bash
        set -euo pipefail
        touch "\(xcodeSentinel.path)"
        printf '%s\\n' "$*" > "\(xcodeArgsLog.path)"
        derived=""
        config="Release"
        while [ "$#" -gt 0 ]; do
          case "$1" in
            -derivedDataPath) derived="$2"; shift 2 ;;
            -configuration) config="$2"; shift 2 ;;
            *) shift ;;
          esac
        done
        if [ "${FAKE_XCODE_CREATE_APP:-0}" = "1" ] && [ -n "$derived" ]; then
          app="$derived/Build/Products/$config/OwO Speak.app"
          xpc="$app/Contents/XPCServices/dev.owo-workshop.owo-core-xpc.xpc"
          sysx="$app/Contents/Library/SystemExtensions/dev.owo-workshop.owo-speak.camera-extension.systemextension"
          mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$xpc/Contents/MacOS" "$sysx/Contents/MacOS"
          cp /usr/bin/true "$app/Contents/MacOS/owo-speak"
          cp /usr/bin/true "$xpc/Contents/MacOS/owo-core-xpc"
          cp /usr/bin/true "$sysx/Contents/MacOS/dev.owo-workshop.owo-speak.camera-extension"
          chmod 0755 "$app/Contents/MacOS/owo-speak" "$xpc/Contents/MacOS/owo-core-xpc" "$sysx/Contents/MacOS/dev.owo-workshop.owo-speak.camera-extension"
          cp "\(appPlistTemplate)" "$app/Contents/Info.plist"
          cp "\(xpcPlistTemplate)" "$xpc/Contents/Info.plist"
          cp "\(componentTemplate)" "$app/Contents/Resources/owo-component.json"
          cat > "$sysx/Contents/Info.plist" <<'PLIST'
        <?xml version="1.0" encoding="UTF-8"?>
        <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
        <plist version="1.0">
        <dict>
          <key>CFBundleIdentifier</key>
          <string>dev.owo-workshop.owo-speak.camera-extension</string>
          <key>CFBundleShortVersionString</key>
          <string>2.0.0</string>
          <key>CFBundleVersion</key>
          <string>2.0.0</string>
          <key>CMIOExtension</key>
          <dict>
            <key>CMIOExtensionMachServiceName</key>
            <string>AB12CD34EF.dev.owo-workshop.owo-speak.camera-extension</string>
          </dict>
        </dict>
        </plist>
        PLIST
        fi
        exit 0
        """
        try Data(xcodeBody.utf8).write(to: fakeXcodebuild)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeXcodebuild.path)

        func runBash(_ args: [String], envOverrides: [String: String] = [:], prependBin: Bool = true) throws -> (Int32, String, String) {
            let proc = Process()
            proc.executableURL = URL(fileURLWithPath: "/bin/bash")
            proc.arguments = args
            var env = ProcessInfo.processInfo.environment
            for key in ["OWO_TEAM_ID", "OWO_DEVELOPMENT_TEAM", "APPLE_TEAM_ID", "OWO_CODESIGN_IDENTITY", "OWO_DEV_CERT", "OWO_RELEASE_VERSION"] {
                env.removeValue(forKey: key)
            }
            if prependBin {
                let basePath = env["PATH"] ?? "/usr/bin:/bin"
                env["PATH"] = "\(binDir.path):\(basePath)"
            }
            for (k, v) in envOverrides {
                env[k] = v
            }
            proc.environment = env
            let outPipe = Pipe()
            let errPipe = Pipe()
            proc.standardOutput = outPipe
            proc.standardError = errPipe
            try proc.run()
            proc.waitUntilExit()
            let out = String(data: outPipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
            let err = String(data: errPipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
            return (proc.terminationStatus, out, err)
        }

        // 1. Both scripts reject "-", "OwO Dev", SHA-1 of "OwO Dev", and empty Keychain unless --allow-adhoc is passed.
        for script in [bundleScript, releaseScript] {
            let (dashSt, _, dashErr) = try runBash([script, "--print-signing-plan"], envOverrides: ["OWO_CODESIGN_IDENTITY": "-"])
            XCTAssertNotEqual(dashSt, 0, "\(script) must reject '-' without --allow-adhoc")
            XCTAssertTrue(dashErr.contains("--allow-adhoc"), "\(script) stderr for '-': \(dashErr)")

            let (devSt, _, devErr) = try runBash(
                [script, "--print-signing-plan"],
                envOverrides: ["OWO_CODESIGN_IDENTITY": "OwO Dev", "FAKE_SECURITY_MODE": "owodev"]
            )
            XCTAssertNotEqual(devSt, 0, "\(script) must reject 'OwO Dev' without --allow-adhoc")
            XCTAssertTrue(devErr.contains("--allow-adhoc"), "\(script) stderr for 'OwO Dev': \(devErr)")

            let (shaDevStatus, _, shaDevErr) = try runBash(
                [script, "--print-signing-plan"],
                envOverrides: ["OWO_CODESIGN_IDENTITY": owoDevSHA, "FAKE_SECURITY_MODE": "owodev", "OWO_TEAM_ID": "AB12CD34EF"]
            )
            XCTAssertNotEqual(shaDevStatus, 0, "\(script) must reject SHA-1 of OwO Dev without --allow-adhoc")
            XCTAssertTrue(shaDevErr.contains("--allow-adhoc"), "\(script) SHA-1 OwO Dev stderr: \(shaDevErr)")

            // Legacy OWO_DEV_CERT="OwO Dev" is also rejected without --allow-adhoc.
            let (legacyDevSt, _, legacyDevErr) = try runBash(
                [script, "--print-signing-plan"],
                envOverrides: ["OWO_DEV_CERT": "OwO Dev", "FAKE_SECURITY_MODE": "owodev"]
            )
            XCTAssertNotEqual(legacyDevSt, 0, "\(script) must reject OWO_DEV_CERT='OwO Dev' without --allow-adhoc")
            XCTAssertTrue(legacyDevErr.contains("--allow-adhoc"), "\(script) OWO_DEV_CERT stderr: \(legacyDevErr)")

            // Generic "Developer ID Application" selector and Developer ID SHA-1 both default to --timestamp.
            let (genDevIdSt, genDevIdPlan, genDevIdErr) = try runBash(
                [script, "--print-signing-plan", "--team-id", "AB12CD34EF"],
                envOverrides: ["OWO_CODESIGN_IDENTITY": "Developer ID Application", "FAKE_SECURITY_MODE": "devid"]
            )
            XCTAssertEqual(genDevIdSt, 0, "\(script) generic Developer ID failed: \(genDevIdErr)")
            XCTAssertTrue(genDevIdPlan.contains("--options runtime --timestamp "), "\(script) generic Developer ID must use --timestamp: \(genDevIdPlan)")
            XCTAssertFalse(genDevIdPlan.contains("--timestamp=none"), "\(script) generic Developer ID plan: \(genDevIdPlan)")

            let (shaDevIdSt, shaDevIdPlan, shaDevIdErr) = try runBash(
                [script, "--print-signing-plan", "--team-id", "AB12CD34EF"],
                envOverrides: ["OWO_CODESIGN_IDENTITY": devIdSHA.lowercased(), "FAKE_SECURITY_MODE": "devid"]
            )
            XCTAssertEqual(shaDevIdSt, 0, "\(script) Developer ID SHA-1 failed: \(shaDevIdErr)")
            XCTAssertTrue(shaDevIdPlan.contains("--options runtime --timestamp "), "\(script) Developer ID SHA-1 must use --timestamp: \(shaDevIdPlan)")
            XCTAssertFalse(shaDevIdPlan.contains("--timestamp=none"), "\(script) Developer ID SHA-1 plan: \(shaDevIdPlan)")

            let (noCertStatus, _, _) = try runBash([script, "--print-signing-plan"], envOverrides: ["FAKE_SECURITY_MODE": "empty"])
            XCTAssertNotEqual(noCertStatus, 0, "\(script) must fail closed when no cert exists without --allow-adhoc")

            // With --allow-adhoc: "-", "OwO Dev", and empty Keychain fallback all succeed with --options runtime and zero Apple DR.
            let (adhocDashStatus, adhocDashPlan, adhocDashErr) = try runBash(
                [script, "--print-signing-plan", "--allow-adhoc"],
                envOverrides: ["OWO_CODESIGN_IDENTITY": "-"]
            )
            XCTAssertEqual(adhocDashStatus, 0, "\(script) --allow-adhoc '-' failed: \(adhocDashErr)")
            XCTAssertTrue(adhocDashPlan.contains("--sign - --options runtime"), "\(script) plan: \(adhocDashPlan)")
            XCTAssertFalse(adhocDashPlan.contains("anchor apple generic"), "\(script) ad-hoc must not emit Apple DR: \(adhocDashPlan)")

            let (adhocDevStatus, adhocDevPlan, adhocDevErr) = try runBash(
                [script, "--print-signing-plan", "--allow-adhoc"],
                envOverrides: ["OWO_CODESIGN_IDENTITY": "OwO Dev", "FAKE_SECURITY_MODE": "owodev"]
            )
            XCTAssertEqual(adhocDevStatus, 0, "\(script) --allow-adhoc 'OwO Dev' failed: \(adhocDevErr)")
            XCTAssertTrue(adhocDevPlan.contains("--options runtime --timestamp=none"), "\(script) plan: \(adhocDevPlan)")
            XCTAssertFalse(adhocDevPlan.contains("anchor apple generic"), "\(script) OwO Dev must not emit Apple DR: \(adhocDevPlan)")

            let (fallbackStatus, fallbackPlan, fallbackErr) = try runBash(
                [script, "--print-signing-plan", "--allow-adhoc"],
                envOverrides: ["FAKE_SECURITY_MODE": "empty"]
            )
            XCTAssertEqual(fallbackStatus, 0, "\(script) --allow-adhoc fallback failed: \(fallbackErr)")
            XCTAssertTrue(fallbackPlan.contains("--sign - --options runtime"), "\(script) fallback plan: \(fallbackPlan)")

            // Empty --bundle-version fails closed with exit 2.
            let (emptyBV1, _, _) = try runBash([script, "--bundle-version", ""])
            XCTAssertEqual(emptyBV1, 2, "\(script) must reject empty --bundle-version")
            let (emptyBV2, _, _) = try runBash([script, "--bundle-version="])
            XCTAssertEqual(emptyBV2, 2, "\(script) must reject empty --bundle-version=")
        }

        // 2. build-release-app.sh fails closed before xcodebuild when no cert exists, on rejected --sign-identity, empty --sign-identity, or invalid --notarize-profile combos.
        let (emptySignIdSt, _, _) = try runBash([releaseScript, "--sign-identity", ""])
        XCTAssertEqual(emptySignIdSt, 2, "empty --sign-identity must exit 2")
        let (signIdDashSt, _, _) = try runBash([releaseScript, "--print-signing-plan", "--sign-identity", "-"])
        XCTAssertNotEqual(signIdDashSt, 0, "--sign-identity - must be rejected without --allow-adhoc")
        let (relNoCertStatus, _, _) = try runBash([releaseScript, "--out", tmpDir.appendingPathComponent("rel-out").path], envOverrides: ["FAKE_SECURITY_MODE": "empty"])
        XCTAssertNotEqual(relNoCertStatus, 0)
        XCTAssertFalse(FileManager.default.fileExists(atPath: xcodeSentinel.path), "build-release-app.sh must fail before xcodebuild when no cert exists")
        let (notaryAdhocSt, _, _) = try runBash([releaseScript, "--allow-adhoc", "--notarize-profile", "test-prof", "--out", tmpDir.appendingPathComponent("rel-out").path], envOverrides: ["FAKE_SECURITY_MODE": "empty"])
        XCTAssertEqual(notaryAdhocSt, 2, "notarizing an ad-hoc build must fail closed with exit 2 before xcodebuild")
        let (notaryUnsignedSt, _, _) = try runBash([releaseScript, "--unsigned", "--notarize-profile", "test-prof", "--out", tmpDir.appendingPathComponent("rel-out").path])
        XCTAssertEqual(notaryUnsignedSt, 2, "notarizing an unsigned build must fail closed with exit 2 before xcodebuild")
        XCTAssertFalse(FileManager.default.fileExists(atPath: xcodeSentinel.path), "build-release-app.sh must reject invalid notarize combos before xcodebuild")

        // 3. bundle-app.sh --version + --bundle-version sets CFBundleShortVersionString and CFBundleVersion independently on both App and XPC plists.
        let dummyAppBin = tmpDir.appendingPathComponent("dummy-owo-speak")
        let dummyXpcBin = tmpDir.appendingPathComponent("dummy-owo-core-xpc")
        try FileManager.default.copyItem(at: URL(fileURLWithPath: "/usr/bin/true"), to: dummyAppBin)
        try FileManager.default.copyItem(at: URL(fileURLWithPath: "/usr/bin/true"), to: dummyXpcBin)
        let outVerDir = tmpDir.appendingPathComponent("out-version", isDirectory: true)
        let (bvStatus, _, bvErr) = try runBash(
            [bundleScript, "--no-sign", "--version", "2.5.0", "--bundle-version", "20261224.9", dummyAppBin.path, dummyXpcBin.path, outVerDir.path],
            prependBin: false
        )
        XCTAssertEqual(bvStatus, 0, "bundle-app.sh --version/--bundle-version failed: \(bvErr)")
        for plistRel in [
            "OwO Speak.app/Contents/Info.plist",
            "OwO Speak.app/Contents/XPCServices/dev.owo-workshop.owo-core-xpc.xpc/Contents/Info.plist",
        ] {
            let plistData = try Data(contentsOf: outVerDir.appendingPathComponent(plistRel))
            let plistDict = try XCTUnwrap(PropertyListSerialization.propertyList(from: plistData, options: [], format: nil) as? [String: Any])
            XCTAssertEqual(plistDict["CFBundleShortVersionString"] as? String, "2.5.0", plistRel)
            XCTAssertEqual(plistDict["CFBundleVersion"] as? String, "20261224.9", plistRel)
        }

        // --bundle-version=<VER> alone preserves default CFBundleShortVersionString while overriding CFBundleVersion.
        let outBVOnlyDir = tmpDir.appendingPathComponent("out-bv-only", isDirectory: true)
        let (bvOnlyStatus, _, bvOnlyErr) = try runBash(
            [bundleScript, "--no-sign", "--bundle-version=20261224.10", dummyAppBin.path, dummyXpcBin.path, outBVOnlyDir.path],
            prependBin: false
        )
        XCTAssertEqual(bvOnlyStatus, 0, "bundle-app.sh --bundle-version= failed: \(bvOnlyErr)")
        let bvOnlyPlistData = try Data(contentsOf: outBVOnlyDir.appendingPathComponent("OwO Speak.app/Contents/Info.plist"))
        let bvOnlyPlist = try XCTUnwrap(PropertyListSerialization.propertyList(from: bvOnlyPlistData, options: [], format: nil) as? [String: Any])
        XCTAssertEqual(bvOnlyPlist["CFBundleShortVersionString"] as? String, "2.0.0")
        XCTAssertEqual(bvOnlyPlist["CFBundleVersion"] as? String, "20261224.10")

        // 4. Live ad-hoc bundle-app.sh --allow-adhoc signs and verifies Hardened Runtime on both nested XPC and OwO Speak.app.
        let outAdhocDir = tmpDir.appendingPathComponent("out-adhoc", isDirectory: true)
        let (liveAdhocSt, _, liveAdhocErr) = try runBash(
            [bundleScript, "--allow-adhoc", dummyAppBin.path, dummyXpcBin.path, outAdhocDir.path],
            envOverrides: ["OWO_CODESIGN_IDENTITY": "-"],
            prependBin: false
        )
        XCTAssertEqual(liveAdhocSt, 0, "live ad-hoc bundle-app.sh failed: \(liveAdhocErr)")

        // 4b. bundle-app.sh fails closed before clobbering an existing signed bundle on credential failure.
        let existingApp = outAdhocDir.appendingPathComponent("OwO Speak.app", isDirectory: true)
        let keepSentinel = existingApp.appendingPathComponent("keep-sentinel.txt")
        try Data("signed".utf8).write(to: keepSentinel)
        let (preflightFailSt, _, _) = try runBash(
            [bundleScript, dummyAppBin.path, dummyXpcBin.path, outAdhocDir.path],
            envOverrides: ["FAKE_SECURITY_MODE": "empty"]
        )
        XCTAssertNotEqual(preflightFailSt, 0)
        XCTAssertTrue(FileManager.default.fileExists(atPath: keepSentinel.path), "bundle-app.sh must not wipe existing app when signing preflight fails")

        // 5. Stubbed codesign proves bundle-app.sh enforces 4-OID DR + Hardened Runtime via codesign-owo.sh on BOTH nested owo-core-xpc.xpc and OwO Speak.app.
        let codesignLog = tmpDir.appendingPathComponent("codesign-calls.log")
        let fakeCodesign = binDir.appendingPathComponent("codesign")
        let codesignShim = """
        #!/usr/bin/env bash
        set -euo pipefail
        printf '%s\\n' "$*" >> "\(codesignLog.path)"
        target="${!#}"
        id="dev.owo-workshop.owo-speak"
        kind="app"
        case "$target" in
          *.xpc) id="dev.owo-workshop.owo-core-xpc"; kind="xpc" ;;
          *.systemextension) id="dev.owo-workshop.owo-speak.camera-extension"; kind="sysx" ;;
        esac
        if [ "${1:-}" = "--verify" ]; then
          exit 0
        fi
        if [ "${1:-}" = "-d" ] && [ "${2:-}" = "--entitlements" ]; then
          exit 1
        fi
        if [ "${1:-}" = "-d" ] && [ "${2:-}" = "-r-" ]; then
          printf 'Executable=%s/Contents/MacOS/bin\\n' "$target" >&2
          if [ "${FAKE_DR_BREAK_TARGET:-}" = "$kind" ]; then
            printf 'designated => identifier "%s" and anchor apple generic and certificate leaf[subject.OU] = AB12CD34EF\\n' "$id"
            exit 0
          fi
          printf 'designated => identifier "%s" and anchor apple generic and certificate leaf[subject.OU] = AB12CD34EF and (certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ or certificate 1[field.1.2.840.113635.100.6.2.1] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.2] /* exists */)\\n' "$id"
          exit 0
        fi
        if [ "${1:-}" = "-dvv" ] || [ "${1:-}" = "-dv" ]; then
          printf 'Executable=%s/Contents/MacOS/bin\\n' "$target" >&2
          printf 'Identifier=%s\\n' "$id" >&2
          printf 'TeamIdentifier=AB12CD34EF\\n' >&2
          if [ "${FAKE_HR_BREAK_TARGET:-}" = "$kind" ]; then
            printf 'CodeDirectory v=20500 size=500 flags=0x0(none) hashes=10+2 location=embedded\\n' >&2
            exit 0
          fi
          printf 'CodeDirectory v=20500 size=500 flags=0x10000(runtime) hashes=10+2 location=embedded\\n' >&2
          exit 0
        fi
        exit 0
        """
        try Data(codesignShim.utf8).write(to: fakeCodesign)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeCodesign.path)

        let outStubDir = tmpDir.appendingPathComponent("out-stub", isDirectory: true)
        let devIdEnv = [
            "OWO_CODESIGN_IDENTITY": "Developer ID Application: Test Org (AB12CD34EF)",
            "FAKE_SECURITY_MODE": "devid",
        ]

        let (stubOkSt, _, stubOkErr) = try runBash(
            [bundleScript, dummyAppBin.path, dummyXpcBin.path, outStubDir.path],
            envOverrides: devIdEnv
        )
        XCTAssertEqual(stubOkSt, 0, "stubbed full bundle-app.sh failed: \(stubOkErr)")
        let logLines = try String(contentsOf: codesignLog, encoding: .utf8).components(separatedBy: .newlines)
        XCTAssertTrue(logLines.contains { $0.hasPrefix("-d -r- -- ") && $0.hasSuffix("dev.owo-workshop.owo-core-xpc.xpc") }, "must DR-verify nested XPC: \(logLines)")
        XCTAssertTrue(logLines.contains { $0.hasPrefix("-dvv -- ") && $0.hasSuffix("dev.owo-workshop.owo-core-xpc.xpc") }, "must HR-verify nested XPC: \(logLines)")
        XCTAssertTrue(logLines.contains { $0.hasPrefix("-d -r- -- ") && $0.hasSuffix("OwO Speak.app") }, "must DR-verify outer App: \(logLines)")
        XCTAssertTrue(logLines.contains { $0.hasPrefix("-dvv -- ") && $0.hasSuffix("OwO Speak.app") }, "must HR-verify outer App: \(logLines)")

        // Breaking 4-OID DR on nested XPC or outer App fails closed.
        for target in ["xpc", "app"] {
            var badDrEnv = devIdEnv
            badDrEnv["FAKE_DR_BREAK_TARGET"] = target
            let (badDrSt, _, _) = try runBash([bundleScript, dummyAppBin.path, dummyXpcBin.path, outStubDir.path], envOverrides: badDrEnv)
            XCTAssertNotEqual(badDrSt, 0, "missing 4-OID DR on \(target) must fail closed")
        }

        // Breaking Hardened Runtime on nested XPC or outer App fails closed.
        for target in ["xpc", "app"] {
            var badHrEnv = devIdEnv
            badHrEnv["FAKE_HR_BREAK_TARGET"] = target
            let (badHrSt, _, _) = try runBash([bundleScript, dummyAppBin.path, dummyXpcBin.path, outStubDir.path], envOverrides: badHrEnv)
            XCTAssertNotEqual(badHrSt, 0, "missing Hardened Runtime on \(target) must fail closed")
        }

        // 6. Stubbed-xcodebuild end-to-end tests for build-release-app.sh (--allow-adhoc + Developer ID 3-bundle verify + --bundle-version).
        try? FileManager.default.removeItem(at: codesignLog)
        let relAdhocOut = tmpDir.appendingPathComponent("rel-adhoc-out", isDirectory: true)
        let (relAdhocSt, _, relAdhocErr) = try runBash(
            [releaseScript, "--allow-adhoc", "--out", relAdhocOut.path],
            envOverrides: ["FAKE_SECURITY_MODE": "empty", "FAKE_XCODE_CREATE_APP": "1"]
        )
        XCTAssertEqual(relAdhocSt, 0, "build-release-app.sh --allow-adhoc live path failed: \(relAdhocErr)")
        let adhocXcodeArgs = try String(contentsOf: xcodeArgsLog, encoding: .utf8)
        XCTAssertTrue(adhocXcodeArgs.contains("CODE_SIGNING_ALLOWED=NO"), "ad-hoc build must disable xcodebuild signing: \(adhocXcodeArgs)")
        let adhocCsLines = try String(contentsOf: codesignLog, encoding: .utf8).components(separatedBy: .newlines)
        XCTAssertTrue(adhocCsLines.contains { $0.hasPrefix("-dvv -- ") && $0.hasSuffix("dev.owo-workshop.owo-core-xpc.xpc") })
        XCTAssertTrue(adhocCsLines.contains { $0.hasPrefix("-dvv -- ") && $0.hasSuffix("dev.owo-workshop.owo-speak.camera-extension.systemextension") })
        XCTAssertTrue(adhocCsLines.contains { $0.hasPrefix("-dvv -- ") && $0.hasSuffix("OwO Speak.app") })

        try? FileManager.default.removeItem(at: codesignLog)
        let relDevOut = tmpDir.appendingPathComponent("rel-devid-out", isDirectory: true)
        var relDevEnv = devIdEnv
        relDevEnv["FAKE_XCODE_CREATE_APP"] = "1"
        let (relDevSt, _, relDevErr) = try runBash(
            [releaseScript, "--version", "2.6.0", "--bundle-version", "20261224.11", "--out", relDevOut.path],
            envOverrides: relDevEnv
        )
        XCTAssertEqual(relDevSt, 0, "build-release-app.sh Developer ID live path failed: \(relDevErr)")
        let devXcodeArgs = try String(contentsOf: xcodeArgsLog, encoding: .utf8)
        XCTAssertTrue(
            devXcodeArgs.contains("CODE_SIGN_IDENTITY=Developer ID Application: Test Org (AB12CD34EF)"),
            "env OWO_CODESIGN_IDENTITY must be forwarded to xcodebuild: \(devXcodeArgs)"
        )
        for plistRel in [
            "OwO Speak.app/Contents/Info.plist",
            "OwO Speak.app/Contents/XPCServices/dev.owo-workshop.owo-core-xpc.xpc/Contents/Info.plist",
            "OwO Speak.app/Contents/Library/SystemExtensions/dev.owo-workshop.owo-speak.camera-extension.systemextension/Contents/Info.plist",
        ] {
            let plistData = try Data(contentsOf: relDevOut.appendingPathComponent(plistRel))
            let plistDict = try XCTUnwrap(PropertyListSerialization.propertyList(from: plistData, options: [], format: nil) as? [String: Any])
            XCTAssertEqual(plistDict["CFBundleShortVersionString"] as? String, "2.6.0", plistRel)
            XCTAssertEqual(plistDict["CFBundleVersion"] as? String, "20261224.11", plistRel)
        }
        let relCsLines = try String(contentsOf: codesignLog, encoding: .utf8).components(separatedBy: .newlines)
        XCTAssertTrue(relCsLines.contains { $0.hasPrefix("-d -r- -- ") && $0.hasSuffix("dev.owo-workshop.owo-core-xpc.xpc") })
        XCTAssertTrue(relCsLines.contains { $0.hasPrefix("-d -r- -- ") && $0.hasSuffix("dev.owo-workshop.owo-speak.camera-extension.systemextension") })
        XCTAssertTrue(relCsLines.contains { $0.hasPrefix("-d -r- -- ") && $0.hasSuffix("OwO Speak.app") })

        // Broken 4-OID DR on nested SysEx fails closed.
        var badSysxEnv = relDevEnv
        badSysxEnv["FAKE_DR_BREAK_TARGET"] = "sysx"
        let (badSysxSt, _, _) = try runBash([releaseScript, "--out", relDevOut.path], envOverrides: badSysxEnv)
        XCTAssertNotEqual(badSysxSt, 0, "missing 4-OID DR on Camera System Extension must fail closed")
    }
}

// MARK: - Test Doubles (100% Headless, Zero OS TCC)

private enum MockOwodWire {
    static func readEnv(_ stream: UnixSocketStream) throws -> WireEnvelope {
        let hdr = try stream.readExact(count: FRAME_HEADER_LEN)
        let word = (UInt32(hdr[0]) << 24) | (UInt32(hdr[1]) << 16) | (UInt32(hdr[2]) << 8) | UInt32(hdr[3])
        guard case .json(let len) = try WireCodec.parseWireHeader(word) else {
            throw OwoCtlError.invalidFrame("expected JSON control frame")
        }
        return try WireCodec.decodePayload(try stream.readExact(count: len))
    }

    static func writeEnv(_ env: WireEnvelope, to stream: UnixSocketStream) throws {
        try stream.writeAll(try WireCodec.encodeEnvelope(env))
    }

    static func acceptHandshakePair(
        on server: UnixSocketListener,
        inSessionId: String,
        outSessionId: String
    ) throws -> (UnixSocketStream, UnixSocketStream) {
        // Unified product session: one accepted socket owns inbound and outbound RPCs.
        _ = outSessionId
        let inConn = try server.acceptVerified(timeoutMs: 5_000)
        for expected in ["hello", "config.get", "events.subscribe", "service.register"] {
            let env = try readEnv(inConn)
            guard case .req(let reqID, let method, _) = env, method == expected else {
                throw OwoCtlError.invalidFrame("expected \(expected), got \(env)")
            }
            let reply: [String: JSONValue]
            switch expected {
            case "hello":
                reply = [
                    "protocol": .string("owo-ctl"),
                    "negotiated_protocol_version": .string("2.0.0"),
                    "server_protocol_version": .string("2.0.0"),
                    "server_min_protocol_version": .string("2.0.0"),
                    "daemon_version": .string("2.0.0"),
                    "session_id": .string(inSessionId),
                    "max_frame_bytes": .int(262_144),
                    "ping_interval_ms": .int(0),
                    "idle_timeout_ms": .int(45_000),
                    "capabilities": .array([.string("commands"), .string("state")]),
                    "snapshot": .object(["config_rev": .int(1)]),
                    "features": .array([.string(FEATURE_INBAND_STREAMS)]),
                    "hub_epoch": .int(1),
                ]
            case "config.get":
                reply = ["config_rev": .int(1), "file": .string("config"), "config": .object([:])]
            case "events.subscribe":
                reply = ["subscribed": .array([.string("config.changed")])]
            default:
                reply = ["registered": .bool(true), "service_id": .string("speak"), "registry_rev": .int(1)]
            }
            try writeEnv(.resOk(id: reqID, result: reply), to: inConn)
        }
        return (inConn, inConn)
    }
}

private final class LockedFlag: @unchecked Sendable {
    private let lock = NSLock()
    private var value: Bool
    init(_ initial: Bool) { self.value = initial }
    func get() -> Bool { lock.withLock { value } }
    func set(_ next: Bool) { lock.withLock { value = next } }
}

private final class UncheckedStreamBox: @unchecked Sendable {
    let stream: UnixSocketStream
    init(_ stream: UnixSocketStream) { self.stream = stream }
}

private final class LockedCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0
    var value: Int { lock.withLock { count } }
    func increment() { lock.withLock { count += 1 } }
    func incrementAndGet() -> Int { lock.withLock { count += 1; return count } }
}

private final class LockedArray<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var storage: [T] = []
    var items: [T] { lock.withLock { storage } }
    func append(_ value: T) { lock.withLock { storage.append(value) } }
}

private final class LockedSetupBox: @unchecked Sendable {
    private let lock = NSLock()
    private var permissions: SpeakPermissionsSnapshot
    private var extensionStatus: CameraExtensionStatus

    init(permissions: SpeakPermissionsSnapshot, extensionStatus: CameraExtensionStatus) {
        self.permissions = permissions
        self.extensionStatus = extensionStatus
    }

    var status: SpeakSetupStatus {
        lock.withLock {
            SpeakSetupStatus(permissions: permissions, extensionStatus: extensionStatus)
        }
    }

    func grantMic() {
        lock.withLock {
            permissions = SpeakPermissionsSnapshot(
                microphone: .granted,
                speech: permissions.speech,
                accessibility: permissions.accessibility,
                camera: permissions.camera
            )
        }
    }
}

private final class LockedCompletionBox: @unchecked Sendable {
    private let lock = NSLock()
    private var fn: (@Sendable () -> Void)?
    func set(_ completion: @escaping @Sendable () -> Void) { lock.withLock { fn = completion } }
    func complete() {
        let cb = lock.withLock { () -> (@Sendable () -> Void)? in
            let current = fn
            fn = nil
            return current
        }
        cb?()
    }
}

private final class MockPermissionBackend: TccOsAdapter, @unchecked Sendable {
    private let lock = NSLock()
    private var mic: SpeakPermission
    private var speech: SpeakPermission
    private var ax: SpeakPermission
    private var cam: SpeakPermission
    private var _activateCount = 0
    private var _micPromptCount = 0
    private var _speechPromptCount = 0
    private var _cameraPromptCount = 0
    private var _axPrompts: [Bool] = []
    private var _openedURLs: [String] = []
    private var pendingMic: (@Sendable (SpeakPermission) -> Void)?
    private var pendingSpeech: (@Sendable (SpeakPermission) -> Void)?
    private var pendingCam: (@Sendable (SpeakPermission) -> Void)?

    init(microphone: SpeakPermission, speech: SpeakPermission, accessibility: SpeakPermission, camera: SpeakPermission) {
        self.mic = microphone
        self.speech = speech
        self.ax = accessibility
        self.cam = camera
    }

    var activateCount: Int { lock.withLock { _activateCount } }
    var micPromptCount: Int { lock.withLock { _micPromptCount } }
    var speechPromptCount: Int { lock.withLock { _speechPromptCount } }
    var cameraPromptCount: Int { lock.withLock { _cameraPromptCount } }
    var accessibilityPromptFlags: [Bool] { lock.withLock { _axPrompts } }
    var openedSettingsURLs: [String] { lock.withLock { _openedURLs } }

    func set(microphone: SpeakPermission? = nil, speech: SpeakPermission? = nil, accessibility: SpeakPermission? = nil, camera: SpeakPermission? = nil) {
        lock.withLock {
            if let microphone { self.mic = microphone }
            if let speech { self.speech = speech }
            if let accessibility { self.ax = accessibility }
            if let camera { self.cam = camera }
        }
    }

    func snapshot() -> SpeakPermissionsSnapshot {
        lock.withLock { SpeakPermissionsSnapshot(microphone: mic, speech: speech, accessibility: ax, camera: cam) }
    }

    func isAccessibilityTrusted() -> Bool { lock.withLock { ax == .granted } }
    func isPostEventAccessTrusted() -> Bool { lock.withLock { ax == .granted } }
    func isScreenRecordingTrusted() -> Bool { false }
    func isInputMonitoringTrusted() -> Bool { false }
    func microphoneStatus() -> SpeakPermission { lock.withLock { mic } }
    func speechStatus() -> SpeakPermission { lock.withLock { speech } }
    func cameraStatus() -> SpeakPermission { lock.withLock { cam } }

    func activateAppForPrompt() {
        lock.withLock { _activateCount += 1 }
    }

    func requestMicrophone(completion: @escaping @Sendable (SpeakPermission) -> Void) {
        lock.withLock {
            _micPromptCount += 1
            pendingMic = completion
        }
    }

    func completeMicPrompt(with next: SpeakPermission) {
        let cb = lock.withLock { () -> (@Sendable (SpeakPermission) -> Void)? in
            mic = next
            let current = pendingMic
            pendingMic = nil
            return current
        }
        cb?(next)
    }

    func requestSpeech(completion: @escaping @Sendable (SpeakPermission) -> Void) {
        lock.withLock {
            _speechPromptCount += 1
            pendingSpeech = completion
        }
    }

    func completeSpeechPrompt(with next: SpeakPermission) {
        let cb = lock.withLock { () -> (@Sendable (SpeakPermission) -> Void)? in
            speech = next
            let current = pendingSpeech
            pendingSpeech = nil
            return current
        }
        cb?(next)
    }

    func requestCamera(completion: @escaping @Sendable (SpeakPermission) -> Void) {
        lock.withLock {
            _cameraPromptCount += 1
            pendingCam = completion
        }
    }

    func completeCameraPrompt(with next: SpeakPermission) {
        let cb = lock.withLock { () -> (@Sendable (SpeakPermission) -> Void)? in
            cam = next
            let current = pendingCam
            pendingCam = nil
            return current
        }
        cb?(next)
    }

    func requestAccessibility(prompt: Bool) -> SpeakPermission {
        lock.withLock {
            _axPrompts.append(prompt)
            return ax
        }
    }

    @discardableResult
    func requestAccessibilityPrompt() -> Bool {
        _ = requestAccessibility(prompt: true)
        return isAccessibilityTrusted() && isPostEventAccessTrusted()
    }

    @discardableResult
    func requestScreenRecordingPrompt() -> Bool { false }

    @discardableResult
    func openAccessibilitySettings() -> Bool {
        openSettings(url: SpeakSetupTarget.accessibility.settingsURL)
        return true
    }

    @discardableResult
    func openScreenRecordingSettings() -> Bool { true }

    @discardableResult
    func openSettings(url: String) -> Bool {
        lock.withLock { _openedURLs.append(url) }
        return true
    }
}

private final class LockedConfigBox: @unchecked Sendable {
    private let lock = NSLock()
    private var value: SpeakRuntimeConfig
    init(_ initial: SpeakRuntimeConfig) { self.value = initial }
    func get() -> SpeakRuntimeConfig { lock.withLock { value } }
    func set(_ next: SpeakRuntimeConfig) { lock.withLock { value = next } }
}

private final class FlakyRenewTransport: OwoSpeakRPCTransport, @unchecked Sendable {
    enum Mode { case transientEPIPE, hardConflict, rotatedLeaseID }
    private let lock = NSLock()
    private let mode: Mode
    private var leaseAcquires = 0

    init(mode: Mode) {
        self.mode = mode
    }

    func sendRequest(method: String, params: [String: JSONValue]) throws -> [String: JSONValue] {
        if method == "state.publish" {
            return ["ok": .bool(true)]
        }
        if method == "service.call", params["action"]?.stringValue == "lease_acquire" {
            let count = lock.withLock { () -> Int in
                leaseAcquires += 1
                return leaseAcquires
            }
            if count == 1 {
                return [
                    "lease_id": .string("lease-live-1"),
                    "tier": .int(3),
                    "tier_name": .string("overlay"),
                    "audio_policy": .string("mute"),
                    "audio_muted": .bool(true),
                    "ttl_ms": .int(10_000),
                ]
            }
            switch mode {
            case .transientEPIPE:
                throw OwoCtlError.ioError(context: "write", code: EPIPE, message: "Broken pipe")
            case .hardConflict:
                throw OwoCtlError.remoteError(ErrorObject(code: .conflict, message: "lease preempted by higher tier", retryable: false))
            case .rotatedLeaseID:
                return [
                    "lease_id": .string("lease-live-2"),
                    "tier": .int(3),
                    "tier_name": .string("overlay"),
                    "audio_policy": .string("mute"),
                    "audio_muted": .bool(true),
                    "ttl_ms": .int(10_000),
                ]
            }
        }
        return ["ok": .bool(true)]
    }
}
