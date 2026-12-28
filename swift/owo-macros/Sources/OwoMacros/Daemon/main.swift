import AppKit
import Darwin
import Foundation
import OwoCtlSwift
import OwoKit
import OwoMacros
import OwoMacrosUI

private final class SelfCheckSink: ControlPlaneSink {
    let clientId: String? = "cli_selfcheck"
    var logs: [LogEmitParams] = []
    var calls: [ServiceCallParams] = []

    func emitObservationLog(_ params: LogEmitParams) throws {
        logs.append(params)
    }

    func invokeServiceCall(_ params: ServiceCallParams) throws -> [String: JSONValue] {
        calls.append(params)
        return ["ok": .bool(true)]
    }
}

private func printJSON(_ value: [String: JSONValue], toStderr: Bool = false) {
    MacroDaemonRunner.printJSON(value, toStderr: toStderr)
}

private func redactHomePath(_ path: String) -> String {
    if let home = ProcessInfo.processInfo.environment["HOME"], !home.isEmpty, path.hasPrefix(home) {
        return "~" + path.dropFirst(home.count)
    }
    return path
}

private func redactHomePaths(in text: String) -> String {
    if let home = ProcessInfo.processInfo.environment["HOME"], !home.isEmpty {
        return text.replacingOccurrences(of: home, with: "~")
    }
    return text
}

/// Expands `${OWO_HOME}` and leading `~` in CLI socket arguments (since `launchd` does not shell-expand).
private func expandSocketArg(_ raw: String) -> String {
    let env = ProcessInfo.processInfo.environment
    let home = env["HOME"] ?? ""
    let owoHome = env["OWO_HOME"].flatMap { $0.isEmpty ? nil : $0 } ?? (home.isEmpty ? ".owo" : "\(home)/.owo")
    var expanded = raw.replacingOccurrences(of: "${OWO_HOME}", with: owoHome)
    if expanded.hasPrefix("~/") && !home.isEmpty {
        expanded = home + expanded.dropFirst(1)
    }
    return expanded
}

private func runValidateManifest(path: String) -> Int32 {
    do {
        let data = try Data(contentsOf: URL(fileURLWithPath: path))
        let manifest = try ComponentManifest.loadAndValidate(data: data)
        printJSON([
            "ok": .bool(true),
            "service_id": .string(manifest.serviceId),
            "version": .string(manifest.version),
            "schema_version": .int(Int64(manifest.schemaVersion)),
        ])
        return 0
    } catch let err as OwoCtlError {
        printJSON([
            "ok": .bool(false),
            "code": .string(err.errorCode.rawValue),
            "error": .string(err.description),
        ], toStderr: true)
        return 1
    } catch {
        printJSON([
            "ok": .bool(false),
            "code": .string(ErrorCode.invalidParams.rawValue),
            "error": .string("\(error)"),
        ], toStderr: true)
        return 1
    }
}

private func runDoctor() -> Int32 {
    let report = MacroDaemonRunner.doctorReport(redactPath: redactHomePath)
    printJSON(report)
    return MacroDaemonRunner.doctorExitCode(report: report)
}

private func runAbilityManifest() -> Int32 {
    do {
        let manifest = MacroDispatcher.defaultAbilityManifest()
        try manifest.validate()
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        let data = try encoder.encode(manifest)
        if let text = String(data: data, encoding: .utf8) {
            print(text)
        }
        return 0
    } catch {
        printJSON([
            "ok": .bool(false),
            "error": .string("\(error)"),
        ], toStderr: true)
        return 1
    }
}

