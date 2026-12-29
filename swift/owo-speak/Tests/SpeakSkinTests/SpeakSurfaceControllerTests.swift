import Darwin
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
@testable import SpeakSkin
import XCTest

private final class LockedList<Element: Sendable>: @unchecked Sendable {
    private let lock = NSLock()
    private var items: [Element] = []

    func append(_ element: Element) {
        lock.withLock { items.append(element) }
    }

    func snapshot() -> [Element] {
        lock.withLock { items }
    }
}

private final class LockedFlag: @unchecked Sendable {
    private let lock = NSLock()
    private var value = false

    func set(_ next: Bool) {
        lock.withLock { value = next }
    }

    func get() -> Bool {
        lock.withLock { value }
    }
}

private final class ConnectedControlPlaneStub: SpeakControlPlanePort, @unchecked Sendable {
    let isStandalone: Bool = false
    func fetchRuntimeConfig() throws -> SpeakRuntimeConfig { .defaultConfig }
    func writeSpeakConfig(_ entries: [SpeakConfigEntry]) throws {}
    func writeGlobalConfig(_ entries: [SpeakConfigEntry]) throws {}
    func reportAuthPermissions(_ arguments: [String: JSONValue]) throws {}
}

final class SpeakSurfaceControllerTests: XCTestCase {
    private func makeDispatcher(connected: Bool) throws -> (SpeakServiceDispatcher, URL) {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("owo-speak-surf-\(UUID().uuidString.lowercased())", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: dir.path)
        addTeardownBlock { try? FileManager.default.removeItem(at: dir) }

        let vault = try SpeakVault(rootDirectory: dir.appendingPathComponent("vault"), encrypt: false, keyStore: InMemoryKeyStore())
        let clock = ManualSpeakClock(initialMs: 1_000)
        let controller = SpeakController(
            vault: vault,
            hardMute: HardMuteCoordinator(broker: StandaloneHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig()),
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        let skinRegistry = SpeakSkinRegistry()
        let injector = SpeakInputInjector(controller: controller, skinRegistry: skinRegistry, manualClock: clock)
        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: skinRegistry,
            injector: injector,
            capturesRoot: dir.appendingPathComponent("captures", isDirectory: true)
        )
        if connected {
            let stub = ConnectedControlPlaneStub()
            dispatcher.bindControlPlane(stub)
            // Keep stub alive across the test via objc_setAssociatedObject-free teardown capture.
            addTeardownBlock { _ = stub }
        }
        return (dispatcher, dir)
    }

    @MainActor
    func testMenuBarQuitAndPanelActionsRouteThroughOwodWhenConnectedWithZeroLocalFallbackOnFailure() throws {
        let (dispatcher, _) = try makeDispatcher(connected: true)
        let localQuitFired = LockedFlag()
        dispatcher.onQuitRequested = { localQuitFired.set(true) }

        let recordedCalls = LockedList<ServiceCallParams>()
        let shouldFail = LockedFlag()
        let actions = SpeakUIActions(dispatcher: dispatcher) { call in
            recordedCalls.append(call)
            if shouldFail.get() {
                throw OwoCtlError.remoteError(ErrorObject(code: .timeout, message: "simulated owod timeout"))
            }
            return try dispatcher.dispatchRequest(
                method: "service.call",
                params: try JSONValue.fromEncodable(call),
                deferQuitSideEffect: true
            )
        }

        let studioVisible = LockedFlag()
        let errors = LockedList<String>()
        let surface = SpeakSurfaceController(
            actions: actions,
            isStudioVisible: { studioVisible.get() },
            onError: { action, _ in errors.append(action) }
        )

        // 1. Open and toggle studio route through `panel_open` and `panel_close`.
        surface.handleOpenStudio(tab: .settings)
        surface.waitForPendingActions()
        surface.handleToggleStudio()
        surface.waitForPendingActions()
        studioVisible.set(true)
        surface.handleToggleStudio()
        surface.waitForPendingActions()

        // 2. Menu-bar Quit routes through `service.call(service_id: "speak", action: "quit")` over owod.
        surface.handleQuit()
        surface.waitForPendingActions()

        let calls = recordedCalls.snapshot()
        XCTAssertEqual(calls.map(\.serviceId), ["speak", "speak", "speak", "speak"])
        XCTAssertEqual(calls.map(\.action), ["panel_open", "panel_open", "panel_close", "quit"])
        XCTAssertEqual(calls[0].arguments["tab"]?.stringValue, "settings")
        XCTAssertTrue(errors.snapshot().isEmpty)
        XCTAssertFalse(localQuitFired.get(), "connected quit must wait for OwodProductLink replyOk flush, not bypass via standalone callback")

        // 3. When owod rejects or times out on connected Quit, zero local quit runs and error is surfaced.
        shouldFail.set(true)
        surface.handleQuit()
        surface.waitForPendingActions()
        XCTAssertEqual(errors.snapshot(), ["quit"])
        XCTAssertFalse(localQuitFired.get(), "failed/timed-out connected Quit must never fall back locally")
    }

