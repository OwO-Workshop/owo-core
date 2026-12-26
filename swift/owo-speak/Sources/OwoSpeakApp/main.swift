import AppKit
import ApplicationServices
@preconcurrency import AVFoundation
import CoreGraphics
import Darwin
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
import OwoSpeakXPC
import SpeakSkin
@preconcurrency import Speech

private func buildDaemonStack(_ opts: SpeakCLIOptions) throws -> SpeakDaemonStack {
    let stack = try SpeakDaemonBootstrap.build(
        options: opts,
        onStatePublishError: { error in
            logStderr("Warning: owo-speak state.publish failed: \(error)")
        },
        onStartupWarning: { message in
            logStderr(message)
        }
    )
    stack.dispatcher.onConfigRefreshError = { error in
        logStderr("Warning: owo-speak failed to refresh config on config.changed: \(error)")
    }
    stack.dispatcher.onAuthPermReportError = { error in
        logStderr("Warning: owo-speak auth.perm_report failed: \(error)")
    }
    return stack
}

private func runManifest() throws {
    let manifest = SpeakController.buildAbilityManifest()
    try manifest.validate(forServiceID: OwoCtlConstants.speakServiceID)
    let encoder = JSONEncoder()
    encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
    let data = try encoder.encode(manifest)
    if let text = String(data: data, encoding: .utf8) {
        print(text)
    }
}

private func runDoctor(fix: Bool) {
    let owoHome = SpeakPathPolicy.resolveOWOHome()
    let speakRoot = owoHome
        .appendingPathComponent("products", isDirectory: true)
        .appendingPathComponent("speak", isDirectory: true)
    var ok = true

    do {
        if fix {
            try SpeakPathPolicy.ensureSecureDirectory(speakRoot.path)
            print("OK: vault directory repaired/verified (\(speakRoot.path), mode 0700)")
        } else if FileManager.default.fileExists(atPath: speakRoot.path) {
            try SpeakPathPolicy.verifySecureDirectory(speakRoot.path)
            print("OK: vault directory verified (\(speakRoot.path), mode 0700)")
        } else {
            print("INFO: vault directory not initialized yet (\(speakRoot.path)); run with --fix to create")
        }
    } catch {
        ok = false
        print("Error: vault directory check failed.")
        print("Cause: \(error)")
        print("Fix: Run owo-speak --doctor --fix to create or tighten ~/.owo/products/speak to 0700.")
    }

    do {
        let sockPath = try SpeakPathPolicy.resolveSocketPath()
        if FileManager.default.fileExists(atPath: sockPath) {
            try SpeakPathPolicy.verifySocketFile(sockPath)
            print("OK: owod.sock verified (\(sockPath), mode 0600)")
        } else {
            print("INFO: owod.sock not running at \(sockPath) (standalone mode available)")
        }
    } catch {
        ok = false
        print("Error: owod.sock security verification failed.")
        print("Cause: \(error)")
        print("Fix: Restart owod or run owo doctor --fix to restore 0700/0600 permissions.")
    }

    let permStatus = SpeakSetupStatus(
        permissions: SpeakPermissionsSnapshot.current(),
        extensionStatus: CameraExtensionActivationGuard.evaluateCurrentBundle()
    )
    for line in SpeakDoctorReport.formatPermissionLines(status: permStatus) {
        print(line)
    }

    if !ok {
        exit(1)
    }
}

private func runSelfCapture(_ opts: SpeakCLIOptions) throws {
    let skinGuard = SpeakSkinGuard(runtimeNativeMinimalOnly: opts.nativeMinimalOnly)
    let registry = SpeakSkinRegistry(
        initialSkin: opts.skinWasExplicit ? opts.skin : nil,
        initialBiome: opts.biome,
        initialPalette: opts.palette,
        skinGuard: skinGuard
    )
    let sampleState: SpeakState
    switch opts.state {
    case "idle":
        sampleState = .idle
    case "listening":
        sampleState = .listening(
            rmsBands: [0.22, 0.48, 0.76, 0.92, 0.68, 0.54, 0.36, 0.20],
            elapsedMs: 2_400,
            activeTarget: "OwO Mux"
        )
    case "transcribing":
        sampleState = .transcribing(progressHint: 0.65)
    case "done":
        sampleState = .done(charCount: 142, inserted: true)
    case "error":
        sampleState = .error(code: .hardMuteUnavailable, plainMessage: "Tier 3 overlay hard-mute unavailable")
    default:
        throw SpeakCLIParseError.usage("Unknown --state '\(opts.state)'")
    }

    let req = CaptureRequest(
        surface: "speak",
        outPath: opts.outPath,
        width: SpeakSkinLayout.canonicalWidth,
        height: SpeakSkinLayout.canonicalHeight,
        scale: 2.0,
        includeLayoutRects: true
    )
    let resolvedPillMode: SpeakPillPresentationMode
    if let rawMode = opts.pillMode {
        guard let parsed = SpeakPillPresentationMode.resolve(rawMode) else {
            throw SpeakCLIParseError.usage("Unknown --pill-mode '\(rawMode)'")
        }
        resolvedPillMode = parsed
    } else {
        resolvedPillMode = opts.collapsed ? .minimized : .expanded
    }
    let result = try SpeakOffscreenRenderer.capture(
        request: req,
        skin: registry.currentSkin,
        state: sampleState,
        phaseMs: opts.phaseMs,
        mode: resolvedPillMode
    )
    let encoder = JSONEncoder()
    encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
    let json = try encoder.encode(result)
    if let text = String(data: json, encoding: .utf8) {
        print(text)
    }
}

private final class DaemonShutdownGate: @unchecked Sendable {
    enum WaitResult {
        case stopped
        case woken
        case timedOut
    }

    private let condition = NSCondition()
    private var stopping = false
    private var wakePending = false