private func runSelfCheck() -> Int32 {
    do {
        let clock = ManualClock(initialMs: 1_000)
        let sink = SelfCheckSink()
        let binding = MacroBinding(
            id: "chord-3",
            key: "k1+k2+k3",
            gesture: .chord(keys: ["k1", "k2", "k3"]),
            action: .serviceCall(serviceId: "buddy", action: "minigame_start", arguments: [:])
        )
        let dispatcher = MacroDispatcher(clock: clock, baseBindings: [binding], sink: sink)
        let batch = InjectBatchParams(events: [
            .hardwareKey(keyId: "k1", pressed: true),
            .advanceMs(ms: 20),
            .hardwareKey(keyId: "k2", pressed: true),
            .advanceMs(ms: 40),
            .hardwareKey(keyId: "k3", pressed: true),
        ])
        let outcomes = try dispatcher.handleInjectBatch(batch)
        let manifest = MacroDispatcher.defaultAbilityManifest()
        try manifest.validate()

        guard outcomes.count == 1,
            outcomes[0].controlCallDispatched,
            outcomes[0].observationEmitted,
            sink.calls.count == 1,
            sink.logs.count == 1,
            sink.logs[0].message == "macro.fired"
        else {
            printJSON([
                "ok": .bool(false),
                "error": .string("self-check assertion failed"),
            ], toStderr: true)
            return 1
        }

        printJSON([
            "ok": .bool(true),
            "service_id": .string(MacroDispatcher.canonicalServiceId),
            "commands": .int(Int64(manifest.commands.count)),
            "chord_dispatched": .bool(true),
            "log_message": .string(sink.logs[0].message),
        ])
        return 0
    } catch {
        printJSON([
            "ok": .bool(false),
            "error": .string("\(error)"),
        ], toStderr: true)
        return 1
    }
}

private enum DaemonLockAttempt {
    case acquired(InstanceLock)
    case alreadyRunning
    case failed
}

/// Acquires the single-instance POSIX `flock` guard at `~/.owo/products/macros/macros.lock`
/// (or `$OWO_HOME/products/macros/macros.lock`). Emits redacted structured JSON to stderr when
/// contended (`.alreadyRunning`, clean exit `0` for `launchd` `KeepAlive` compatibility) or on I/O/security failure (`.failed`, exit `1`).
private func acquireDaemonInstanceLock() -> DaemonLockAttempt {
    let lockURL = InstanceLock.defaultLockURL(serviceId: MacroDispatcher.canonicalServiceId)
    do {
        return .acquired(try InstanceLock.acquire(at: lockURL))
    } catch {
        var code = ErrorCode.unavailable.rawValue
        var event = "instance_lock_error"
        var path = lockURL.path
        var pid: Int32?
        var attempt = DaemonLockAttempt.failed

        switch error {
        case InstanceLockError.alreadyRunning(let holderPid, let lockPath):
            code = "ALREADY_RUNNING"
            event = "instance_lock_held"
            path = lockPath
            pid = holderPid
            attempt = .alreadyRunning
        case let err as OwoCtlError:
            code = err.errorCode.rawValue
        default:
            break
        }

        var payload: [String: JSONValue] = [
            "ok": .bool(false),
            "code": .string(code),
            "event": .string(event),
            "lock_path": .string(redactHomePath(path)),
            "error": .string(redactHomePaths(in: "\(error)")),
        ]
        if let pid {
            payload["pid"] = .int(Int64(pid))
        }
        printJSON(payload, toStderr: true)
        return attempt
    }
}

/// Runs the live `owo-macrosd` daemon in headless mode (no AppKit/WindowServer initialization).
private func runDaemon(socketArg: String?, once: Bool) -> Int32 {
    let resolvedPath: String
    do {
        resolvedPath = try socketArg.map(expandSocketArg) ?? resolveSocketPath()
    } catch let err as OwoCtlError {
        printJSON([
            "ok": .bool(false),
            "code": .string(err.errorCode.rawValue),
            "error": .string(err.description),
        ], toStderr: true)
        return 1
    } catch {
        printJSON([
            "ok": .bool(false),
            "code": .string(ErrorCode.unavailable.rawValue),
            "error": .string("\(error)"),
        ], toStderr: true)
        return 1
    }

    let instanceLock: InstanceLock?
    if once {
        instanceLock = nil
    } else {
        switch acquireDaemonInstanceLock() {
        case .acquired(let lock):
            instanceLock = lock
        case .alreadyRunning:
            return 0
        case .failed:
            return 1
        }
    }
    defer { instanceLock?.release() }

    let hostAdapter = HeadlessMacroSessionHostAdapter()
    return MacroDaemonRunner.run(
        socketPath: resolvedPath,
        once: once,
        hidSource: once ? nil : IOHIDManagerKeypadSource(),
        vault: MacroVault(),
        standaloneFallback: !once,
        hostAdapter: hostAdapter
    )
}

private final class ShutdownFlag: @unchecked Sendable {
    enum RelaunchClaim {
        case claimed
        case alreadyClaimed
        case shuttingDown
    }

