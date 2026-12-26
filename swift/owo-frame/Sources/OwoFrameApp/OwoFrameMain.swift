import AppKit
import Darwin
import Foundation
import OwoCtlSwift
import OwoFrameCore

@main
struct OwoFrameMain {
    static func main() {
        let code = run(arguments: CommandLine.arguments)
        Darwin.exit(code)
    }

    private static func run(arguments: [String]) -> Int32 {
        let options: FrameCLIOptions
        do {
            options = try FrameCLIOptions.parse(arguments)
        } catch {
            FrameDaemonSession.printJSON([
                "ok": .bool(false),
                "error": .string("\(error)"),
            ], toStderr: true)
            return 2
        }

        switch options {
        case .help:
            printUsage()
            return 0

        case .manifest:
            do {
                FrameDaemonSession.printJSON(try FrameDaemonSession.manifestPayload())
                return 0
            } catch {
                FrameDaemonSession.printJSON([
                    "ok": .bool(false),
                    "error": .string("\(error)"),
                ], toStderr: true)
                return 1
            }

        case .doctor(let socketArg):
            let socketPath = resolveEffectiveSocketPath(socketArg: socketArg)
            let permBackend = LiveFramePermissionBackend()
            let permissions = PermissionCoordinator(backend: permBackend, guiCapable: false)
            let windowBackend = AXWindowBackend()
            let report = FrameDaemonSession.doctorReport(
                permissions: permissions,
                windowBackend: windowBackend,
                socketPath: socketPath,
                redactPath: redactHomePath
            )
            FrameDaemonSession.printJSON(report)
            return 0

        case .headless(let socketArg):
            guard let socketPath = resolveEffectiveSocketPath(socketArg: socketArg) else {
                FrameDaemonSession.printJSON([
                    "ok": .bool(false),
                    "error": .string("Could not resolve owod.sock path"),
                ], toStderr: true)
                return 1
            }
            return runHeadless(socketPath: socketPath)

        case .window(let socketArg):
            guard let socketPath = resolveEffectiveSocketPath(socketArg: socketArg) else {
                FrameDaemonSession.printJSON([
                    "ok": .bool(false),
                    "error": .string("Could not resolve owod.sock path"),
                ], toStderr: true)
                return 1
            }
            return MainActor.assumeIsolated {
                runWindowApp(socketPath: socketPath)
            }
        }
    }

    private static func runHeadless(socketPath: String) -> Int32 {
        let instanceLock: FrameInstanceLock
        do {
            instanceLock = try FrameInstanceLock.acquire()
        } catch {
            FrameDaemonSession.printJSON([
                "ok": .bool(false),
                "error": .string("\(error)"),
            ], toStderr: true)
            return 1
        }
        defer { instanceLock.release() }

        let permBackend = LiveFramePermissionBackend()
        let permissions = PermissionCoordinator(backend: permBackend, guiCapable: false)
        let windowBackend = AXWindowBackend()
        let controller = FrameController(
            windowBackend: windowBackend,
            captureBackend: LiveScreenCaptureBackend(),
            inputBackend: LiveInputSynthesisBackend(windowBackend: windowBackend),
            permissions: permissions
        )
        let session = FrameDaemonSession(socketPath: socketPath, controller: controller, standaloneFallback: true)

        controller.setQuitHandler {
            session.requestStop()
        }

        let signalSources = installTerminationSignals {
            session.requestStop()
        }
        defer { signalSources.forEach { $0.cancel() } }

        return session.run()
    }