    var isStopping: Bool {
        condition.lock()
        defer { condition.unlock() }
        return stopping
    }

    func signalStop() {
        condition.lock()
        let changed = !stopping
        stopping = true
        if changed {
            condition.broadcast()
        }
        condition.unlock()
    }

    /// Wakes an active reconnect backoff sleep (e.g. from `SocketDirectoryWatcher` or macOS sleep-wake)
    /// without stopping the daemon or cutting short wake jitter.
    func signalWake() {
        condition.lock()
        if !stopping && !wakePending {
            wakePending = true
            condition.broadcast()
        }
        condition.unlock()
    }

    /// Waits up to `delayMs` ms, returning `.stopped`, `.woken`, or `.timedOut`.
    func waitOrWake(delayMs: UInt64) -> WaitResult {
        let clampedSec = Double(min(delayMs, UInt64(Int.max / 2))) / 1_000.0
        let deadline = Date(timeIntervalSinceNow: clampedSec)
        condition.lock()
        defer { condition.unlock() }
        while !stopping && !wakePending {
            if !condition.wait(until: deadline) {
                break
            }
        }
        if stopping { return .stopped }
        if wakePending {
            wakePending = false
            return .woken
        }
        return .timedOut
    }

    /// Waits up to `delayMs` ms ignoring `signalWake()`, returning `true` immediately if shutdown was requested.
    func waitOrStopped(delayMs: UInt64) -> Bool {
        let clampedSec = Double(min(delayMs, UInt64(Int.max / 2))) / 1_000.0
        let deadline = Date(timeIntervalSinceNow: clampedSec)
        condition.lock()
        defer { condition.unlock() }
        while !stopping {
            if !condition.wait(until: deadline) {
                break
            }
        }
        return stopping
    }
}

/// Runs the `owod` serve + `ReconnectMachine` backoff loop with `SocketDirectoryWatcher` -> `onDirEvent()`
/// fast wakeups until `shutdownGate` signals stop or a terminal `.securityHalted` host-security violation occurs.
private func runOwodReconnectLoop(
    stack: SpeakDaemonStack,
    modeLabel: String,
    shutdownGate: DaemonShutdownGate
) {
    let seed = UInt64(max(1, ProcessInfo.processInfo.processIdentifier)) ^ SpeakWallClock.nowUnixMs()
    var reconnect = ReconnectMachine(seed: seed)

    let dirWatcher = SocketDirectoryWatcher(
        socketPath: stack.resolvedSocketPath,
        queueLabel: "dev.owo-workshop.owo-speak.dir-watcher"
    ) {
        shutdownGate.signalWake()
    }
    dirWatcher.start()
    defer { dirWatcher.stop() }

    var pendingDelayMs: UInt64?
    if let inbound = stack.inboundSession, let hello = stack.hello, let reg = stack.registration {
        reconnect.onHandshakeComplete()
        print("owo-speak \(modeLabel) connected session=\(hello.sessionId) service=\(reg.serviceId) rev=\(reg.registryRev)")
        serveUntilDisconnect(stack: stack, inbound: inbound, modeLabel: modeLabel)
        stack.detachSessions()
        pendingDelayMs = reconnect.onFailure()
    } else {
        print("owo-speak \(modeLabel) standalone mode (owod.sock unavailable; using LKG config encrypt=\(stack.controller.vault.isEncryptionEnabled) skin=\(stack.skinRegistry.currentSkin.id.rawValue))")
        pendingDelayMs = reconnect.onFailure()
    }

    while !shutdownGate.isStopping {
        guard !reconnect.isSecurityHalted else {
            logStderr("Error: owo-speak \(modeLabel) reconnect halted due to security violation (fail-closed).")
            return
        }
        let delayMs = pendingDelayMs ?? reconnect.onFailure()
        pendingDelayMs = nil
        switch shutdownGate.waitOrWake(delayMs: delayMs) {
        case .stopped:
            return
        case .woken:
            reconnect.onDirEvent()
            if let jitterMs = reconnect.nextWakeJitterMs(), shutdownGate.waitOrStopped(delayMs: jitterMs) {
                return
            }
        case .timedOut:
            break
        }
        do {
            let conn = try stack.reconnectToOwod(machine: &reconnect)
            if shutdownGate.isStopping {
                stack.detachSessions()
                return
            }
            print("owo-speak \(modeLabel) reconnected session=\(conn.hello.sessionId) service=\(conn.registration.serviceId) rev=\(conn.registration.registryRev)")
            serveUntilDisconnect(stack: stack, inbound: conn.inbound, modeLabel: modeLabel)
            stack.detachSessions()
            pendingDelayMs = reconnect.onFailure()
        } catch let err as OwoCtlError {
            if reconnect.isSecurityHalted {
                logStderr("Error: owo-speak \(modeLabel) reconnect halted fail-closed: \(err)")
                return
            }
            if case .waitingBackoff(_, let nextDelay) = reconnect.state {
                pendingDelayMs = nextDelay
            }
            if !shutdownGate.isStopping {
                let isExpectedOffline: Bool
                if case .ioError(_, let code, _) = err, code == ENOENT || code == ECONNREFUSED {
                    isExpectedOffline = true
                } else {
                    isExpectedOffline = false
                }
                if !isExpectedOffline || reconnect.attempt <= 1 {
                    logStderr("Warning: owo-speak \(modeLabel) reconnect attempt \(reconnect.attempt) failed: \(err)")
                }
            }
        } catch {
            if case .waitingBackoff(_, let nextDelay) = reconnect.state {
                pendingDelayMs = nextDelay
            }
            if !shutdownGate.isStopping {
                logStderr("Warning: owo-speak \(modeLabel) reconnect attempt \(reconnect.attempt) failed: \(error)")
            }
        }
    }
}