    private let lock = NSLock()
    private var running = true
    private var relaunchClaimed = false

    func isRunning() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        return running
    }

    func claimRelaunch() -> RelaunchClaim {
        lock.lock()
        defer { lock.unlock() }
        guard running else { return .shuttingDown }
        if relaunchClaimed { return .alreadyClaimed }
        relaunchClaimed = true
        return .claimed
    }

    func releaseRelaunchClaim() {
        lock.lock()
        relaunchClaimed = false
        lock.unlock()
    }

    func stop() {
        lock.lock()
        running = false
        lock.unlock()
    }
}

/// `@MainActor` UI coordinator hosting the top-bar `NSStatusItem` and Variant C Pinnable Studio Window.
@MainActor
private final class MacrosWindowHost {
    let vault: MacroVault
    let socketPath: String
    let hidSource: IOHIDManagerKeypadSource
    let shutdownFlag: ShutdownFlag
    let statusItemController: MacrosStatusItemController
    var daemonSession: MacroDaemonSession?

    private var studioBackend: MacrosStudioControlBackend?
    private var studioStore: MacrosStudioStore?
    private let studioWindowHost = MacrosStudioWindowHost()
    private var stopped = false

    init(
        vault: MacroVault,
        socketPath: String,
        hidSource: IOHIDManagerKeypadSource,
        shutdownFlag: ShutdownFlag
    ) {
        self.vault = vault
        self.socketPath = socketPath
        self.hidSource = hidSource
        self.shutdownFlag = shutdownFlag
        self.statusItemController = MacrosStatusItemController(installStatusItem: true)

        statusItemController.onToggleStudioWindow = { [weak self] in
            self?.toggleWindow()
        }
        statusItemController.onOpenStudioWindow = { [weak self] in
            self?.openWindow(tab: nil)
        }
        statusItemController.onTogglePause = { [weak self] in
            self?.togglePause()
        }
        statusItemController.onQuit = { [weak self] in
            self?.stopApp()
        }
    }

    func attach(session: MacroDaemonSession) {
        daemonSession = session
        let backend = LiveMacrosStudioBackend.make(
            dispatcher: session.dispatcher,
            vault: vault,
            socketPath: socketPath,
            session: session,
            hidSource: hidSource
        )
        let store = MacrosStudioStore(backend: backend)
        store.onStatusSummaryChanged = { [weak self] isPaused, isRecording, wootingConnected in
            self?.statusItemController.apply(
                isPaused: isPaused,
                isRecording: isRecording,
                wootingConnected: wootingConnected
            )
        }
        self.studioBackend = backend
        self.studioStore = store
        studioWindowHost.attach(store: store)

        let snap = store.currentSnapshot
        statusItemController.apply(
            isPaused: snap.isPaused,
            isRecording: store.renderState.chrome.isDockRecordActive,
            wootingConnected: snap.connectedDevices.contains(where: \.isWootingUwU)
        )
    }

    func openWindow(tab: MacrosPanelTab?) {
        studioWindowHost.openWindow(tab: tab, activateApp: true)
    }

    func closeWindow() {
        studioWindowHost.closeWindow()
    }

    func toggleWindow() {
        studioWindowHost.toggleWindow(activateApp: true)
    }

    func togglePause() {
        _ = studioStore?.togglePaused()
    }

    func updateBackend(_ mutate: (inout MacrosStudioDaemonSnapshot) -> Void) {
        studioBackend?.updateSnapshot(mutate)
    }

    func applyDevices(_ devices: [HidDeviceInfo]) {
        studioBackend?.pushDevices(devices)
        if studioStore == nil {
            let hasUwU = devices.contains(where: \.isWootingUwU)
            statusItemController.apply(isPaused: false, isRecording: false, wootingConnected: hasUwU)
        }
    }

