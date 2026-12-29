import AppKit
import Darwin
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
import OwoSpeakXPC
import SpeakCameraContract
import SpeakSkin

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
        permissions: SpeakPermissionsSnapshot.from(adapter: LiveMacTccOsAdapter()),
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
    let coordinator = stack.coordinator
    coordinator.setTickErrorHandler { error in
        logStderr("Error: owo-speak headless tick failed: \(error)")
    }
    controller.onStateChange = { [weak coordinator] _ in
        coordinator?.syncFromController()
    }
    coordinator.syncFromController()
    defer {
        controller.onStateChange = nil
        coordinator.stop()
        coordinator.drainPendingActions()
    }

    let memoryPressureMonitor = SpeakMemoryPressureMonitor { [weak controller] in
        _ = controller?.evictIdleResources()
    }
    defer { memoryPressureMonitor.stop() }

    let sigQueue = DispatchQueue(label: "dev.owo-workshop.owo-speak.headless-signals")
    let sigintSource = DispatchSource.makeSignalSource(signal: SIGINT, queue: sigQueue)
    let sigtermSource = DispatchSource.makeSignalSource(signal: SIGTERM, queue: sigQueue)
    signal(SIGINT, SIG_IGN)
    signal(SIGTERM, SIG_IGN)
    let triggerStop: @Sendable () -> Void = {
        stack.signalStop()
        coordinator.stop()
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
        let dispatcherRef = stack.dispatcher
        let speakPermissions = dispatcherRef.makePermissions(
            adapter: LiveMacTccOsAdapter(),
            cameraExtension: StaticCameraExtensionPort(
                snapshot: CameraExtensionSnapshot(
                    extensionStatus: CameraExtensionActivationGuard.evaluateCurrentBundle()
                )
            ),
            guiCapable: false,
            clock: controller.clock,
            onPermissionsChanged: { [weak dispatcherRef] in
                dispatcherRef?.publishPermissionsSnapshot(guiCapable: false, watchingTargets: [])
            }
        )
        stack.dispatcher.permissions = speakPermissions
        stack.dispatcher.publishPermissionsSnapshot(
            guiCapable: false,
            watchingTargets: []
        )
    }
    stack.run(modeLabel: "headless")
}

private func logStderr(_ message: String) {
    FileHandle.standardError.write(Data("\(message)\n".utf8))
}