private func serveUntilDisconnect(
    stack: SpeakDaemonStack,
    inbound: OwoSpeakCtlSession<UnixSocketStream>,
    modeLabel: String
) {
    do {
        // Default `onIdleTick == nil` blocks infinitely (`timeoutMs: -1`) at 0 Hz on `owod.sock`.
        try stack.dispatcher.serve(on: inbound)
    } catch {
        logStderr("Warning: owo-speak \(modeLabel) serve loop disconnected: \(error)")
    }
}

/// Drives headless listening ticks (50ms) and error auto-reset (5s) only while active so idle headless blocks at 0 Hz.
private final class HeadlessIdleTimerCoordinator: @unchecked Sendable {
    private let lock = NSLock()
    private let queue = DispatchQueue(label: "dev.owo-workshop.owo-speak.headless-timers")
    private var tickTimer: DispatchSourceTimer?
    private var errorResetTimer: DispatchSourceTimer?
    private var errorResetGeneration: UInt64 = 0
    private var stopped = false

    deinit {
        stop()
    }

    func syncState(controller: SpeakController) {
        let toCancel: [DispatchSourceTimer] = lock.withLock {
            guard !stopped else { return [] }
            // Re-read authoritative state under lock so out-of-order `onStateChange` callbacks converge cleanly.
            let state = controller.currentState
            var cancelled: [DispatchSourceTimer] = []

            if state.isListening {
                if let errTimer = errorResetTimer {
                    errorResetTimer = nil
                    errorResetGeneration &+= 1
                    cancelled.append(errTimer)
                }
                if tickTimer == nil {
                    tickTimer = SpeakDetachedDispatch.makeRepeatingTimer(on: queue, intervalMs: 50) { [weak self, weak controller] in
                        guard let controller else { return }
                        guard controller.currentState.isListening else {
                            self?.syncState(controller: controller)
                            return
                        }
                        do {
                            try controller.tick()
                        } catch {
                            logStderr("Error: owo-speak headless tick failed: \(error)")
                        }
                    }
                }
                return cancelled
            }

            if let activeTick = tickTimer {
                tickTimer = nil
                cancelled.append(activeTick)
            }
            if case .error = state {
                if errorResetTimer == nil {
                    errorResetGeneration &+= 1
                    let expectedGen = errorResetGeneration
                    let timer = DispatchSource.makeTimerSource(queue: queue)
                    timer.schedule(deadline: .now() + .seconds(5), repeating: .never)
                    timer.setEventHandler { [weak self, weak controller] in
                        guard let self else { return }
                        let (shouldReset, finished): (Bool, DispatchSourceTimer?) = self.lock.withLock {
                            guard !self.stopped, self.errorResetGeneration == expectedGen else {
                                return (false, nil)
                            }
                            self.errorResetGeneration &+= 1
                            let current = self.errorResetTimer
                            self.errorResetTimer = nil
                            return (true, current)
                        }
                        finished?.cancel()
                        if shouldReset {
                            _ = controller?.resetErrorToIdleIfNeeded()
                        }
                    }
                    errorResetTimer = timer
                    timer.resume()
                }
            } else if let errTimer = errorResetTimer {
                errorResetTimer = nil
                errorResetGeneration &+= 1
                cancelled.append(errTimer)
            }
            return cancelled
        }
        for timer in toCancel {
            timer.cancel()
        }
    }

    func stop() {
        let toCancel: [DispatchSourceTimer] = lock.withLock {
            stopped = true
            errorResetGeneration &+= 1
            var cancelled: [DispatchSourceTimer] = []
            if let activeTick = tickTimer {
                tickTimer = nil
                cancelled.append(activeTick)
            }
            if let errTimer = errorResetTimer {
                errorResetTimer = nil
                cancelled.append(errTimer)
            }
            return cancelled
        }
        for timer in toCancel {
            timer.cancel()
        }
    }
}

private func runHeadlessDaemon(_ opts: SpeakCLIOptions) throws {
    let instanceLock: InstanceLock
    do {
        instanceLock = try InstanceLock.acquire(
            at: InstanceLock.defaultLockURL(serviceId: OwoCtlConstants.speakServiceID)
        )
    } catch InstanceLockError.alreadyRunning(let pid, let path) {
        let pidDesc = pid.map { " (pid \($0))" } ?? ""
        logStderr("OwO Speak is already running\(pidDesc) holding \(path); exiting duplicate headless instance.")
        return
    }
    defer { instanceLock.release() }

    // Headless CLI daemon avoids initializing NSApplication/WindowServer so it works cleanly over SSH and LaunchAgents.
    let stack = try buildDaemonStack(opts)
    defer { stack.close() }

    let controller = stack.controller
    let headlessTimers = HeadlessIdleTimerCoordinator()
    controller.onStateChange = { [weak controller] _ in
        guard let controller else { return }
        headlessTimers.syncState(controller: controller)
    }
    defer {
        controller.onStateChange = nil
        headlessTimers.stop()
    }

    let memoryPressureMonitor = SpeakMemoryPressureMonitor { [weak controller] in
        _ = controller?.evictIdleResources()
    }
    defer { memoryPressureMonitor.stop() }

    let shutdownGate = DaemonShutdownGate()
    let sigQueue = DispatchQueue(label: "dev.owo-workshop.owo-speak.headless-signals")
    let sigintSource = DispatchSource.makeSignalSource(signal: SIGINT, queue: sigQueue)
    let sigtermSource = DispatchSource.makeSignalSource(signal: SIGTERM, queue: sigQueue)
    signal(SIGINT, SIG_IGN)
    signal(SIGTERM, SIG_IGN)
    let triggerStop: @Sendable () -> Void = {
        shutdownGate.signalStop()
        headlessTimers.stop()
        stack.inboundSession?.close()
    }
    sigintSource.setEventHandler(handler: triggerStop)
    sigtermSource.setEventHandler(handler: triggerStop)
    sigintSource.resume()
    sigtermSource.resume()
    defer {
        sigintSource.cancel()
        sigtermSource.cancel()
    }

    if !opts.useFixtureAudio {
        let statusProvider: @Sendable () -> SpeakSetupStatus = {
            SpeakSetupStatus(
                permissions: SpeakPermissionsSnapshot.current(),
                extensionStatus: CameraExtensionActivationGuard.evaluateCurrentBundle()
            )
        }
        stack.dispatcher.permissionsStatusProvider = statusProvider
        if opts.useLiveAudio {
            let dispatcherRef = stack.dispatcher
            stack.dispatcher.permissionGuard = SpeakActionPermissionGuard(
                backend: LiveMacOSPermissionBackend(onWarning: logStderr),
                clock: controller.clock,
                onExecuteAction: { _ in },
                onPermissionsChanged: { [weak dispatcherRef] in
                    dispatcherRef?.publishPermissionsSnapshot(guiCapable: false, watchingTargets: [])
                }
            )
        }
        stack.dispatcher.publishPermissionsSnapshot(
            status: statusProvider(),
            guiCapable: false,
            watchingTargets: []
        )
    }
    runOwodReconnectLoop(stack: stack, modeLabel: "headless", shutdownGate: shutdownGate)
}

