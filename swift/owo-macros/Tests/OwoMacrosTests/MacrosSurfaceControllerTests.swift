import Foundation
import XCTest
@testable import OwoCtlSwift
@testable import OwoMacros
@testable import OwoMacrosUI

final class MacrosSurfaceControllerTests: XCTestCase {
    private final class MutableBox<T>: @unchecked Sendable {
        var value: T
        init(_ value: T) { self.value = value }
    }

    @MainActor
    func testConnectedQuitAndPanelActionsRouteThroughOwodWithZeroLocalFallbackOnFailure() async throws {
        let controlCalls = MutableBox<[ServiceCallParams]>([])
        let standaloneCalls = MutableBox<[String]>([])
        let failNext = MutableBox(false)

        let backend = MacrosStudioControlBackend(
            initialSnapshot: MacrosStudioDaemonSnapshot(isSyncedToOwod: true),
            controlCall: { call in
                controlCalls.value.append(call)
                if failNext.value {
                    throw OwoCtlError.remoteError(ErrorObject(code: .timeout, message: "simulated owod timeout"))
                }
                switch call.action {
                case "panel_open":
                    return ["opened": .bool(true)]
                case "panel_close":
                    return ["closed": .bool(true)]
                case "quit":
                    return ["quitting": .bool(true)]
                default:
                    return [:]
                }
            },
            configSet: { _, _, _ in [:] },
            standaloneCall: { action, _ in
                standaloneCalls.value.append(action)
                return [:]
            }
        )

        let visible = MutableBox(false)
        let errors = MutableBox<[String]>([])
        let surface = MacrosSurfaceController(
            backend: backend,
            isWindowVisible: { visible.value },
            onError: { action, _ in errors.value.append(action) }
        )

        // 1. Open and toggle window route through `panel_open` and `panel_close`.
        surface.handleOpenWindow(tab: .settings)
        await surface.waitForPendingAction()
        surface.handleToggleWindow()
        await surface.waitForPendingAction()
        visible.value = true
        surface.handleToggleWindow()
        await surface.waitForPendingAction()

        // 2. Menu-bar Quit routes through `service.call(service_id: "macros", action: "quit")` over owod.
        surface.handleQuit()
        await surface.waitForPendingAction()

        XCTAssertEqual(controlCalls.value.map(\.serviceId), ["macros", "macros", "macros", "macros"])
        XCTAssertEqual(controlCalls.value.map(\.action), ["panel_open", "panel_open", "panel_close", "quit"])
        XCTAssertEqual(controlCalls.value[0].arguments["tab"]?.stringValue, "settings")
        XCTAssertTrue(standaloneCalls.value.isEmpty, "connected mode must never invoke standalone handlers")
        XCTAssertTrue(errors.value.isEmpty)

        // 3. When connected `owod` Quit fails/times out, zero local fallback runs and error is surfaced.
        failNext.value = true
        surface.handleQuit()
        await surface.waitForPendingAction()

        XCTAssertEqual(errors.value, ["quit"])
        XCTAssertNotNil(surface.lastErrorMessage)
        XCTAssertTrue(standaloneCalls.value.isEmpty, "failed connected Quit must never fall back locally")
    }

    @MainActor
    func testStandaloneQuitAndPanelActionsInvokeLocalSessionOwnerOnce() async throws {
        let hostAdapter = RecordingMacroSessionHostAdapter()
        let session = MacroDaemonSession(
            clock: ManualClock(initialMs: 1_000),
            sink: InMemoryMacroSessionTransport(),
            hostAdapter: hostAdapter
        )

        let remoteCalled = MutableBox(false)
        let backend = MacrosStudioControlBackend(
            initialSnapshot: MacrosStudioDaemonSnapshot(isSyncedToOwod: false),
            controlCall: { _ in
                remoteCalled.value = true
                return [:]
            },
            configSet: { _, _, _ in [:] },
            standaloneCall: { action, args in
                try session.handleServiceCall(action: action, arguments: args)
            }
        )

        let visible = MutableBox(false)
        let surface = MacrosSurfaceController(
            backend: backend,
            isWindowVisible: { visible.value }
        )

        surface.handleOpenWindow(tab: MacrosPanelTab.keypad)
        await surface.waitForPendingAction()
        visible.value = true
        surface.handleToggleWindow()
        await surface.waitForPendingAction()
        surface.handleQuit()
        await surface.waitForPendingAction()

        XCTAssertFalse(remoteCalled.value, "standalone mode must not dial owod")
        XCTAssertEqual(hostAdapter.openedTabs, ["keypad"])
        XCTAssertEqual(hostAdapter.closeCount, 1)
        XCTAssertEqual(hostAdapter.quitCount, 1)
    }

    func testMacrosAbilityManifestDeclaresLifecycleQuitAndValidates() throws {
        let manifest = MacroDispatcher.defaultAbilityManifest()
        try manifest.validate()
        XCTAssertTrue(manifest.commands.contains(where: { $0.name == "lifecycle.quit" }))
    }

