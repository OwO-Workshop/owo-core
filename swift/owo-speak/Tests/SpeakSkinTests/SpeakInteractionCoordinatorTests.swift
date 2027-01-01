import AppKit
import Foundation
import OwoCtlSwift
import OwoSpeakCore
import SpeakSkin
import XCTest

final class FakeSpeakTimerScheduler: SpeakTimerScheduler, @unchecked Sendable {
    final class Entry: SpeakTimerHandle, @unchecked Sendable {
        private let lock = NSLock()
        let isRepeating: Bool
        let intervalMs: UInt64
        private let handler: @Sendable () -> Void
        private var _cancelled = false

        init(isRepeating: Bool, intervalMs: UInt64, handler: @escaping @Sendable () -> Void) {
            self.isRepeating = isRepeating
            self.intervalMs = intervalMs
            self.handler = handler
        }

        var isCancelled: Bool { lock.withLock { _cancelled } }

        func cancel() {
            lock.withLock { _cancelled = true }
        }

        func fire() {
            guard !isCancelled else { return }
            handler()
        }
    }

    private let lock = NSLock()
    private var _entries: [Entry] = []

    var oneShotEntries: [Entry] { lock.withLock { _entries.filter { !$0.isRepeating } } }
    var repeatingEntries: [Entry] { lock.withLock { _entries.filter(\.isRepeating) } }
    var activeCount: Int { lock.withLock { _entries.filter { !$0.isCancelled }.count } }
    var activeOneShotCount: Int { lock.withLock { _entries.filter { !$0.isRepeating && !$0.isCancelled }.count } }
    var activeRepeatingCount: Int { lock.withLock { _entries.filter { $0.isRepeating && !$0.isCancelled }.count } }

    func scheduleOnce(afterMs delayMs: UInt64, handler: @escaping @Sendable () -> Void) -> any SpeakTimerHandle {
        let entry = Entry(isRepeating: false, intervalMs: delayMs, handler: handler)
        lock.withLock { _entries.append(entry) }
        return entry
    }

    func scheduleRepeating(everyMs intervalMs: UInt64, handler: @escaping @Sendable () -> Void) -> any SpeakTimerHandle {
        let entry = Entry(isRepeating: true, intervalMs: intervalMs, handler: handler)
        lock.withLock { _entries.append(entry) }
        return entry
    }
}

private final class FakeDeliveryAdapter: TranscriptDeliveryAdapter, @unchecked Sendable {
    private let lock = NSLock()
    var nextOutcome: TranscriptDeliveryOutcome

    init(nextOutcome: TranscriptDeliveryOutcome) {
        self.nextOutcome = nextOutcome
    }

    func deliver(text: String, autoPaste: Bool) -> TranscriptDeliveryOutcome {
        lock.withLock { nextOutcome }
    }
}

private final class LockedList<Element: Sendable>: @unchecked Sendable {
    private let lock = NSLock()
    private var items: [Element] = []

    func append(_ value: Element) { lock.withLock { items.append(value) } }
    func snapshot() -> [Element] { lock.withLock { items } }
}