private func logStderr(_ message: String) {
    FileHandle.standardError.write(Data("\(message)\n".utf8))
}

private func synthesizeCmdV() {
    // Use `.privateState` so physically held Option/Shift keys cannot bleed into synthetic Cmd+V.
    guard let source = CGEventSource(stateID: .privateState),
          let keyDown = CGEvent(keyboardEventSource: source, virtualKey: 9, keyDown: true),
          let keyUp = CGEvent(keyboardEventSource: source, virtualKey: 9, keyDown: false)
    else {
        return
    }
    keyDown.flags = .maskCommand
    keyUp.flags = .maskCommand
    keyDown.post(tap: .cghidEventTap)
    keyUp.post(tap: .cghidEventTap)
}

private func deliverTranscriptToClipboardAndApp(_ text: String, autoPaste: Bool) -> Bool {
    let shouldAutoPaste = autoPaste && AXIsProcessTrusted()
    DispatchQueue.main.async {
        let pasteboard = NSPasteboard.general
        pasteboard.clearContents()
        guard pasteboard.setString(text, forType: .string) else {
            logStderr("Warning: owo-speak failed to copy transcript to clipboard.")
            return
        }
        if shouldAutoPaste {
            DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(40)) {
                synthesizeCmdV()
            }
        }
    }
    return shouldAutoPaste
}

private func makeWindowTickTimer(
    queue: DispatchQueue,
    controller: SpeakController
) -> DispatchSourceTimer {
    SpeakDetachedDispatch.makeRepeatingTimer(on: queue, intervalMs: 50) {
        if controller.currentState.isListening {
            do {
                try controller.tick()
            } catch {
                logStderr("Error: owo-speak window tick failed: \(error)")
            }
        }
    }
}

private func startWindowServeThread(
    stack: SpeakDaemonStack,
    shutdownGate: DaemonShutdownGate,
    serveGroup: DispatchGroup
) {
    serveGroup.enter()
    SpeakDetachedDispatch.startThread(name: "dev.owo-workshop.owo-speak.serve") {
        defer { serveGroup.leave() }
        runOwodReconnectLoop(stack: stack, modeLabel: "window", shutdownGate: shutdownGate)
    }
}

private func enqueueCancelDictation(on queue: DispatchQueue, actions: SpeakUIActions) {
    SpeakDetachedDispatch.async(on: queue) {
        do {
            _ = try actions.call("dictation_cancel")
        } catch {
            logStderr("Error: owo-speak cancel failed: \(error)")
        }
    }
}

private func enqueueToggleDictation(
    on queue: DispatchQueue,
    actions: SpeakUIActions,
    language: String,
    activeTarget: String = "pill:status_badge"
) {
    SpeakDetachedDispatch.async(on: queue) {
        do {
            _ = try actions.call("dictation_toggle", ["active_target": .string(activeTarget), "language": .string(language)])
        } catch {
            logStderr("Error: owo-speak panel action failed: \(error)")
        }
    }
}

private func enqueueToggleMeeting(
    on queue: DispatchQueue,
    actions: SpeakUIActions,
    language: String,
    onFinished: (@MainActor @Sendable (Bool, Bool) -> Void)? = nil
) {
    SpeakDetachedDispatch.async(on: queue) {
        do {
            if actions.hasMeeting {
                _ = try actions.call("meeting_stop")
            } else {
                _ = try actions.call("meeting_start", ["title": .string("Local Meeting"), "language": .string(language)])
            }
        } catch {
            logStderr("Error: owo-speak meeting action failed: \(error)")
        }
        if let onFinished {
            let isListening = actions.isListening
            let isMeetingActive = actions.hasMeeting
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    onFinished(isListening, isMeetingActive)
                }
            }
        }
    }
}

private func enqueueStartMeetingIfIdle(
    on queue: DispatchQueue,
    actions: SpeakUIActions,
    language: String
) {
    SpeakDetachedDispatch.async(on: queue) {
        guard !actions.hasMeeting, !actions.isListening else { return }
        do {
            _ = try actions.call("meeting_start", ["title": .string("Local Meeting"), "language": .string(language)])
        } catch {
            logStderr("Error: owo-speak pill start meeting failed: \(error)")
        }
    }
}

private func enqueueStartDictationIfIdle(
    on queue: DispatchQueue,
    actions: SpeakUIActions,
    language: String,
    activeTarget: String
) {
    SpeakDetachedDispatch.async(on: queue) {
        guard !actions.isListening else { return }
        do {
            _ = try actions.call("dictation_start", ["active_target": .string(activeTarget), "language": .string(language)])
        } catch {
            logStderr("Error: owo-speak pill start dictation failed: \(error)")
        }
    }
}