    @MainActor
    func testStandaloneQuitInvokesLocalOwnerOnce() throws {
        let (dispatcher, _) = try makeDispatcher(connected: false)
        let quitCount = LockedList<Bool>()
        dispatcher.onQuitRequested = { quitCount.append(true) }

        let remoteInvoked = LockedFlag()
        let actions = SpeakUIActions(dispatcher: dispatcher) { _ in
            remoteInvoked.set(true)
            return [:]
        }
        let surface = SpeakSurfaceController(actions: actions)
        surface.handleQuit()
        surface.waitForPendingActions()

        XCTAssertFalse(remoteInvoked.get(), "standalone mode must not dial remote transport")
        XCTAssertEqual(quitCount.snapshot().count, 1)
    }

    func testSpeakCaptureExternalOutPathStagesValidatesAndPromotes0600AndRejectsUnsafePaths() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("owo-speak-ext-cap-\(UUID().uuidString.lowercased())", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: root.path)
        addTeardownBlock { try? FileManager.default.removeItem(at: root) }

        let capturesRoot = root.appendingPathComponent("owo/global/captures", isDirectory: true)
        let approvedDir = root.appendingPathComponent("approved", isDirectory: true)
        try FileManager.default.createDirectory(at: approvedDir, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: approvedDir.path)