    func stopApp() {
        guard !stopped else { return }
        stopped = true
        shutdownFlag.stop()
        daemonSession?.requestWake()
        studioWindowHost.closeWindow()
        statusItemController.remove()
        let app = NSApplication.shared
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
}

/// Runs `OwO Macros` as a native `LSUIElement` AppKit menu-bar app with the Variant C Studio Window
/// while running `MacroDaemonRunner` cleanly on a background worker thread.
@MainActor
private func runWindowMode(socketArg: String?) -> Int32 {
    let resolvedPath: String
    do {
        resolvedPath = try socketArg.map(expandSocketArg) ?? resolveSocketPath()
    } catch let err as OwoCtlError {
        printJSON([
            "ok": .bool(false),
            "code": .string(err.errorCode.rawValue),
            "error": .string(err.description),
        ], toStderr: true)
        return 1
    } catch {
        printJSON([
            "ok": .bool(false),
            "code": .string(ErrorCode.unavailable.rawValue),
            "error": .string("\(error)"),
        ], toStderr: true)
        return 1
    }

    let instanceLock: InstanceLock
    switch acquireDaemonInstanceLock() {
    case .acquired(let lock):
        instanceLock = lock
    case .alreadyRunning:
        return 0
    case .failed:
        return 1
    }
    defer { instanceLock.release() }

    let app = NSApplication.shared
    app.setActivationPolicy(.accessory)
    app.applicationIconImage = MacrosAppIcon.resolveApplicationIcon()

    let vault = MacroVault()
    let hidSource = IOHIDManagerKeypadSource()
    let shutdownFlag = ShutdownFlag()
    let windowHost = MacrosWindowHost(
        vault: vault,
        socketPath: resolvedPath,
        hidSource: hidSource,
        shutdownFlag: shutdownFlag
    )
    let hostAdapter = WindowMacroSessionHostAdapter(windowHost: windowHost)

    // Capture NSWorkspace.shared.notificationCenter on @MainActor before spawning the background daemon thread.
    let wakeCenter = NSWorkspace.shared.notificationCenter

    let daemonGroup = DispatchGroup()
    daemonGroup.enter()
    let workerThread = Thread {
        defer { daemonGroup.leave() }
        _ = MacroDaemonRunner.run(
            socketPath: resolvedPath,
            once: false,
            hidSource: hidSource,
            vault: vault,
            standaloneFallback: true,
            reconnectOnDisconnect: true,
            syncConfigOnConnect: true,
            seedWootingDefaultsIfMissing: true,
            guiCapable: true,
            openSettingsURL: { urlString in
                guard let url = URL(string: urlString), shutdownFlag.isRunning() else { return false }
                if Thread.isMainThread {
                    return MainActor.assumeIsolated { NSWorkspace.shared.open(url) }
                }
                final class SettingsOpenResult: @unchecked Sendable {
                    private let lock = NSLock()
                    var opened = false
                    func set(_ v: Bool) { lock.lock(); opened = v; lock.unlock() }
                    func get() -> Bool { lock.lock(); defer { lock.unlock() }; return opened }
                }
                let result = SettingsOpenResult()
                let sem = DispatchSemaphore(value: 0)
                DispatchQueue.main.async {
                    result.set(NSWorkspace.shared.open(url))
                    sem.signal()
                }
                _ = sem.wait(timeout: .now() + .milliseconds(500))
                return result.get()
            },
            activateAppBeforePrompt: {
                guard shutdownFlag.isRunning() else { return }
                if Thread.isMainThread {
                    MainActor.assumeIsolated { NSApp.activate(ignoringOtherApps: true) }
                    return
                }
                let sem = DispatchSemaphore(value: 0)
                DispatchQueue.main.async {
                    NSApp.activate(ignoringOtherApps: true)
                    sem.signal()
                }
                _ = sem.wait(timeout: .now() + .milliseconds(250))
            },
            wakeNotificationCenter: wakeCenter,
            hostAdapter: hostAdapter,
            shouldContinue: { shutdownFlag.isRunning() },
            onDispatcherReady: { _ in },
            onSessionReady: { session in
                Task { @MainActor in
                    windowHost.attach(session: session)
                }
            }
        )
    }
    workerThread.name = "dev.owo.macrosd.runner"
    workerThread.start()

    Darwin.signal(SIGINT, SIG_IGN)
    Darwin.signal(SIGTERM, SIG_IGN)
    let sigint = DispatchSource.makeSignalSource(signal: SIGINT, queue: .main)
    let sigterm = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
    sigint.setEventHandler {
        Task { @MainActor in windowHost.stopApp() }
    }
    sigterm.setEventHandler {
        Task { @MainActor in windowHost.stopApp() }
    }
    sigint.resume()
    sigterm.resume()

    app.run()

    sigint.cancel()
    sigterm.cancel()
    windowHost.stopApp()
    daemonGroup.wait()
    return 0
}

/// Window host adapter hopping session publications onto `@MainActor`.
private final class WindowMacroSessionHostAdapter: MacroSessionHostAdapter, @unchecked Sendable {
    private let windowHost: MacrosWindowHost
    private let shutdownFlag: ShutdownFlag