private func enqueueStartDictation(
    on queue: DispatchQueue,
    actions: SpeakUIActions,
    trigger: String,
    language: String,
    onFinished: @escaping @MainActor @Sendable (Bool) -> Void
) {
    SpeakDetachedDispatch.async(on: queue) {
        do {
            _ = try actions.call("dictation_start", ["active_target": .string(trigger), "language": .string(language)])
        } catch {
            logStderr("Error: owo-speak hotkey start failed: \(error)")
        }
        let isListening = actions.isListening
        DispatchQueue.main.async {
            MainActor.assumeIsolated {
                onFinished(isListening)
            }
        }
    }
}

private func enqueueStopDictation(on queue: DispatchQueue, actions: SpeakUIActions) {
    SpeakDetachedDispatch.async(on: queue) {
        do {
            _ = try actions.call("dictation_stop")
        } catch {
            logStderr("Error: owo-speak hotkey stop failed: \(error)")
        }
    }
}

private func enqueueResetTerminalStateToIdle(on queue: DispatchQueue, controller: SpeakController) {
    SpeakDetachedDispatch.async(on: queue) {
        if !controller.resetDoneToIdleIfNeeded() {
            _ = controller.resetErrorToIdleIfNeeded()
        }
    }
}

private func isInteractiveUITarget(_ activeTarget: String?) -> Bool {
    guard let target = activeTarget else { return false }
    return target.hasPrefix("pill:")
        || target.hasPrefix("studio:")
        || target.hasPrefix("menubar:")
        || target.hasPrefix("hotkey:")
}

private func makeDictationDeliveryHandler(
    dispatcher: SpeakServiceDispatcher,
    permissionGuard: SpeakActionPermissionGuard?
) -> @Sendable (SpeakRecord) -> Bool {
    { record in
        if ShadowCapture.shouldSkipDelivery(for: record) { return false }
        let autoPaste = dispatcher.latestConfig.autoPaste
        if autoPaste && !AXIsProcessTrusted() {
            if isInteractiveUITarget(record.activeTarget) {
                // Dispatch off `controller.lifecycleLock` so interactive AX prompting never blocks `serveThread`.
                DispatchQueue.global(qos: .userInitiated).async {
                    _ = permissionGuard?.handleAutoPasteAccessibilityMissing()
                }
            } else {
                dispatcher.publishPermissionsSnapshot()
            }
        }
        return deliverTranscriptToClipboardAndApp(record.text, autoPaste: autoPaste)
    }
}