    @MainActor
    func testMenuBarQuitAndPanelActionsRouteEndToEndThroughIsolatedOwod() async throws {
        let repoRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let owodBin = repoRoot.appendingPathComponent("target/debug/owod")
        guard FileManager.default.isExecutableFile(atPath: owodBin.path) else {
            throw XCTSkip("target/debug/owod not built; run cargo build --bin owod")
        }

        let rootDir = URL(fileURLWithPath: "/tmp/owo-m590-\(UUID().uuidString.prefix(8))", isDirectory: true)
        let dataDir = rootDir.appendingPathComponent("data", isDirectory: true)
        let homeDir = rootDir.appendingPathComponent("home", isDirectory: true)
        let vaultDir = homeDir.appendingPathComponent("products/macros", isDirectory: true)
        let sockPath = rootDir.appendingPathComponent("owod.sock").path
        try FileManager.default.createDirectory(at: dataDir, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: vaultDir, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: rootDir.path)
        defer { try? FileManager.default.removeItem(at: rootDir) }

        let owodProc = Process()
        owodProc.executableURL = owodBin
        owodProc.arguments = ["serve", "--socket", sockPath, "--data-dir", dataDir.path]
        owodProc.environment = [
            "HOME": homeDir.path,
            "OWO_HOME": homeDir.path,
            "PATH": ProcessInfo.processInfo.environment["PATH"] ?? "/usr/bin:/bin",
        ]
        owodProc.standardInput = FileHandle.nullDevice
        owodProc.standardOutput = FileHandle.nullDevice
        owodProc.standardError = FileHandle.nullDevice
        try owodProc.run()
        defer {
            if owodProc.isRunning {
                owodProc.terminate()
                owodProc.waitUntilExit()
            }
        }

        let sockDeadline = Date().addingTimeInterval(5)
        while !FileManager.default.fileExists(atPath: sockPath) && Date() < sockDeadline {
            try await Task.sleep(nanoseconds: 25_000_000)
        }
        XCTAssertTrue(FileManager.default.fileExists(atPath: sockPath), "isolated owod.sock did not appear")

        final class FlagBox: @unchecked Sendable {
            private let lock = NSLock()
            var value = true
            func get() -> Bool { lock.withLock { value } }
            func set(_ v: Bool) { lock.withLock { value = v } }
        }
        let keepRunning = FlagBox()
        let hostAdapter = RecordingMacroSessionHostAdapter()
        let runnerExited = FlagBox()
        runnerExited.set(false)
        let worker = Thread {
            defer {
                runnerExited.set(true)
            }
            _ = MacroDaemonRunner.run(
                socketPath: sockPath,
                once: false,
                vault: MacroVault(directoryURL: vaultDir),
                standaloneFallback: false,
                reconnectOnDisconnect: false,
                syncConfigOnConnect: false,
                seedWootingDefaultsIfMissing: false,
                guiCapable: false,
                hostAdapter: hostAdapter,
                shouldContinue: { keepRunning.get() }
            )
        }
        worker.start()
        defer {
            keepRunning.set(false)
        }

        let regDeadline = Date().addingTimeInterval(5)
        while !hostAdapter.connected && Date() < regDeadline {
            try await Task.sleep(nanoseconds: 25_000_000)
        }
        XCTAssertTrue(hostAdapter.connected, "MacroDaemonRunner did not connect to isolated owod")

        let backend = MacrosStudioControlBackend(
            initialSnapshot: MacrosStudioDaemonSnapshot(isSyncedToOwod: true),
            socketPath: sockPath
        )
        let visible = MutableBox(false)
        let surface = MacrosSurfaceController(
            backend: backend,
            isWindowVisible: { visible.value }
        )

        surface.handleOpenWindow(tab: MacrosPanelTab.settings)
        await surface.waitForPendingAction()
        XCTAssertNil(surface.lastErrorMessage)
        XCTAssertEqual(hostAdapter.openedTabs, ["settings"])

        visible.value = true
        surface.handleToggleWindow()
        await surface.waitForPendingAction()
        XCTAssertNil(surface.lastErrorMessage)
        XCTAssertEqual(hostAdapter.closeCount, 1)

        surface.handleQuit()
        await surface.waitForPendingAction()
        XCTAssertNil(surface.lastErrorMessage)

        let exitDeadline = Date().addingTimeInterval(5)
        while !runnerExited.get() && Date() < exitDeadline {
            try await Task.sleep(nanoseconds: 25_000_000)
        }
        XCTAssertTrue(runnerExited.get(), "MacroDaemonRunner must exit cleanly after lifecycle.quit RPC")
        XCTAssertEqual(hostAdapter.quitCount, 1)
    }

    @MainActor
    func testRapidDoubleToggleEvaluatesVisibilityAfterPriorActionCompletes() async throws {
        let visible = MutableBox(false)
        let actions = MutableBox<[String]>([])
        let backend = MacrosStudioControlBackend(
            initialSnapshot: MacrosStudioDaemonSnapshot(isSyncedToOwod: true),
            controlCall: { call in
                actions.value.append(call.action)
                if call.action == "panel_open" {
                    visible.value = true
                    return ["opened": .bool(true)]
                }
                if call.action == "panel_close" {
                    visible.value = false
                    return ["closed": .bool(true)]
                }
                return [:]
            },
            configSet: { _, _, _ in [:] }
        )
        let surface = MacrosSurfaceController(
            backend: backend,
            isWindowVisible: { visible.value }
        )

        surface.handleToggleWindow()
        surface.handleToggleWindow()
        await surface.waitForPendingAction()

        XCTAssertNil(surface.lastErrorMessage)
        XCTAssertEqual(actions.value, ["panel_open", "panel_close"])
    }
}