    @MainActor
    private static func runWindowApp(socketPath: String) -> Int32 {
        let instanceLock: FrameInstanceLock
        do {
            instanceLock = try FrameInstanceLock.acquire()
        } catch {
            FrameDaemonSession.printJSON([
                "ok": .bool(false),
                "error": .string("\(error)"),
            ], toStderr: true)
            return 1
        }
        defer { instanceLock.release() }

        let app = NSApplication.shared
        app.setActivationPolicy(.accessory)

        let permBackend = LiveFramePermissionBackend()
        let permissions = PermissionCoordinator(backend: permBackend, guiCapable: true)
        let windowBackend = AXWindowBackend()
        let captureBackend = LiveScreenCaptureBackend()
        let inputBackend = LiveInputSynthesisBackend(windowBackend: windowBackend)
        let controller = FrameController(
            windowBackend: windowBackend,
            captureBackend: captureBackend,
            inputBackend: inputBackend,
            permissions: permissions
        )
        let router = FrameActionRouter(controller: controller, isConnectedToOwod: false, socketPath: socketPath)
        let hotkeyBridge = CarbonHotkeyBridge()

        let statusController = FrameStatusItemController(
            installStatusItem: true,
            accessibilityTrusted: permissions.isAccessibilityTrusted(),
            hotkeyConflict: false,
            connectedToOwod: false,
            agentInputEnabled: controller.agentInputEnabled
        )

        let refreshStatusUI: @Sendable () -> Void = {
            let trusted = permissions.isAccessibilityTrusted()
            let conflict = hotkeyBridge.hasConflict
            let connected = router.isConnectedToOwod
            let agentInput = controller.agentInputEnabled
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    statusController.apply(
                        accessibilityTrusted: trusted,
                        hotkeyConflict: conflict,
                        connectedToOwod: connected,
                        agentInputEnabled: agentInput
                    )
                }
            }
        }

        let dispatchQueue = DispatchQueue(label: "dev.owo.frame.action-dispatch", qos: .userInteractive)
        let dispatchSnap: @Sendable (SnapZone) -> Void = { zone in
            dispatchQueue.async {
                _ = try? router.dispatch(
                    action: "snap",
                    arguments: ["zone": .string(zone.rawValue)],
                    triggerPermissionPromptIfDenied: true
                )
                refreshStatusUI()
            }
        }

        let registerHotkeys: @MainActor () -> Void = {
            _ = hotkeyBridge.register { zone in
                dispatchSnap(zone)
            }
            controller.updateHotkeyStatus(
                registered: hotkeyBridge.isRegistered,
                conflict: hotkeyBridge.hasConflict
            )
            refreshStatusUI()
        }

        let session = FrameDaemonSession(
            socketPath: socketPath,
            controller: controller,
            standaloneFallback: true,
            onConnectionChanged: { connected in
                router.setConnectedToOwod(connected)
                refreshStatusUI()
            },
            onStateChanged: {
                refreshStatusUI()
            }
        )

        let stopEverything: @Sendable () -> Void = {
            session.requestStop()
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    hotkeyBridge.unregister()
                    statusController.remove()
                    NSApp.terminate(nil)
                }
            }
        }

        controller.setQuitHandler {
            stopEverything()
        }

        statusController.onSnap = { zone in
            dispatchSnap(zone)
        }
        statusController.onToggleAgentInput = { enabled in
            dispatchQueue.async {
                _ = try? router.dispatch(
                    action: "set_agent_input",
                    arguments: ["enabled": .bool(enabled)],
                    triggerPermissionPromptIfDenied: false
                )
                refreshStatusUI()
            }
        }
        statusController.onGrantAccessibility = {
            dispatchQueue.async {
                _ = try? router.dispatch(
                    action: "request_permission",
                    arguments: [
                        "permission": .string(FramePermissionId.accessibility.rawValue),
                        "mode": .string(FramePermissionRequestMode.auto.rawValue),
                    ],
                    triggerPermissionPromptIfDenied: false
                )
                refreshStatusUI()
            }
        }
        statusController.onRetryHotkeys = {
            registerHotkeys()
        }
        statusController.onQuit = {
            stopEverything()
        }

        let trustWatcher = AccessibilityTrustWatcher(
            isTrustedProvider: { permBackend.isAccessibilityTrusted() },
            onTrustChanged: { _ in
                _ = permissions.refreshAndNotifyIfChanged(force: true)
                session.markStateDirty()
                refreshStatusUI()
            }
        )
        trustWatcher.start()
        defer { trustWatcher.stop() }

        let signalSources = installTerminationSignals {
            stopEverything()
        }
        defer { signalSources.forEach { $0.cancel() } }

        registerHotkeys()

        let daemonThread = Thread {
            _ = session.run()
        }
        daemonThread.name = "dev.owo.frame.daemon"
        daemonThread.start()

        app.run()
        session.requestStop()
        hotkeyBridge.unregister()
        return 0
    }

    private static func resolveEffectiveSocketPath(socketArg: String?) -> String? {
        if let socketArg {
            return FrameCLIOptions.expandSocketArg(socketArg)
        }
        return try? resolveSocketPath()
    }

    private static func redactHomePath(_ path: String) -> String {
        if let home = ProcessInfo.processInfo.environment["HOME"], !home.isEmpty, path.hasPrefix(home) {
            return "~" + path.dropFirst(home.count)
        }
        return path
    }

    private static func installTerminationSignals(onSignal: @escaping @Sendable () -> Void) -> [DispatchSourceSignal] {
        var sources: [DispatchSourceSignal] = []
        let queue = DispatchQueue(label: "dev.owo.frame.signals")
        for sig in [SIGINT, SIGTERM] {
            Darwin.signal(sig, SIG_IGN)
            let source = DispatchSource.makeSignalSource(signal: sig, queue: queue)
            source.setEventHandler(handler: onSignal)
            source.resume()
            sources.append(source)
        }
        return sources
    }

    private static func printUsage() {
        let usage = """
        Usage: owo-frame [--window | --headless | --doctor | --manifest] [--socket <path>]
          --window          Run the macOS menu-bar app + global Carbon hotkeys (default inside .app bundle)
          --headless        Run the owod control-plane daemon without menu-bar UI
          --doctor          Print JSON diagnostics for Accessibility trust, displays, and owod socket
          --manifest        Print AbilityManifest v2 JSON for service_id 'frame'
          --socket <path>   Override owod.sock path (supports ${OWO_HOME} and ~/)
        """
        FileHandle.standardOutput.write(Data((usage + "\n").utf8))
    }
}