        let extURL = approvedDir.appendingPathComponent("speak-ext.png", isDirectory: false)
        let res = try SpeakOffscreenRenderer.capture(
            request: CaptureRequest(surface: "speak", outPath: extURL.path, includeLayoutRects: true),
            skin: NativeMinimalSkin(),
            state: .idle,
            capturesRoot: capturesRoot
        )
        XCTAssertEqual(URL(fileURLWithPath: res.pngPath).standardizedFileURL, extURL.standardizedFileURL)
        XCTAssertEqual(res.sha256.count, 64)
        var st = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(extURL.path, &st), 0)
        XCTAssertEqual(st.st_mode & 0o777, 0o600)
        XCTAssertEqual(
            try FileManager.default.contentsOfDirectory(atPath: capturesRoot.path).count,
            0,
            "external --out promotion must leave zero staging files in capturesRoot"
        )

        // World-writable parent fails closed without touching target.
        let worldDir = root.appendingPathComponent("world", isDirectory: true)
        try FileManager.default.createDirectory(at: worldDir, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o777], ofItemAtPath: worldDir.path)
        let worldTarget = worldDir.appendingPathComponent("bad.png", isDirectory: false)
        XCTAssertThrowsError(try SpeakOffscreenRenderer.capture(
            request: CaptureRequest(surface: "speak", outPath: worldTarget.path),
            skin: NativeMinimalSkin(),
            state: .idle,
            capturesRoot: capturesRoot
        ))
        XCTAssertFalse(FileManager.default.fileExists(atPath: worldTarget.path))
    }

    func testSpeakAbilityManifestIncludesLifecycleQuitAndValidates() throws {
        let manifest = SpeakController.buildAbilityManifest()
        try manifest.validate(forServiceID: OwoCtlConstants.speakServiceID)
        XCTAssertTrue(manifest.commands.contains(where: { $0.name == "lifecycle.quit" }))
    }

    @MainActor
    func testOwodProductLinkQuitAndPanelActionsRouteEndToEndThroughIsolatedOwod() async throws {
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

        let rootDir = URL(fileURLWithPath: "/tmp/owo-s590-\(UUID().uuidString.prefix(8))", isDirectory: true)
        let dataDir = rootDir.appendingPathComponent("data", isDirectory: true)
        let homeDir = rootDir.appendingPathComponent("home", isDirectory: true)
        let sockPath = rootDir.appendingPathComponent("owod.sock").path
        try FileManager.default.createDirectory(at: dataDir, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: homeDir, withIntermediateDirectories: true)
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

        let link = try OwodProductLink.assemble(
            options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
            socketPath: sockPath,
            vaultRoot: homeDir.appendingPathComponent("products/speak"),
            lkgConfigURL: homeDir.appendingPathComponent("products/speak/lkg.json"),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": homeDir.path]
        )
        defer { link.close() }

        let panelOpened = LockedList<String>()
        let panelClosed = LockedList<Bool>()
        let quitFired = LockedList<Bool>()
        link.dispatcher.onPanelOpen = { tab in panelOpened.append(tab?.rawValue ?? "default") }
        link.dispatcher.onPanelClose = { panelClosed.append(true) }
        link.onQuit = { quitFired.append(true) }

        let serveExited = LockedFlag()
        DispatchQueue.global().async {
            defer { serveExited.set(true) }
            link.run(modeLabel: "test-window")
        }

        let readyDeadline = Date().addingTimeInterval(5)
        while link.inboundSession == nil && Date() < readyDeadline {
            try await Task.sleep(nanoseconds: 25_000_000)
        }
        XCTAssertNotNil(link.inboundSession, "OwodProductLink did not register on isolated owod")

        let visible = LockedFlag()
        let errors = LockedList<String>()
        let surface = SpeakSurfaceController(
            actions: SpeakUIActions(stack: link),
            isStudioVisible: { visible.get() },
            onError: { action, err in errors.append("\(action):\(err)") }
        )

        surface.handleOpenStudio(tab: .settings)
        surface.waitForPendingActions()
        XCTAssertTrue(errors.snapshot().isEmpty, "panel_open failed: \(errors.snapshot())")
        XCTAssertEqual(panelOpened.snapshot(), ["settings"])

        visible.set(true)
        surface.handleToggleStudio()
        surface.waitForPendingActions()
        XCTAssertTrue(errors.snapshot().isEmpty, "panel_close failed: \(errors.snapshot())")
        XCTAssertEqual(panelClosed.snapshot().count, 1)

        surface.handleQuit()
        surface.waitForPendingActions()
        XCTAssertTrue(errors.snapshot().isEmpty, "quit failed: \(errors.snapshot())")

        let exitDeadline = Date().addingTimeInterval(5)
        while !serveExited.get() && Date() < exitDeadline {
            try await Task.sleep(nanoseconds: 25_000_000)
        }
        XCTAssertTrue(serveExited.get(), "OwodProductLink.run must exit cleanly after lifecycle.quit RPC")
        XCTAssertEqual(quitFired.snapshot().count, 1)
    }

    @MainActor
    func testDispatcherLifecycleQuitServiceCallAndRapidDoubleToggle() throws {
        let (dispatcher, _) = try makeDispatcher(connected: false)
        let quitCount = LockedList<Bool>()
        dispatcher.onQuitRequested = { quitCount.append(true) }

        // Direct service.call(action: "lifecycle.quit") must normalize cleanly instead of "speak.lifecycle.quit".
        let quitParams: [String: JSONValue] = [
            "service_id": .string("speak"),
            "action": .string("lifecycle.quit"),
            "arguments": .object([:]),
        ]
        let res = try dispatcher.dispatchRequest(
            method: "service.call",
            params: quitParams
        )
        XCTAssertEqual(res["quitting"]?.boolValue, true)
        XCTAssertEqual(quitCount.snapshot().count, 1)

        // Rapid double-toggle while window visibility hasn't flipped yet sends panel_open then panel_close.
        let calls = LockedList<String>()
        let (connectedDispatcher, _) = try makeDispatcher(connected: true)
        let actions = SpeakUIActions(dispatcher: connectedDispatcher) { req in
            calls.append(req.action)
            return ["open": .bool(req.action == "panel_open")]
        }
        let surface = SpeakSurfaceController(
            actions: actions,
            isStudioVisible: { false }
        )
        surface.handleToggleStudio()
        surface.handleToggleStudio()
        surface.waitForPendingActions()
        XCTAssertEqual(calls.snapshot(), ["panel_open", "panel_close"])
    }
}