final class SpeakInteractionCoordinatorTests: XCTestCase {
    private func makeFixtureStack(
        initialClockMs: UInt64 = 1_000,
        timerScheduler: any SpeakTimerScheduler = FakeSpeakTimerScheduler()
    ) throws -> (
        controller: SpeakController,
        coordinator: SpeakInteractionCoordinator,
        injector: SpeakInputInjector,
        audio: FixtureAudioCaptureSource,
        clock: ManualSpeakClock,
        vault: SpeakVault,
        tmpDir: URL
    ) {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-coord-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)
        let clock = ManualSpeakClock(initialMs: initialClockMs)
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
        let coordinator = SpeakInteractionCoordinator(
            controller: controller,
            timerScheduler: timerScheduler
        )
        controller.onStateChange = { [weak coordinator] _ in
            coordinator?.syncFromController()
        }
        let injector = SpeakInputInjector(
            coordinator: coordinator,
            skinRegistry: SpeakSkinRegistry(initialSkin: "native-minimal"),
            fixtureAudio: audio,
            manualClock: clock
        )
        return (controller, coordinator, injector, audio, clock, vault, tmpDir)
    }

    // MARK: - AC 1: Charter §9 speak.inject <-> Live Hotkey Parity

    @MainActor
    func testSpeakInjectAndLiveHotkeyParityForTripleFnDoubleTapAndShortTapExpiry() throws {
        // Path A: speak.inject
        let injectEnv = try makeFixtureStack()
        defer { try? FileManager.default.removeItem(at: injectEnv.tmpDir) }

        // Path B: LiveHotkeyMonitor -> SpeakInteractionCoordinator
        let liveScheduler = FakeSpeakTimerScheduler()
        let liveEnv = try makeFixtureStack(timerScheduler: liveScheduler)
        defer { try? FileManager.default.removeItem(at: liveEnv.tmpDir) }
        let liveMonitor = LiveHotkeyMonitor(trustChecker: { true }, eventTapInstaller: { true })
        XCTAssertTrue(liveMonitor.start(onEvent: { liveEnv.coordinator.handle($0).shouldConsume }))
        defer { liveMonitor.stop() }

        // (a) Triple-tap Fn within doubleTapWindowMs promotes speculative dictation to active meeting on BOTH paths.
        let injectTriple = try injectEnv.injector.inject(batch: InjectBatchParams(surface: "speak", events: [
            .keyDown(key: "fn", modifiers: []),
            .advanceMs(ms: 60),
            .keyUp(key: "fn", modifiers: []),
            .advanceMs(ms: 100),
            .keyDown(key: "fn", modifiers: []),
            .advanceMs(ms: 60),
            .keyUp(key: "fn", modifiers: []),
            .advanceMs(ms: 100),
            .keyDown(key: "fn", modifiers: []),
            .advanceMs(ms: 60),
            .keyUp(key: "fn", modifiers: []),
        ]))

        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        liveEnv.clock.advance(byMs: 60)
        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        liveEnv.clock.advance(byMs: 100)
        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        liveEnv.clock.advance(byMs: 60)
        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        liveEnv.clock.advance(byMs: 100)
        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        liveEnv.clock.advance(byMs: 60)
        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        liveEnv.coordinator.drainPendingActions()

        XCTAssertEqual(injectTriple.state, "listening")
        XCTAssertEqual(liveEnv.controller.currentState.kindName, "listening")
        XCTAssertNotNil(injectEnv.controller.currentMeeting, "speak.inject triple-Fn must promote to an active meeting")
        XCTAssertNotNil(liveEnv.controller.currentMeeting, "live hotkey triple-Fn must promote to an active meeting")
        XCTAssertEqual(injectEnv.vault.countRecords(kind: .dictation), 0)
        XCTAssertEqual(liveEnv.vault.countRecords(kind: .dictation), 0)

        // Triple-tap Fn again stops the meeting on BOTH paths.
        injectEnv.audio.feed(frame: AudioFrame(samples: [0.3, -0.4, 0.2, -0.3], sampleRateHz: 16_000))
        liveEnv.audio.feed(frame: AudioFrame(samples: [0.3, -0.4, 0.2, -0.3], sampleRateHz: 16_000))

        let injectStopMtg = try injectEnv.injector.inject(batch: InjectBatchParams(surface: "speak", events: [
            .keyTap(key: "fn", modifiers: [], count: 3),
        ]))
        for _ in 0..<3 {
            liveEnv.clock.advance(byMs: 80)
            liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
            liveEnv.clock.advance(byMs: 50)
            liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        }
        liveEnv.coordinator.drainPendingActions()

        XCTAssertEqual(injectStopMtg.state, "done")
        XCTAssertEqual(liveEnv.controller.currentState.kindName, "done")
        XCTAssertNil(injectEnv.controller.currentMeeting)
        XCTAssertNil(liveEnv.controller.currentMeeting)
        XCTAssertEqual(injectEnv.vault.countRecords(kind: .meeting), 1)
        XCTAssertEqual(liveEnv.vault.countRecords(kind: .meeting), 1)
        XCTAssertEqual(injectEnv.vault.countRecords(kind: .dictation), 0)
        XCTAssertEqual(liveEnv.vault.countRecords(kind: .dictation), 0)

        // Reset both to .idle
        _ = injectEnv.controller.resetDoneToIdleIfNeeded()
        _ = liveEnv.controller.resetDoneToIdleIfNeeded()

        // (b) Double-tap Fn locks hands-free + single Fn stops on BOTH paths.
        let injectDouble = try injectEnv.injector.inject(batch: InjectBatchParams(surface: "speak", events: [
            .keyDown(key: "fn", modifiers: []),
            .advanceMs(ms: 60),
            .keyUp(key: "fn", modifiers: []),
            .advanceMs(ms: 100),
            .keyDown(key: "fn", modifiers: []),
            .advanceMs(ms: 60),
            .keyUp(key: "fn", modifiers: []),
            .advanceMs(ms: 500),
        ]))
        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        liveEnv.clock.advance(byMs: 60)
        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        liveEnv.clock.advance(byMs: 100)
        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        liveEnv.clock.advance(byMs: 60)
        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        liveEnv.clock.advance(byMs: 500)
        liveEnv.coordinator.drainPendingActions()

        XCTAssertEqual(injectDouble.state, "listening")
        XCTAssertEqual(liveEnv.controller.currentState.kindName, "listening")
        XCTAssertTrue(injectEnv.coordinator.isLockedHandsFree)
        XCTAssertTrue(liveEnv.coordinator.isLockedHandsFree)

        let injectSingleStop = try injectEnv.injector.inject(batch: InjectBatchParams(surface: "speak", events: [
            .keyTap(key: "fn", modifiers: [], count: 1),
        ]))
        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        liveEnv.clock.advance(byMs: 50)
        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        liveEnv.coordinator.drainPendingActions()

        XCTAssertEqual(injectSingleStop.state, "done")
        XCTAssertEqual(liveEnv.controller.currentState.kindName, "done")
        XCTAssertEqual(injectEnv.vault.countRecords(kind: .dictation), 1)
        XCTAssertEqual(liveEnv.vault.countRecords(kind: .dictation), 1)
        _ = injectEnv.controller.resetDoneToIdleIfNeeded()
        _ = liveEnv.controller.resetDoneToIdleIfNeeded()

        // (c) Short Fn tap expiring past doubleTapWindowMs cancels cleanly to .idle with zero audio leak on BOTH paths.
        let injectShortTap = try injectEnv.injector.inject(batch: InjectBatchParams(surface: "speak", events: [
            .keyDown(key: "fn", modifiers: []),
            .advanceMs(ms: 60),
            .keyUp(key: "fn", modifiers: []),
            .advanceMs(ms: 400),
        ]))
        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        liveEnv.clock.advance(byMs: 60)
        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        liveEnv.coordinator.drainPendingActions()
        XCTAssertTrue(liveEnv.coordinator.isPendingFnDoubleTap)
        liveEnv.clock.advance(byMs: 400)
        liveScheduler.oneShotEntries.last?.fire()
        liveEnv.coordinator.drainPendingActions()

        XCTAssertEqual(injectShortTap.state, "idle")
        XCTAssertEqual(liveEnv.controller.currentState.kindName, "idle")
        XCTAssertFalse(injectEnv.controller.hardMute.snapshot.isMuted)
        XCTAssertFalse(liveEnv.controller.hardMute.snapshot.isMuted)
        XCTAssertEqual(injectEnv.vault.countRecords(kind: .dictation), 1)
        XCTAssertEqual(liveEnv.vault.countRecords(kind: .dictation), 1)

        // (d) Esc cancels active dictation on BOTH paths.
        _ = try injectEnv.injector.inject(batch: InjectBatchParams(surface: "speak", events: [
            .keyTap(key: "d", modifiers: ["cmd", "shift"], count: 1),
            .keyTap(key: "escape", modifiers: [], count: 1),
        ]))
        XCTAssertTrue(liveMonitor.handleKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift]))
        XCTAssertTrue(liveMonitor.handleKeyDown(keyCode: LiveHotkeyStateMachine.escKeyCode, modifiers: []))
        liveEnv.coordinator.drainPendingActions()

        XCTAssertEqual(injectEnv.controller.currentState, .idle)
        XCTAssertEqual(liveEnv.controller.currentState, .idle)
    }

    // MARK: - AC 2: Serialized Coordinator Race Safety (Retiring #574 Refcounts)

    func testSerializedEpochDropsStaleOutOfOrderStateCallbacksWithZeroPhantomRearm() throws {
        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-race-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }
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
        let controller = SpeakController(
            vault: vault,
            hardMute: hardMute,
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: FixtureASREngine(),
            clock: clock
        )

        let startGate = DispatchSemaphore(value: 0)
        let startEntered = DispatchSemaphore(value: 0)

        let coordinator = SpeakInteractionCoordinator(
            controller: controller,
            timerScheduler: FakeSpeakTimerScheduler(),
            actionExecutor: { command in
                switch command {
                case .startDictation(let target, let lang):
                    startEntered.signal()
                    startGate.wait()
                    _ = try controller.startDictation(activeTarget: target, language: lang)
                case .stopDictation:
                    _ = try controller.stopDictation(overrideText: "done")
                case .cancelDictation:
                    controller.cancelDictation()
                case .startMeeting(let title, let lang, let promote):
                    _ = try controller.startMeeting(title: title, language: lang, promoteFromDictation: promote)
                case .stopMeeting:
                    _ = try controller.stopMeeting(overrideText: "mtg")
                case .toggleDictation(let target, let lang):
                    _ = try controller.toggleDictationWithOutcome(activeTarget: target, language: lang)
                case .resetTerminalStateToIdle:
                    if !controller.resetDoneToIdleIfNeeded() {
                        _ = controller.resetErrorToIdleIfNeeded()
                    }
                }
            }
        )

        // 1. Hold Fn -> wait until startDictation is mid-flight -> release Fn (>=180ms) to enqueue stopDictation.
        let r1 = coordinator.handle(.hotkeyFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function]))
        XCTAssertEqual(r1.enqueuedEpoch, 1)
        XCTAssertEqual(startEntered.wait(timeout: .now() + 2), .success)

        clock.advance(byMs: 220)
        let r2 = coordinator.handle(.hotkeyFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: []))
        XCTAssertEqual(r2.command, .stopDictation)
        XCTAssertEqual(r2.enqueuedEpoch, 2)
        XCTAssertTrue(coordinator.hasInFlightIntents)

        // Interleave a stale onStateChange(.listening) callback while stopDictation (epoch 2) is queued.
        coordinator.handleExternalStateChange(
            .listening(rmsBands: [], elapsedMs: 10, activeTarget: "hotkey:fn_hold"),
            isMeetingActive: false
        )
        XCTAssertFalse(coordinator.isLockedHandsFree, "stale .listening while stopDictation is queued must never re-arm hands-free")

        // Release epoch 1 so both epoch 1 and epoch 2 complete in serialized order.
        startGate.signal()
        coordinator.drainPendingActions()

        XCTAssertFalse(coordinator.hasInFlightIntents)
        XCTAssertEqual(coordinator.lastCompletedEpoch, 2)
        XCTAssertFalse(coordinator.isLockedHandsFree)
        XCTAssertEqual(controller.currentState.kindName, "done")

        // Stale epoch-1 .listening arriving even AFTER epoch 2 completed is dropped cleanly.
        coordinator.handleExternalStateChange(
            .listening(rmsBands: [], elapsedMs: 25, activeTarget: "hotkey:fn_hold"),
            isMeetingActive: false,
            sourceEpoch: 1
        )
        XCTAssertFalse(coordinator.isLockedHandsFree)

        // Next Fn press starts a fresh dictation instead of stopping an already-idle session!
        _ = controller.resetDoneToIdleIfNeeded()
        coordinator.syncFromController()
        let nextPress = coordinator.handle(.hotkeyFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function]))
        XCTAssertEqual(nextPress.command, .startDictation(activeTarget: "hotkey:fn_hold", language: "en-US"))
        startGate.signal()
        coordinator.drainPendingActions()
        XCTAssertTrue(controller.currentState.isListening)
        coordinator.handle(.uiCancel)
        coordinator.drainPendingActions()
        XCTAssertEqual(controller.currentState, .idle)
    }

    // MARK: - AC 3: Explicit Non-Toggle UI Intents (Stale "End" Click Safety)

    @MainActor
    func testStaleEndDictationAndEndMeetingClicksNeverStartNewRecording() throws {
        let env = try makeFixtureStack()
        defer { try? FileManager.default.removeItem(at: env.tmpDir) }

        let dispatcher = SpeakServiceDispatcher(
            controller: env.controller,
            skinRegistry: SpeakSkinRegistry(initialSkin: "native-minimal"),
            injector: env.injector
        )
        let uiActions = SpeakUIActions(dispatcher: dispatcher) { _ in
            throw OwoCtlError.invalidParams("unexpected remote RPC")
        }

        let panelHost = SpeakPanelHost(
            skin: NativeMinimalSkin(),
            onUIEvent: { env.coordinator.handle($0) }
        )
        let studioBackend = SpeakStudioControlBackend(
            initialSnapshot: SpeakStudioDaemonSnapshot(
                config: dispatcher.latestConfig,
                theme: .defaultMinimal
            ),
            serviceCall: { action, arguments in try uiActions.call(action, arguments) },
            onUIEvent: { _ = env.coordinator.handle($0) }
        )
        let studioStore = SpeakStudioStore(backend: studioBackend, copiedFeedbackDurationNs: nil)
        let statusItem = SpeakStatusItemController(
            skin: NativeMinimalSkin(),
            installStatusItem: false,
            onUIEvent: { env.coordinator.handle($0) }
        )

        // 1. Start dictation; UI surfaces reflect listening ("End Dictation").
        _ = try env.controller.startDictation(activeTarget: "cli:test")
        let listeningState = env.controller.currentState
        panelHost.apply(state: listeningState, isMeetingActive: false)
        studioStore.apply(state: listeningState, activeMeeting: nil)
        statusItem.apply(state: listeningState, activeMeeting: nil)
        let staleDictMenu = statusItem.buildRescueMenu()
        XCTAssertEqual(studioStore.renderState.chrome.dictationButtonTitle, "End Dictation")
        XCTAssertEqual(staleDictMenu.items[0].title, "End Dictation (⌘⇧D)")

        // Concurrent CLI/MCP stops dictation BEFORE user's clicks reach the owner!
        _ = try env.controller.stopDictation(overrideText: "cli finished")
        _ = env.controller.resetDoneToIdleIfNeeded()
        XCTAssertEqual(env.controller.currentState, .idle)

        // Clicking stale "End Dictation" on Studio, Menu Bar, and Pill MUST leave Speak .idle!
        studioStore.toggleDictation()
        _ = staleDictMenu.items[0].target?.perform(staleDictMenu.items[0].action, with: staleDictMenu.items[0])
        let badge = SpeakSkinLayout().rect(forTargetID: "status_badge")!
        _ = panelHost.handleClick(atCanvasPoint: CGPoint(x: badge.centerX, y: badge.centerY))
        env.coordinator.drainPendingActions()

        XCTAssertEqual(env.controller.currentState, .idle, "stale End Dictation clicks must NEVER start a new recording")
        XCTAssertNil(env.controller.currentMeeting)

        // 2. Start meeting; UI surfaces reflect meeting ("End Meeting").
        let mtg = try env.controller.startMeeting(title: "Sync")
        let mtgState = env.controller.currentState
        panelHost.apply(state: mtgState, isMeetingActive: true)
        studioStore.apply(state: mtgState, activeMeeting: mtg)
        statusItem.apply(state: mtgState, activeMeeting: mtg)
        let staleMtgMenu = statusItem.buildRescueMenu()
        XCTAssertEqual(studioStore.renderState.chrome.meetingButtonTitle, "End Meeting")
        XCTAssertEqual(staleMtgMenu.items[1].title, "End Meeting")

        // Concurrent CLI/MCP stops meeting BEFORE user's clicks reach the owner!
        _ = try env.controller.stopMeeting(overrideText: "cli stopped meeting")
        _ = env.controller.resetDoneToIdleIfNeeded()
        XCTAssertEqual(env.controller.currentState, .idle)

        // Clicking stale "End Meeting" on Studio, Menu Bar, and Pill MUST leave Speak .idle!
        studioStore.toggleMeeting()
        _ = staleMtgMenu.items[1].target?.perform(staleMtgMenu.items[1].action, with: staleMtgMenu.items[1])
        _ = panelHost.handleClick(atCanvasPoint: CGPoint(x: badge.centerX, y: badge.centerY))
        env.coordinator.drainPendingActions()

        XCTAssertEqual(env.controller.currentState, .idle, "stale End Meeting clicks must NEVER start a new recording")
        XCTAssertNil(env.controller.currentMeeting)
    }

    // MARK: - AC 4: Unified SpeakClock Lifecycle Timers (0 Hz Idle + Uniform Auto-Reset)

    func testLifecycleTimerControllerZeroHzIdleListeningTicksAndDoneErrorAutoReset() throws {
        let scheduler = FakeSpeakTimerScheduler()
        let env = try makeFixtureStack(timerScheduler: scheduler)
        defer { try? FileManager.default.removeItem(at: env.tmpDir) }

        // Idle: strictly 0 active timers.
        env.coordinator.syncFromController()
        XCTAssertEqual(env.coordinator.lifecycleTimers.activeTimerCount, 0)
        XCTAssertEqual(scheduler.activeCount, 0)

        // Transition .idle -> .listening: exactly 1 repeating 50 ms tick timer, 0 one-shots.
        _ = try env.controller.startDictation(activeTarget: "test:timer")
        XCTAssertEqual(env.coordinator.lifecycleTimers.activeTimerCount, 1)
        XCTAssertTrue(env.coordinator.lifecycleTimers.isListeningTickActive)
        XCTAssertEqual(scheduler.activeRepeatingCount, 1)
        XCTAssertEqual(scheduler.repeatingEntries.last?.intervalMs, 50)

        // Advance 150 ms in 3 ticks.
        for _ in 0..<3 {
            env.clock.advance(byMs: 50)
            scheduler.repeatingEntries.last?.fire()
        }
        if case .listening(_, let elapsedMs, _) = env.controller.currentState {
            XCTAssertEqual(elapsedMs, 150)
        } else {
            XCTFail("expected listening state, got \(env.controller.currentState)")
        }

        // Transition .listening -> .done: repeating tick cancelled, 1.8 s one-shot armed.
        _ = try env.controller.stopDictation(overrideText: "hello")
        XCTAssertEqual(scheduler.activeRepeatingCount, 0)
        XCTAssertEqual(scheduler.activeOneShotCount, 1)
        XCTAssertEqual(scheduler.oneShotEntries.last?.intervalMs, 1_800)

        // Early firing before 1.8 s does not reset and reschedules remaining ms.
        env.clock.advance(byMs: 800)
        scheduler.oneShotEntries.last?.fire()
        XCTAssertEqual(env.controller.currentState.kindName, "done")
        XCTAssertEqual(scheduler.oneShotEntries.last?.intervalMs, 1_000)

        // Advancing remaining 1,000 ms resets .done -> .idle with 0 active timers.
        env.clock.advance(byMs: 1_000)
        scheduler.oneShotEntries.last?.fire()
        env.coordinator.drainPendingActions()
        XCTAssertEqual(env.controller.currentState, .idle)
        XCTAssertEqual(env.coordinator.lifecycleTimers.activeTimerCount, 0)
        XCTAssertEqual(scheduler.activeCount, 0)

        // .error schedules 5.0 s auto-reset, cancels cleanly if a new session starts early.
        env.controller.surfaceError(code: .audioCaptureFailed, plainMessage: "Mic unavailable")
        XCTAssertEqual(scheduler.activeOneShotCount, 1)
        XCTAssertEqual(scheduler.oneShotEntries.last?.intervalMs, 5_000)
        let errTimer = try XCTUnwrap(scheduler.oneShotEntries.last)

        _ = try env.controller.startDictation(activeTarget: "test:early_restart")
        XCTAssertTrue(errTimer.isCancelled)
        XCTAssertEqual(scheduler.activeOneShotCount, 0)
        XCTAssertEqual(scheduler.activeRepeatingCount, 1)
        env.controller.cancelDictation()
        XCTAssertEqual(scheduler.activeCount, 0)

        // .error full 5.0 s expiry resets cleanly to .idle with 0 active timers.
        env.controller.surfaceError(code: .permissionDenied, plainMessage: "Permission needed")
        env.clock.advance(byMs: 5_000)
        scheduler.oneShotEntries.last?.fire()
        env.coordinator.drainPendingActions()
        XCTAssertEqual(env.controller.currentState, .idle)
        XCTAssertEqual(scheduler.activeCount, 0)
    }

    // MARK: - AC 5: Honest TranscriptDeliveryAdapter

    func testHonestTranscriptDeliveryAdapterNeverLiesAboutInsertedTrue() throws {
        // 1. Unit test MacOSTranscriptDeliveryAdapter directly across all 4 failure/success cases.
        let postedCount = LockedList<Bool>()

        // (a) Clipboard setString fails -> inserted: false, NEVER posts Cmd+V.
        let clipFail = MacOSTranscriptDeliveryAdapter(
            writeClipboard: { _ in false },
            isAccessibilityTrusted: { true },
            postCmdV: {
                postedCount.append(true)
                return true
            }
        )
        let rClipFail = clipFail.deliver(text: "hello", autoPaste: true)
        XCTAssertFalse(rClipFail.copiedToClipboard)
        XCTAssertFalse(rClipFail.inserted)
        XCTAssertFalse(rClipFail.pasteAttempted)
        XCTAssertTrue(postedCount.snapshot().isEmpty)

        // (b) Accessibility untrusted -> copied: true, inserted: false, NEVER posts Cmd+V.
        let axFail = MacOSTranscriptDeliveryAdapter(
            writeClipboard: { _ in true },
            isAccessibilityTrusted: { false },
            postCmdV: {
                postedCount.append(true)
                return true
            }
        )
        let rAxFail = axFail.deliver(text: "hello", autoPaste: true)
        XCTAssertTrue(rAxFail.copiedToClipboard)
        XCTAssertFalse(rAxFail.inserted)
        XCTAssertFalse(rAxFail.accessibilityTrusted)
        XCTAssertFalse(rAxFail.pasteAttempted)
        XCTAssertTrue(postedCount.snapshot().isEmpty)

        // (c) CGEvent synthesis returns false -> copied: true, inserted: false.
        let cgFail = MacOSTranscriptDeliveryAdapter(
            writeClipboard: { _ in true },
            isAccessibilityTrusted: { true },
            postCmdV: { false }
        )
        let rCgFail = cgFail.deliver(text: "hello", autoPaste: true)
        XCTAssertTrue(rCgFail.copiedToClipboard)
        XCTAssertFalse(rCgFail.inserted)
        XCTAssertTrue(rCgFail.pasteAttempted)

        // (d) Clipboard + AX trust + Cmd+V succeed -> inserted: true.
        let successAdapter = MacOSTranscriptDeliveryAdapter(
            writeClipboard: { _ in true },
            isAccessibilityTrusted: { true },
            postCmdV: {
                postedCount.append(true)
                return true
            }
        )
        let rOk = successAdapter.deliver(text: "hello", autoPaste: true)
        XCTAssertTrue(rOk.copiedToClipboard)
        XCTAssertTrue(rOk.inserted)
        XCTAssertTrue(rOk.pasteAttempted)
        XCTAssertEqual(postedCount.snapshot().count, 1)

        // 2. End-to-end through SpeakController + SpeakInteractionCoordinator: .done(charCount:inserted:) reflects real delivery.
        let env = try makeFixtureStack()
        defer { try? FileManager.default.removeItem(at: env.tmpDir) }

        let axMissingCalls = LockedList<Bool>()
        let axMissingExp = expectation(description: "ax missing callback invoked off lifecycleLock")
        let fakeAdapter = FakeDeliveryAdapter(nextOutcome: TranscriptDeliveryOutcome(
            copiedToClipboard: false,
            inserted: false,
            accessibilityTrusted: true,
            pasteAttempted: false
        ))
        env.coordinator.configureDelivery(adapter: fakeAdapter) { isInteractive in
            axMissingCalls.append(isInteractive)
            axMissingExp.fulfill()
        }
        env.controller.onDictationDelivered = { [weak coord = env.coordinator] rec in
            coord?.deliverDictation(rec) ?? false
        }

        // Case (a): clipboard write fails -> .done(charCount: 5, inserted: false).
        _ = try env.controller.startDictation(activeTarget: "pill:hover_dictate")
        _ = try env.controller.stopDictation(overrideText: "hello")
        XCTAssertEqual(env.controller.currentState, .done(charCount: 5, inserted: false))
        _ = env.controller.resetDoneToIdleIfNeeded()

        // Case (b): AX trust false -> .done(charCount: 5, inserted: false) + non-blocking interactive AX hook fired.
        fakeAdapter.nextOutcome = TranscriptDeliveryOutcome(
            copiedToClipboard: true,
            inserted: false,
            accessibilityTrusted: false,
            pasteAttempted: false
        )
        _ = try env.controller.startDictation(activeTarget: "pill:hover_dictate")
        _ = try env.controller.stopDictation(overrideText: "world")
        XCTAssertEqual(env.controller.currentState, .done(charCount: 5, inserted: false))
        wait(for: [axMissingExp], timeout: 2.0)
        XCTAssertEqual(axMissingCalls.snapshot(), [true])
        _ = env.controller.resetDoneToIdleIfNeeded()

        // Case (c): clipboard + AX + paste succeed -> .done(charCount: 7, inserted: true).
        fakeAdapter.nextOutcome = TranscriptDeliveryOutcome(
            copiedToClipboard: true,
            inserted: true,
            accessibilityTrusted: true,
            pasteAttempted: true
        )
        _ = try env.controller.startDictation(activeTarget: "hotkey:fn_hold")
        _ = try env.controller.stopDictation(overrideText: "pasted!")
        XCTAssertEqual(env.controller.currentState, .done(charCount: 7, inserted: true))
    }

    // MARK: - Tier 3: Deterministic ManualSpeakClock Sequence Simulation (Zero Thread.sleep)

    func testDeterministicManualClockInterleavedSequenceZeroThreadSleep() throws {
        let scheduler = FakeSpeakTimerScheduler()
        let env = try makeFixtureStack(initialClockMs: 10_000, timerScheduler: scheduler)
        defer { try? FileManager.default.removeItem(at: env.tmpDir) }

        // 1. Short Fn tap -> expires -> .idle (0 timers).
        _ = try env.injector.inject(batch: InjectBatchParams(surface: "speak", events: [
            .keyDown(key: "fn", modifiers: []),
            .advanceMs(ms: 50),
            .keyUp(key: "fn", modifiers: []),
            .advanceMs(ms: 350),
        ]))
        XCTAssertEqual(env.controller.currentState, .idle)
        XCTAssertEqual(scheduler.activeCount, 0)

        // 2. Fn hold -> text stop -> .done -> 1,800 ms advance -> .idle (0 timers).
        let holdReport = try env.injector.inject(batch: InjectBatchParams(surface: "speak", events: [
            .keyHold(key: "fn", modifiers: [], durationMs: 220),
            .keyUp(key: "fn", modifiers: []),
        ]))
        XCTAssertEqual(holdReport.state, "done")
        XCTAssertEqual(scheduler.activeOneShotCount, 1)

        let afterReset = try env.injector.inject(batch: InjectBatchParams(surface: "speak", events: [
            .advanceMs(ms: 1_800),
        ]))
        XCTAssertEqual(afterReset.state, "idle")
        XCTAssertEqual(scheduler.activeCount, 0)

        // 3. Triple-Fn -> meeting active -> CLI stops meeting -> stale UI stop is no-op -> .idle.
        _ = try env.injector.inject(batch: InjectBatchParams(surface: "speak", events: [
            .keyTap(key: "fn", modifiers: [], count: 3),
            .advanceMs(ms: 250),
        ]))
        XCTAssertNotNil(env.controller.currentMeeting)
        _ = try env.controller.stopMeeting(overrideText: "cli stop")
        _ = try env.injector.inject(batch: InjectBatchParams(surface: "speak", events: [.advanceMs(ms: 1_800)]))
        XCTAssertEqual(env.controller.currentState, .idle)

        env.coordinator.handle(.uiStopMeeting)
        env.coordinator.drainPendingActions()
        XCTAssertEqual(env.controller.currentState, .idle)
        XCTAssertEqual(scheduler.activeCount, 0)
    }

    // MARK: - Tier 2 / Step 4 Review Catch Regressions

    func testConfigureUIActionsRoutesIntentsThroughSpeakUIActionsAndReportsErrors() throws {
        let env = try makeFixtureStack()
        defer { try? FileManager.default.removeItem(at: env.tmpDir) }

        let dispatcher = SpeakServiceDispatcher(
            controller: env.controller,
            skinRegistry: SpeakSkinRegistry(initialSkin: "native-minimal"),
            injector: env.injector
        )
        let dispatchedCalls = LockedList<ServiceCallParams>()
        let reportedErrors = LockedList<SpeakCoordinatorCommand>()

        // Use a non-standalone dispatcher so `SpeakUIActions` routes through `send`, forwarding to `dispatcher`.
        let connectedDispatcher = SpeakServiceDispatcher(
            controller: env.controller,
            skinRegistry: SpeakSkinRegistry(initialSkin: "native-minimal"),
            injector: env.injector
        )
        SpeakTestPlanes.bind(connectedDispatcher, SpeakFakeControlPlane(standalone: false))
        let uiActions = SpeakUIActions(dispatcher: connectedDispatcher) { req in
            dispatchedCalls.append(req)
            return try dispatcher.dispatchRequest(method: "service.call", params: encodeToJSONObject(req))
        }
        env.coordinator.configureUIActions(uiActions) { cmd, _ in
            reportedErrors.append(cmd)
        }

        // Triple-Fn sends dictation_start followed by meeting_start(promote_from_dictation: true), then meeting_stop.
        _ = env.coordinator.handle(.hotkeyFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function]))
        env.clock.advance(byMs: 60)
        _ = env.coordinator.handle(.hotkeyFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: []))
        env.clock.advance(byMs: 100)
        _ = env.coordinator.handle(.hotkeyFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function]))
        env.clock.advance(byMs: 60)
        _ = env.coordinator.handle(.hotkeyFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: []))
        env.clock.advance(byMs: 100)
        _ = env.coordinator.handle(.hotkeyFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function]))
        env.coordinator.drainPendingActions()

        XCTAssertNotNil(env.controller.currentMeeting)
        env.coordinator.handle(.uiStopMeeting)
        env.coordinator.drainPendingActions()
        XCTAssertNil(env.controller.currentMeeting)

        // Stale stop after idle reports error cleanly without starting any recording.
        _ = env.controller.resetDoneToIdleIfNeeded()
        env.coordinator.handle(.uiStopDictation)
        env.coordinator.drainPendingActions()
        XCTAssertEqual(env.controller.currentState, .idle)
        XCTAssertEqual(reportedErrors.snapshot(), [.stopDictation])

        let calls = dispatchedCalls.snapshot()
        XCTAssertEqual(calls.map(\.action), ["dictation_start", "meeting_start", "meeting_stop", "dictation_stop"])
        XCTAssertEqual(calls[1].arguments["promote_from_dictation"]?.boolValue, true)
    }

    @MainActor
    func testReviewCatchEdgeCasesEmptyDeliveryKeyHoldNoClockMeetingContainerAndErrorRefresh() throws {
        // 1. Empty transcript never touches clipboard or posts Cmd+V.
        let clipCalls = LockedList<String>()
        let pasteCalls = LockedList<Bool>()
        let adapter = MacOSTranscriptDeliveryAdapter(
            writeClipboard: { text in
                clipCalls.append(text)
                return true
            },
            isAccessibilityTrusted: { true },
            postCmdV: {
                pasteCalls.append(true)
                return true
            }
        )
        let emptyOutcome = adapter.deliver(text: "", autoPaste: true)
        XCTAssertFalse(emptyOutcome.copiedToClipboard)
        XCTAssertFalse(emptyOutcome.inserted)
        XCTAssertTrue(clipCalls.snapshot().isEmpty)
        XCTAssertTrue(pasteCalls.snapshot().isEmpty)

        // 2. SpeakInputInjector keyHold without ManualSpeakClock fails closed with ZERO state mutation.
        let env = try makeFixtureStack()
        defer { try? FileManager.default.removeItem(at: env.tmpDir) }
        let noClockInjector = SpeakInputInjector(
            coordinator: env.coordinator,
            skinRegistry: SpeakSkinRegistry(initialSkin: "native-minimal"),
            fixtureAudio: env.audio,
            manualClock: nil
        )
        XCTAssertThrowsError(try noClockInjector.inject(batch: InjectBatchParams(surface: "speak", events: [
            .keyHold(key: "fn", modifiers: [], durationMs: 250),
        ])))
        XCTAssertEqual(env.controller.currentState, .idle)
        XCTAssertFalse(env.controller.hardMute.snapshot.isMuted)

        // 3. Clicking pill_container during an active meeting does NOT end the meeting; clicking status_badge DOES.
        let panelHost = SpeakPanelHost(
            skin: NativeMinimalSkin(),
            onUIEvent: { env.coordinator.handle($0) }
        )
        _ = try env.controller.startMeeting(title: "Protected Meeting")
        panelHost.apply(state: env.controller.currentState, isMeetingActive: true)
        let layout = SpeakSkinLayout()
        // Point inside pill_container (x=80, y=32) outside cancel_button and status_badge.
        let containerHit = panelHost.handleClick(atCanvasPoint: CGPoint(x: 80, y: 32))
        XCTAssertEqual(containerHit, "pill_container")
        env.coordinator.drainPendingActions()
        XCTAssertNotNil(env.controller.currentMeeting, "pill_container tap must not accidentally end active meeting")

        let badge = try XCTUnwrap(layout.rect(forTargetID: "status_badge"))
        XCTAssertEqual(panelHost.handleClick(atCanvasPoint: CGPoint(x: badge.centerX, y: badge.centerY)), "status_badge")
        env.coordinator.drainPendingActions()
        XCTAssertNil(env.controller.currentMeeting)
        _ = env.controller.resetDoneToIdleIfNeeded()

        // 4. Distinct back-to-back .error refreshes the full 5.0 s deadline and out-of-order sequence is dropped.
        let timerClock = ManualSpeakClock(initialMs: 1_000)
        let fakeSched = FakeSpeakTimerScheduler()
        let resetHits = LockedList<Bool>()
        let timers = SpeakLifecycleTimerController(
            clock: timerClock,
            scheduler: fakeSched,
            onListeningTick: {},
            onResetTerminalState: { resetHits.append(true) }
        )
        timers.syncState(.error(code: .permissionDenied, plainMessage: "First"), sequence: 2)
        timerClock.advance(byMs: 4_800)
        timers.syncState(.error(code: .audioCaptureFailed, plainMessage: "Second"), sequence: 3)
        XCTAssertTrue(fakeSched.oneShotEntries[0].isCancelled)
        XCTAssertEqual(fakeSched.oneShotEntries.count, 2)
        // Stale sequence 1 (.listening) is dropped and never cancels the error reset timer.
        timers.syncState(.listening(rmsBands: [], elapsedMs: 0, activeTarget: nil), sequence: 1)
        XCTAssertFalse(timers.isListeningTickActive)
        XCTAssertTrue(timers.hasPendingTerminalReset)
        // Advancing 200 ms (5.0 s since first error, only 200 ms since second) does NOT reset early.
        timerClock.advance(byMs: 200)
        fakeSched.oneShotEntries[1].fire()
        XCTAssertTrue(resetHits.snapshot().isEmpty)
        timerClock.advance(byMs: 4_800)
        fakeSched.oneShotEntries.last?.fire()
        XCTAssertEqual(resetHits.snapshot().count, 1)
        timers.stop()

        // 5. coordinator.stop() drops subsequent handle() and executePendingUserAction().
        env.coordinator.stop()
        let afterStop = env.coordinator.handle(.uiStartDictation(target: "pill:after_stop"))
        XCTAssertNil(afterStop.enqueuedEpoch)
        XCTAssertNil(env.coordinator.executePendingUserAction(.startDictation(activeTarget: "test", language: "en")))
        env.coordinator.drainPendingActions()
        XCTAssertEqual(env.controller.currentState, .idle)
    }

    @MainActor
    func testFnStopsCmdShiftDDictationAfterDoubleTapWindowWhilePreservingLockAndTripleFn() throws {
        // 1. Pure FSM: ⌘⇧D starts unlocked chord dictation; Fn within doubleTapWindowMs (<= 350 ms) is ignored;
        //    Fn after > 350 ms stops dictation cleanly.
        var machine = LiveHotkeyStateMachine(minHoldDurationMs: 180, doubleTapWindowMs: 350)
        XCTAssertEqual(
            machine.evaluateKeyDown(
                keyCode: LiveHotkeyStateMachine.dictationKeyCode,
                modifiers: [.command, .shift],
                isRepeat: false,
                nowMs: 1_000
            ),
            LiveHotkeyDecision(action: .startDictation(trigger: "hotkey:cmd_shift_d"), shouldConsume: true)
        )
        XCTAssertFalse(machine.isLockedHandsFree)

        // Accidental Fn brush within doubleTapWindowMs (including exact 350 ms boundary) must not immediately stop.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 1_200),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 1_250),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 1_350),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 1_350),
            .none
        )

        // Pressing Fn after doubleTapWindowMs stops the ⌘⇧D-started dictation; subsequent Fn release is a no-op.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 1_351),
            .stopDictation
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 1_410),
            .none
        )

        // 2. Preserves ⌘⇧D double-tap lock, Fn push-to-talk hold, Fn double-tap lock, and Fn triple-tap meeting.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 1_500),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 1_750),
            .stopDictation
        )

        XCTAssertEqual(
            machine.evaluateKeyDown(
                keyCode: LiveHotkeyStateMachine.dictationKeyCode,
                modifiers: [.command, .shift],
                isRepeat: false,
                nowMs: 2_000
            ),
            LiveHotkeyDecision(action: .startDictation(trigger: "hotkey:cmd_shift_d"), shouldConsume: true)
        )
        XCTAssertEqual(
            machine.evaluateKeyDown(
                keyCode: LiveHotkeyStateMachine.dictationKeyCode,
                modifiers: [.command, .shift],
                isRepeat: false,
                nowMs: 2_180
            ),
            LiveHotkeyDecision(action: .none, shouldConsume: true)
        )
        XCTAssertTrue(machine.isLockedHandsFree)
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 2_250),
            .stopDictation
        )
        XCTAssertFalse(machine.isLockedHandsFree)

        // Fn triple-tap still promotes to meeting.
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 3_000),
            .startDictation(trigger: "hotkey:fn_hold")
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 3_060),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 3_150),
            .none
        )
        XCTAssertTrue(machine.isLockedHandsFree)
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [], nowMs: 3_210),
            .none
        )
        XCTAssertEqual(
            machine.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function], nowMs: 3_320),
            .toggleMeeting(trigger: "hotkey:fn_triple")
        )
        XCTAssertTrue(machine.isMeetingActive)

        // 3. End-to-end parity across LiveHotkeyMonitor and speak.inject: ⌘⇧D start -> >350ms -> Fn press stops cleanly.
        let injectEnv = try makeFixtureStack()
        defer { try? FileManager.default.removeItem(at: injectEnv.tmpDir) }
        let liveEnv = try makeFixtureStack()
        defer { try? FileManager.default.removeItem(at: liveEnv.tmpDir) }
        let liveMonitor = LiveHotkeyMonitor(trustChecker: { true }, eventTapInstaller: { true })
        XCTAssertTrue(liveMonitor.start(onEvent: { liveEnv.coordinator.handle($0).shouldConsume }))
        defer { liveMonitor.stop() }

        let injectStopped = try injectEnv.injector.inject(batch: InjectBatchParams(surface: "speak", events: [
            .keyTap(key: "d", modifiers: ["cmd", "shift"], count: 1),
            .advanceMs(ms: 400),
            .keyTap(key: "fn", modifiers: [], count: 1),
        ]))
        XCTAssertEqual(injectStopped.state, "done")
        XCTAssertEqual(injectEnv.vault.countRecords(kind: .dictation), 1)

        XCTAssertTrue(liveMonitor.handleKeyDown(keyCode: LiveHotkeyStateMachine.dictationKeyCode, modifiers: [.command, .shift]))
        liveEnv.coordinator.drainPendingActions()
        XCTAssertTrue(liveEnv.controller.currentState.isListening)
        liveEnv.clock.advance(byMs: 400)
        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [.function])
        liveEnv.clock.advance(byMs: 50)
        liveMonitor.handleFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: [])
        liveEnv.coordinator.drainPendingActions()
        XCTAssertEqual(liveEnv.controller.currentState.kindName, "done")
        XCTAssertEqual(liveEnv.vault.countRecords(kind: .dictation), 1)
    }
}