private func startWindowServeThread(
    stack: SpeakDaemonStack,
    serveGroup: DispatchGroup
) {
    serveGroup.enter()
    SpeakDetachedDispatch.startThread(name: "dev.owo-workshop.owo-speak.serve") {
        defer { serveGroup.leave() }
        stack.run(modeLabel: "window")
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
    let coordinator = stack.coordinator
    let dispatcher = stack.dispatcher
    let actions = SpeakUIActions(stack: stack)
    coordinator.configureUIActions(actions) { command, error in
        logStderr("Error: owo-speak interaction action \(command) failed: \(error)")
    }
    coordinator.setTickErrorHandler { error in
        logStderr("Error: owo-speak window tick failed: \(error)")
    }

    let memoryPressureMonitor = SpeakMemoryPressureMonitor(queue: coordinator.actionQueue) { [weak controller] in
        _ = controller?.evictIdleResources()
    }
    defer { memoryPressureMonitor.stop() }
    let serveGroup = DispatchGroup()
    var surfaceControllerRef: SpeakSurfaceController?

    MainActor.assumeIsolated {
        let app = NSApplication.shared
        app.setActivationPolicy(.accessory)
        app.applicationIconImage = SpeakAppIcon.resolveApplicationIcon()

        let skinRegistry = stack.skinRegistry
        let liveAdapter = LiveMacTccOsAdapter()
        let cameraBridge = HostCameraBridge(
            skinGuard: skinRegistry.skinGuard,
            nativeMinimalOnlyProvider: skinRegistry.makeNativeMinimalOnlyProvider(),
            cameraAuthorized: { liveAdapter.cameraStatus() == .granted },
            onWarning: logStderr
        )
        if !opts.useFixtureAudio {
            if Bundle.main.bundleURL.pathExtension == "app" {
                cameraBridge.startObserving()
            }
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
                palette: appearance.palette,
                reduceMotion: appearance.reduceMotion,
                nativeMinimalOnly: appearance.isNativeMinimalOnlyEnforced
            )
            cameraBridge.updateOverlayState(state)
        }
        pushCameraOverlayState()

        let studioHost = LazySpeakStudioWindowHost()
        let surfaceController = SpeakSurfaceController(
            actions: actions,
            isStudioVisible: { [weak studioHost] in
                studioHost?.isVisible ?? false
            },
            onError: { action, error in
                logStderr("Error: owo-speak menu action '\(action)' failed: \(error)")
            }
        )
        surfaceControllerRef = surfaceController
        let openSettingsTab: @Sendable () -> Void = { [weak surfaceController] in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    NSApp.activate(ignoringOtherApps: true)
                    surfaceController?.handleOpenStudio(tab: .settings)
                }
            }
        }
        let publishPermissions: @Sendable () -> Void = { [weak dispatcher] in
            dispatcher?.publishPermissionsSnapshot(guiCapable: true)
        }

        let speakPermissions: SpeakPermissions? = opts.useFixtureAudio ? nil : dispatcher.makePermissions(
            adapter: liveAdapter,
            cameraExtension: cameraBridge,
            guiCapable: true,
            clock: controller.clock,
            activateAppForPrompt: {
                if Thread.isMainThread {
                    MainActor.assumeIsolated { NSApp.activate(ignoringOtherApps: true) }
                } else {
                    DispatchQueue.main.sync {
                        MainActor.assumeIsolated { NSApp.activate(ignoringOtherApps: true) }
                    }
                }
            },
            onOpenSettingsTab: openSettingsTab,
            onExecuteAction: { [weak coordinator] pendingAction in
                coordinator?.executePendingUserAction(pendingAction)
            },
            onPermissionError: { [weak controller, weak coordinator] msg in
                guard let queue = coordinator?.actionQueue, let controllerRef = controller else { return }
                SpeakDetachedDispatch.async(on: queue) {
                    controllerRef.surfaceError(code: .permissionDenied, plainMessage: msg)
                }
            },
            onPermissionsChanged: publishPermissions
        )
        dispatcher.permissions = speakPermissions
        coordinator.permissions = speakPermissions
        coordinator.configureDelivery(
            adapter: MacOSTranscriptDeliveryAdapter(
                isAccessibilityTrusted: {
                    speakPermissions?.snapshot().permissions.accessibilityTrusted
                        ?? (liveAdapter.isAccessibilityTrusted() && liveAdapter.isPostEventAccessTrusted())
                },
                onWarning: logStderr
            ),
            onAutoPasteAccessibilityMissing: { isInteractive in
                _ = speakPermissions?.checkAutoPasteAccessibility(isInteractive: isInteractive)
            }
        )

        let panelHost = SpeakPanelHost(
            skin: stack.skinRegistry.currentSkin,
            position: SpeakPanelPosition.resolve(stack.initialConfig.panelPosition),
            onUIEvent: { event in
                coordinator.handle(event)
            }
        )

        studioHost.setFactory {
            let studioViewModel = SpeakStudioViewModel(
                actions: actions,
                skin: stack.skinRegistry.currentSkin,
                config: dispatcher.latestConfig,
                isNativeMinimalOnlyEnforced: stack.skinRegistry.isNativeMinimalOnlyEnforced,
                permissionsProvider: {
                    speakPermissions?.snapshot().permissions
                        ?? SpeakPermissionsSnapshot.from(adapter: liveAdapter)
                },
                cameraExtensionStatusProvider: {
                    cameraBridge.status().extensionStatus
                },
                onUIEvent: { event in
                    coordinator.handle(event)
                },
                onUpdateSetting: { key, value in
                    try dispatcher.applyLocalUserSetting(key: key, value: value)
                },
                onUpdateDisplayBiome: { biome in
                    try dispatcher.applyGlobalDisplayBiome(biome)
                },
                onSetCameraOverlay: { enabled in
                    if enabled, let speakPermissions, speakPermissions.snapshot().permissions.cameraGranted == false {
                        _ = speakPermissions.ensureCameraAccessForOverlay(isExternalSubscriber: false) {
                            SpeakDetachedDispatch.async(on: coordinator.actionQueue) {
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

        cameraBridge.onStatusChanged = { [weak studioHost] in
            studioHost?.refreshCameraExtensionStatus()
            publishPermissions()
        }
        cameraBridge.onCameraPermissionNeeded = { [weak cameraBridge] in
            _ = speakPermissions?.ensureCameraAccessForOverlay(isExternalSubscriber: true) {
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

        let hotkeyMonitor = LiveHotkeyMonitor(
            trustChecker: {
                speakPermissions?.snapshot().permissions.accessibilityTrusted
                    ?? (liveAdapter.isAccessibilityTrusted() && liveAdapter.isPostEventAccessTrusted())
            }
        )

        let upgradeHotkeysAndRecheck: @MainActor () -> Void = { [weak cameraBridge, weak studioHost] in
            if opts.useLiveAudio && !hotkeyMonitor.isUsingEventTap && hotkeyMonitor.upgradeToEventTapIfTrusted() {
                logStderr("owo-speak live-audio: upgraded hotkeys to CGEventTap after Accessibility grant.")
            }
            cameraBridge?.recheckCameraAccess()
            studioHost?.refreshCameraExtensionStatus()
            if let speakPermissions {
                speakPermissions.onAppActivatedOrAXChanged()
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
            stack.signalWake()
        }

        let statusItemController = SpeakStatusItemController(
            skin: stack.skinRegistry.currentSkin,
            onUIEvent: { event in
                coordinator.handle(event)
            },
            onToggleStudioWindow: {
                surfaceController.handleToggleStudio()
            },
            onOpenStudioWindow: {
                surfaceController.handleOpenStudio()
            },
            onQuit: {
                surfaceController.handleQuit()
            }
        )

        if opts.useLiveAudio {
            controller.onDictationDelivered = { [weak coordinator] record in
                coordinator?.deliverDictation(record) ?? false
            }
        }

        let uiStateUpdate = SpeakDetachedDispatch.bridgeToMainActor { [weak controller, weak panelHost, weak statusItemController, weak studioHost] in
            guard let controller else { return }
            let latest = controller.currentState
            let meeting = controller.currentMeeting
            panelHost?.apply(state: latest, isMeetingActive: meeting != nil)
            statusItemController?.apply(state: latest, activeMeeting: meeting)
            studioHost?.apply(state: latest, activeMeeting: meeting)
            pushCameraOverlayState()
        }
        controller.onStateChange = { [weak coordinator] _ in
            coordinator?.syncFromController()
            uiStateUpdate()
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
                onEvent: { event in
                    coordinator.handle(event).shouldConsume
                },
                onFallbackWarning: { msg in logStderr(msg) }
            )
            let backend = usingTap ? "CGEventTap" : "NSEvent fallback"
            logStderr("owo-speak live-audio: hotkeys armed via \(backend) (⌘⇧D / double-tap ⌘⇧D, hold Fn / double-tap Fn / triple-tap Fn meeting, Esc cancel, or click pill)")
        }

        var didStop = false
        let sigintSource = DispatchSource.makeSignalSource(signal: SIGINT, queue: .main)
        let sigtermSource = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
        coordinator.syncFromController()

        let stopApp: @MainActor () -> Void = {
            guard !didStop else { return }
            didStop = true
            stack.signalStop()
            coordinator.stop()
            controller.onStateChange = nil
            controller.onDictationDelivered = nil
            dispatcher.onSkinChange = nil
            dispatcher.onConfigApplied = nil
            dispatcher.onPanelOpen = nil
            dispatcher.onPanelClose = nil
            dispatcher.onCameraOverlayChanged = nil
            dispatcher.permissions = nil
            coordinator.permissions = nil
            stack.onQuit = nil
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
        stack.onQuit = SpeakDetachedDispatch.bridgeToMainActor {
            stopApp()
        }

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
        startWindowServeThread(stack: stack, serveGroup: serveGroup)

        if !didStop {
            app.run()
        }
        stopApp()
    }

    // Drain serveThread, queued surface-controller RPCs, and coordinator actions before closing outbound sessions.
    serveGroup.wait()
    surfaceControllerRef?.waitForPendingActions()
    coordinator.drainPendingActions()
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