    init(windowHost: MacrosWindowHost) {
        self.windowHost = windowHost
        self.shutdownFlag = windowHost.shutdownFlag
    }

    func openPanel(tab: String?) -> Bool {
        let parsed = MacrosPanelTab.parse(tab)
        Task { @MainActor in windowHost.openWindow(tab: parsed) }
        return true
    }

    func closePanel() -> Bool {
        Task { @MainActor in windowHost.closeWindow() }
        return true
    }

    func relaunch() -> Bool {
        switch shutdownFlag.claimRelaunch() {
        case .shuttingDown:
            return false
        case .alreadyClaimed:
            return true
        case .claimed:
            let scheduled = ProcessRelauncher.relaunchCurrentProcess(
                serviceLabel: MacroPermissionId.canonicalBundleId
            ) {
                DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(100)) {
                    Task { @MainActor in self.windowHost.stopApp() }
                }
            }
            if !scheduled {
                shutdownFlag.releaseRelaunchClaim()
            }
            return scheduled
        }
    }

    func publishPause(_ paused: Bool) {
        Task { @MainActor in windowHost.updateBackend { $0.isPaused = paused } }
    }
    func publishCaptured(_ trigger: KeybindTrigger?) {
        Task { @MainActor in
            windowHost.updateBackend { $0.capture = MacrosStudioCaptureSnapshot(isActive: false, captured: trigger) }
        }
    }
    func publishBindings(_ bindings: [MacroBinding]) {
        Task { @MainActor in windowHost.updateBackend { $0.bindings = bindings } }
    }
    func publishDevices(_ devices: [HidDeviceInfo]) {
        Task { @MainActor in windowHost.applyDevices(devices) }
    }
    func publishInput(_ event: UnifiedInputEvent) {
        let formatted = MacrosStudioDaemonSnapshot.formatObservedInput(event)
        Task { @MainActor in windowHost.updateBackend { $0.lastKeyEventText = formatted } }
    }
    func publishConnection(_ connected: Bool) {
        Task { @MainActor in windowHost.updateBackend { $0.isSyncedToOwod = connected } }
    }
    func publishConfig(_ config: MacroLKGConfig) {
        Task { @MainActor in windowHost.updateBackend { $0.appliedConfig = config } }
    }
    func publishPermissions(_ snapshot: MacroPermissionsSnapshot) {
        Task { @MainActor in windowHost.updateBackend { $0.permissions = snapshot } }
    }
}

@MainActor
private func runMain() -> Int32 {
    // Defense-in-depth: ignore SIGPIPE so closed Unix sockets/pipes return EPIPE instead of terminating.
    Darwin.signal(SIGPIPE, SIG_IGN)

    let mode: MacrosCLIOptions
    do {
        mode = try MacrosCLIOptions.parse(CommandLine.arguments)
    } catch let err as MacrosCLIParseError {
        printJSON([
            "ok": .bool(false),
            "error": .string(err.description),
        ], toStderr: true)
        return 2
    } catch {
        printJSON([
            "ok": .bool(false),
            "error": .string("\(error)"),
        ], toStderr: true)
        return 2
    }

    switch mode {
    case .help:
        printJSON([
            "ok": .bool(true),
            "usage": .string("owo-macrosd [--window [--socket <path>] | --headless [--socket <path>] [--once] | --socket <path> [--once] | --validate-manifest <path> | --doctor | --self-check | --manifest]"),
        ])
        return 0
    case .validateManifest(let path):
        return runValidateManifest(path: path)
    case .doctor:
        return runDoctor()
    case .selfCheck:
        return runSelfCheck()
    case .manifest:
        return runAbilityManifest()
    case .headless(let socketArg, let once):
        return runDaemon(socketArg: socketArg, once: once)
    case .window(let socketArg):
        return runWindowMode(socketArg: socketArg)
    }
}

exit(runMain())