private func runWindowDaemon(_ opts: SpeakCLIOptions) throws {
    let instanceLock: InstanceLock
    do {
        instanceLock = try InstanceLock.acquire(
            at: InstanceLock.defaultLockURL(serviceId: OwoCtlConstants.speakServiceID)
        )
    } catch InstanceLockError.alreadyRunning(let pid, let path) {
        let pidDesc = pid.map { " (pid \($0))" } ?? ""
        logStderr("OwO Speak is already running\(pidDesc) holding \(path); exiting duplicate window instance.")
        return
    }
    defer { instanceLock.release() }

    let stack = try buildDaemonStack(opts)
    let controller = stack.controller
    let dispatcher = stack.dispatcher
    let actions = SpeakUIActions(stack: stack)
    let actionQueue = DispatchQueue(label: "dev.owo-workshop.owo-speak.ui-actions")
    let memoryPressureMonitor = SpeakMemoryPressureMonitor(queue: actionQueue) { [weak controller] in
        _ = controller?.evictIdleResources()
    }
    defer { memoryPressureMonitor.stop() }
    let serveGroup = DispatchGroup()
    let shutdownGate = DaemonShutdownGate()

    MainActor.assumeIsolated {
        let app = NSApplication.shared
        app.setActivationPolicy(.accessory)
        app.applicationIconImage = SpeakAppIcon.resolveApplicationIcon()

        let skinRegistry = stack.skinRegistry
        let cameraBridge = HostCameraBridge(
            skinGuard: skinRegistry.skinGuard,
            onWarning: logStderr
        )
        if !opts.useFixtureAudio {
            if Bundle.main.bundleURL.pathExtension == "app" {
                cameraBridge.startObserving()
            }
            dispatcher.setup = SpeakSetupCoordinator(
                status: cameraBridge.setupStatus,
                performWithMode: cameraBridge.performSetup
            )
        }
        let pushCameraOverlayState: @Sendable () -> Void = { [weak controller, weak dispatcher, weak cameraBridge] in
            guard let controller, let dispatcher, let cameraBridge else { return }
            let cfg = dispatcher.latestConfig
            let appearance = skinRegistry.overlayAppearanceSnapshot()
            let state = CameraOverlayState.from(
                speakState: controller.currentState,
                activeMeeting: controller.currentMeeting,
                enabled: cfg.cameraOverlay,
                skin: appearance.skinID.rawValue,
                biome: appearance.displayBiome,
                palette: appearance.palette.rawValue,
                reduceMotion: appearance.reduceMotion,
                nativeMinimalOnly: appearance.isNativeMinimalOnlyEnforced
            )
            cameraBridge.updateOverlayState(state)
        }
        pushCameraOverlayState()

        let studioHost = LazySpeakStudioWindowHost()
        let openSettingsTab: @Sendable () -> Void = { [weak studioHost] in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    studioHost?.open(tab: .settings, activateApp: true)
                }
            }
        }
        let publishPermissions: @Sendable () -> Void = { [weak dispatcher, weak cameraBridge] in
            guard let dispatcher else { return }
            let st = cameraBridge?.setupStatus()
            dispatcher.publishPermissionsSnapshot(status: st, guiCapable: true)
        }

        let executePendingAction: @Sendable (PendingUserAction) -> Void = { pendingAction in
            switch pendingAction {
            case .startDictation(let target, let language):
                enqueueStartDictationIfIdle(
                    on: actionQueue,
                    actions: actions,
                    language: language,
                    activeTarget: target ?? "pill:auto_resume"
                )
            case .toggleDictation(let target, let language):
                enqueueToggleDictation(
                    on: actionQueue,
                    actions: actions,
                    language: language,
                    activeTarget: target ?? "pill:status_badge"
                )
            case .startMeeting(_, let language):
                enqueueStartMeetingIfIdle(
                    on: actionQueue,
                    actions: actions,
                    language: language
                )
            }
        }

        let permissionGuard: SpeakActionPermissionGuard? = opts.useLiveAudio
            ? SpeakActionPermissionGuard(
                backend: LiveMacOSPermissionBackend(onWarning: logStderr),
                clock: controller.clock,
                onOpenSettingsTab: openSettingsTab,
                onExecuteAction: executePendingAction,
                onPermissionError: { [weak controller] msg in
                    controller?.surfaceError(code: .permissionDenied, plainMessage: msg)
                },
                onPermissionsChanged: publishPermissions
            )
            : nil
        dispatcher.permissionGuard = permissionGuard

        let triggerToggleDictation: @MainActor (String) -> Void = { activeTarget in
            let language = dispatcher.latestConfig.language
            if actions.isListening {
                enqueueToggleDictation(on: actionQueue, actions: actions, language: language, activeTarget: activeTarget)
            } else if let permissionGuard {
                _ = permissionGuard.runOrRequestAudioPermissions(
                    for: .toggleDictation(activeTarget: activeTarget, language: language)
                )
            } else {
                enqueueToggleDictation(on: actionQueue, actions: actions, language: language, activeTarget: activeTarget)
            }
        }

        let triggerStartDictationIfIdle: @MainActor (String) -> Void = { activeTarget in
            guard !actions.isListening else { return }
            let language = dispatcher.latestConfig.language
            if let permissionGuard {
                _ = permissionGuard.runOrRequestAudioPermissions(
                    for: .startDictation(activeTarget: activeTarget, language: language)
                )
            } else {
                enqueueStartDictationIfIdle(on: actionQueue, actions: actions, language: language, activeTarget: activeTarget)
            }
        }

        let dispatchToggleMeeting: @MainActor ((@MainActor @Sendable (Bool, Bool) -> Void)?) -> Bool = { onFinished in
            let language = dispatcher.latestConfig.language
            if actions.hasMeeting {
                enqueueToggleMeeting(on: actionQueue, actions: actions, language: language, onFinished: onFinished)
                return true
            }
            if let permissionGuard {
                let snap = SpeakPermissionsSnapshot.current()
                if !snap.micGranted || !snap.speechGranted {
                    _ = permissionGuard.runOrRequestAudioPermissions(
                        for: .startMeeting(title: "Local Meeting", language: language)
                    )
                    return false
                }
            }
            // Dispatch directly once permissions are granted so triple-Fn promotes speculative dictation to a meeting.
            enqueueToggleMeeting(on: actionQueue, actions: actions, language: language, onFinished: onFinished)
            return true
        }

        let triggerToggleMeeting: @MainActor () -> Void = {
            _ = dispatchToggleMeeting(nil)
        }

        let triggerStartMeetingIfIdle: @MainActor () -> Void = {
            guard !actions.hasMeeting, !actions.isListening else { return }
            let language = dispatcher.latestConfig.language
            if let permissionGuard {
                _ = permissionGuard.runOrRequestAudioPermissions(
                    for: .startMeeting(title: "Local Meeting", language: language)
                )
            } else {
                enqueueStartMeetingIfIdle(on: actionQueue, actions: actions, language: language)
            }
        }

        let panelHost = SpeakPanelHost(
            skin: stack.skinRegistry.currentSkin,
            position: SpeakPanelPosition.resolve(stack.initialConfig.panelPosition),
            onCancelTap: {
                enqueueCancelDictation(on: actionQueue, actions: actions)
            },
            onStatusTap: {
                triggerToggleDictation("pill:status_badge")
            },
            onStartDictation: {
                triggerStartDictationIfIdle("pill:hover_dictate")
            },
            onStartMeeting: {
                triggerStartMeetingIfIdle()
            }
        )

        studioHost.setFactory {
            let studioViewModel = SpeakStudioViewModel(
                actions: actions,
                skin: stack.skinRegistry.currentSkin,
                config: dispatcher.latestConfig,
                isNativeMinimalOnlyEnforced: stack.skinRegistry.isNativeMinimalOnlyEnforced,
                cameraExtensionStatusProvider: {
                    cameraBridge.setupStatus().extensionStatus
                },
                onToggleDictation: {
                    triggerToggleDictation("studio:dock_dictation")
                },
                onToggleMeeting: {
                    triggerToggleMeeting()
                },
                onUpdateSetting: { key, value in
                    try dispatcher.applyLocalUserSetting(key: key, value: value)
                },
                onUpdateDisplayBiome: { biome in
                    try dispatcher.applyGlobalDisplayBiome(biome)
                },
                onSetCameraOverlay: { enabled in
                    if enabled, let permissionGuard, !SpeakPermissionsSnapshot.current().cameraGranted {
                        _ = permissionGuard.ensureCameraAccessForOverlay(isExternalSubscriber: false) {
                            SpeakDetachedDispatch.async(on: actionQueue) {
                                do {
                                    _ = try actions.call("camera_overlay_set", ["enabled": .bool(true)])
                                } catch {
                                    logStderr("Warning: owo-speak failed to enable camera overlay after grant: \(error)")
                                }
                            }
                        }
                        return
                    }
                    _ = try actions.call("camera_overlay_set", ["enabled": .bool(enabled)])
                }
            )
            let created = SpeakStudioWindowController(viewModel: studioViewModel)
            created.apply(state: controller.currentState, activeMeeting: controller.currentMeeting)
            return created
        }

        dispatcher.setup?.onStatusChanged = publishPermissions
        cameraBridge.onStatusChanged = { [weak studioHost] in
            studioHost?.refreshCameraExtensionStatus()
            publishPermissions()
        }
        cameraBridge.onCameraPermissionNeeded = { [weak cameraBridge] in
            _ = permissionGuard?.ensureCameraAccessForOverlay(isExternalSubscriber: true) {
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        cameraBridge?.recheckCameraAccess()
                    }
                }
            }
        }
        dispatcher.onCameraOverlayChanged = { [weak cameraBridge] enabled in
            guard enabled else { return }
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    cameraBridge?.recheckCameraAccess()
                }
            }
        }

        let doneAutoReset = DoneAutoResetScheduler()
        let hotkeyMonitor = LiveHotkeyMonitor()

        let upgradeHotkeysAndRecheck: @MainActor () -> Void = { [weak cameraBridge, weak studioHost] in
            if opts.useLiveAudio && !hotkeyMonitor.isUsingEventTap && hotkeyMonitor.upgradeToEventTapIfTrusted() {
                logStderr("owo-speak live-audio: upgraded hotkeys to CGEventTap after Accessibility grant.")
            }
            cameraBridge?.recheckCameraAccess()
            studioHost?.refreshCameraExtensionStatus()
            if let permissionGuard {
                // `recheckAndResumeIfReady()` invokes `onPermissionsChanged` (`publishPermissions`) once.
                _ = permissionGuard.recheckAndResumeIfReady()
            } else {
                publishPermissions()
            }
        }

        let recheck = NotificationCenter.default.addObserver(
            forName: NSApplication.didBecomeActiveNotification, object: app, queue: .main
        ) { _ in
            MainActor.assumeIsolated {
                upgradeHotkeysAndRecheck()
            }
        }
        let axObserver = DistributedNotificationCenter.default().addObserver(
            forName: NSNotification.Name("com.apple.accessibility.api"),
            object: nil,
            queue: .main
        ) { _ in
            MainActor.assumeIsolated {
                upgradeHotkeysAndRecheck()
            }
        }
        let wakeObserver = NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.didWakeNotification,
            object: nil,
            queue: nil
        ) { _ in
            shutdownGate.signalWake()
        }

        var quitHandler: (@MainActor () -> Void)?
        let statusItemController = SpeakStatusItemController(
            skin: stack.skinRegistry.currentSkin,
            onToggleStudioWindow: {
                studioHost.toggle()
            },
            onOpenStudioWindow: {
                studioHost.open()
            },
            onToggleDictation: {
                triggerToggleDictation("menubar:dictation")
            },
            onToggleMeeting: {
                triggerToggleMeeting()
            },
            onQuit: {
                quitHandler?()
            }
        )

        let executeHotkeyAction: @MainActor (LiveHotkeyAction) -> Void = { action in
            switch action {
            case .none:
                break
            case .startDictation(let trigger):
                let language = dispatcher.latestConfig.language
                if let permissionGuard {
                    let snap = SpeakPermissionsSnapshot.current()
                    if !snap.micGranted || !snap.speechGranted {
                        _ = permissionGuard.runOrRequestAudioPermissions(
                            for: .startDictation(activeTarget: trigger, language: language)
                        )
                        hotkeyMonitor.syncState(
                            controller.currentState,
                            isMeetingActive: controller.currentMeeting != nil
                        )
                        return
                    }
                }
                hotkeyMonitor.beginStart()
                enqueueStartDictation(
                    on: actionQueue,
                    actions: actions,
                    trigger: trigger,
                    language: language
                ) { isListening in
                    hotkeyMonitor.finishStart(isListening: isListening)
                }
            case .stopDictation:
                enqueueStopDictation(on: actionQueue, actions: actions)
            case .cancelDictation:
                enqueueCancelDictation(on: actionQueue, actions: actions)
            case .toggleMeeting:
                hotkeyMonitor.beginMeetingToggle()
                let dispatched = dispatchToggleMeeting { isListening, isMeetingActive in
                    hotkeyMonitor.finishMeetingToggle(isListening: isListening, isMeetingActive: isMeetingActive)
                }
                if !dispatched {
                    hotkeyMonitor.finishMeetingToggle(
                        isListening: controller.currentState.isListening,
                        isMeetingActive: controller.currentMeeting != nil
                    )
                }
            }
        }

        if opts.useLiveAudio {
            controller.onDictationDelivered = makeDictationDeliveryHandler(
                dispatcher: dispatcher,
                permissionGuard: permissionGuard
            )
        }

        var tickTimer: DispatchSourceTimer?
        let syncTickTimer: @MainActor (Bool) -> Void = { isListening in
            if isListening {
                if tickTimer == nil {
                    tickTimer = makeWindowTickTimer(queue: actionQueue, controller: controller)
                }
            } else {
                tickTimer?.cancel()
                tickTimer = nil
            }
        }

        // Read the locked current state/skin on MainActor so out-of-order background callbacks converge to latest.
        controller.onStateChange = SpeakDetachedDispatch.bridgeToMainActor { [weak controller, weak panelHost, weak statusItemController, weak studioHost] in
            guard let controller else { return }
            let latest = controller.currentState
            let meeting = controller.currentMeeting
            syncTickTimer(latest.isListening)
            panelHost?.apply(state: latest, isMeetingActive: meeting != nil)
            statusItemController?.apply(state: latest, activeMeeting: meeting)
            studioHost?.apply(state: latest, activeMeeting: meeting)
            pushCameraOverlayState()
            hotkeyMonitor.syncState(latest, isMeetingActive: meeting != nil)
            if opts.useLiveAudio {
                doneAutoReset.handleStateChange(latest) { [weak controller] in
                    guard let controller else { return }
                    enqueueResetTerminalStateToIdle(on: actionQueue, controller: controller)
                }
            }
        }
        dispatcher.onSkinChange = SpeakDetachedDispatch.bridgeToMainActor { [weak panelHost, weak statusItemController, weak studioHost] in
            let latestSkin = stack.skinRegistry.currentSkin
            panelHost?.apply(skin: latestSkin)
            statusItemController?.apply(skin: latestSkin)
            studioHost?.apply(skin: latestSkin)
            pushCameraOverlayState()
        }
        dispatcher.onConfigApplied = SpeakDetachedDispatch.bridgeToMainActor { [weak panelHost, weak studioHost] in
            let latestConfig = dispatcher.latestConfig
            if let panelHost {
                let nextPosition = SpeakPanelPosition.resolve(latestConfig.panelPosition)
                if panelHost.appliedPosition != nextPosition {
                    panelHost.applyPosition(nextPosition)
                }
            }
            studioHost?.apply(
                config: latestConfig,
                isNativeMinimalOnlyEnforced: stack.skinRegistry.isNativeMinimalOnlyEnforced
            )
            pushCameraOverlayState()
        }
        dispatcher.onPanelOpen = SpeakDetachedDispatch.bridgeToMainActorValue { [weak studioHost] tab in
            studioHost?.open(tab: tab)
        }
        dispatcher.onPanelClose = SpeakDetachedDispatch.bridgeToMainActor { [weak studioHost] in
            studioHost?.close()
        }

        if !opts.useFixtureAudio {
            publishPermissions()
        }
        if opts.useLiveAudio {
            let usingTap = hotkeyMonitor.start(
                clock: controller.clock,
                onAction: executeHotkeyAction,
                onFallbackWarning: { msg in logStderr(msg) }
            )
            let backend = usingTap ? "CGEventTap" : "NSEvent fallback"
            logStderr("owo-speak live-audio: hotkeys armed via \(backend) (⌘⇧D / double-tap ⌘⇧D, hold Fn / double-tap Fn / triple-tap Fn meeting, Esc cancel, or click pill)")
        }

        var didStop = false
        let sigintSource = DispatchSource.makeSignalSource(signal: SIGINT, queue: .main)
        let sigtermSource = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
        syncTickTimer(controller.currentState.isListening)

        let stopApp: @MainActor () -> Void = {
            guard !didStop else { return }
            didStop = true
            shutdownGate.signalStop()
            tickTimer?.cancel()
            tickTimer = nil
            doneAutoReset.cancel()
            controller.onStateChange = nil
            controller.onDictationDelivered = nil
            dispatcher.onSkinChange = nil
            dispatcher.onConfigApplied = nil
            dispatcher.onPanelOpen = nil
            dispatcher.onPanelClose = nil
            dispatcher.onCameraOverlayChanged = nil
            dispatcher.permissionGuard = nil
            dispatcher.setup?.onStatusChanged = nil
            dispatcher.setup = nil
            NotificationCenter.default.removeObserver(recheck)
            DistributedNotificationCenter.default().removeObserver(axObserver)
            NSWorkspace.shared.notificationCenter.removeObserver(wakeObserver)
            cameraBridge.onStatusChanged = nil
            cameraBridge.onCameraPermissionNeeded = nil
            cameraBridge.stop()
            hotkeyMonitor.stop()
            sigintSource.cancel()
            sigtermSource.cancel()
            memoryPressureMonitor.stop()
            studioHost.reset()
            statusItemController.remove()
            panelHost.hide()
            stack.inboundSession?.close()
            if app.isRunning {
                app.stop(nil)
                if let wakeup = NSEvent.otherEvent(
                    with: .applicationDefined,
                    location: .zero,
                    modifierFlags: [],
                    timestamp: 0,
                    windowNumber: 0,
                    context: nil,
                    subtype: 0,
                    data1: 0,
                    data2: 0
                ) {
                    app.postEvent(wakeup, atStart: true)
                }
            }
        }
        quitHandler = stopApp

        signal(SIGINT, SIG_IGN)
        signal(SIGTERM, SIG_IGN)
        sigintSource.setEventHandler {
            MainActor.assumeIsolated { stopApp() }
        }
        sigtermSource.setEventHandler {
            MainActor.assumeIsolated { stopApp() }
        }
        sigintSource.resume()
        sigtermSource.resume()

        panelHost.show()
        startWindowServeThread(stack: stack, shutdownGate: shutdownGate, serveGroup: serveGroup)

        if !didStop {
            app.run()
        }
        stopApp()
    }

    // Drain serveThread and queued UI actions, then cancel active dictation before closing outbound sessions.
    serveGroup.wait()
    actionQueue.sync {}
    if controller.currentState.isListening {
        controller.cancelDictation()
    }
    stack.close()
}

// Defense-in-depth: ignore SIGPIPE so closed Unix sockets return EPIPE instead of terminating the app.
Darwin.signal(SIGPIPE, SIG_IGN)

do {
    let opts = try SpeakCLIOptions.parse(CommandLine.arguments)
    switch opts.mode {
    case .manifest:
        try runManifest()
    case .doctor:
        runDoctor(fix: opts.doctorFix)
    case .selfCapture:
        try runSelfCapture(opts)
    case .headless:
        try runHeadlessDaemon(opts)
    case .window:
        try runWindowDaemon(opts)
    }
} catch let err as SpeakCLIParseError {
    FileHandle.standardError.write(Data("Error: \(err)\n".utf8))
    exit(2)
} catch {
    FileHandle.standardError.write(Data("Error: owo-speak failed.\nCause: \(error)\nFix: Check permissions, path arguments, or owod availability.\n".utf8))
    exit(1)
}
