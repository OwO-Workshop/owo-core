import Darwin
import Foundation
import XCTest
@testable import OwoCtlSwift
@testable import OwoMacros

/// Acceptance checks for OwO-Workshop/owo-core#607.
final class MacroDaemonSessionArchitectureTests: XCTestCase {
    func testDeletedOrchestrationSymbolsAndDispatcherCallbackBag() throws {
        let coreDir = Self.packageRoot.appendingPathComponent("Sources/OwoMacros/Core", isDirectory: true)
        let daemonMain = Self.packageRoot.appendingPathComponent("Sources/OwoMacros/Daemon/main.swift")
        let dispatcher = try String(
            contentsOf: coreDir.appendingPathComponent("MacroDispatcher.swift"),
            encoding: .utf8
        )
        let runner = try String(
            contentsOf: coreDir.appendingPathComponent("MacroDaemonRunner.swift"),
            encoding: .utf8
        )
        let main = try String(contentsOf: daemonMain, encoding: .utf8)
        let sessionURL = coreDir.appendingPathComponent("MacroDaemonSession.swift")
        XCTAssertTrue(FileManager.default.fileExists(atPath: sessionURL.path), "MacroDaemonSession.swift must exist")

        XCTAssertFalse(runner.contains("class MacroDaemonRuntimeBridge"), "MacroDaemonRuntimeBridge must be deleted")
        XCTAssertFalse(main.contains("class MacrosWindowSession"), "MacrosWindowSession must be deleted")
        XCTAssertFalse(runner.contains("struct HotkeySourceBox"), "HotkeySourceBox must be deleted")
        XCTAssertFalse(runner.contains("class PendingPermissionsPublish"), "PendingPermissionsPublish must be deleted")
        XCTAssertFalse(runner.contains("class ReconnectWakeFlag"), "ReconnectWakeFlag must be deleted")
        XCTAssertFalse(main.contains("class OpenResult"), "OpenResult must be deleted")
        XCTAssertFalse(dispatcher.contains("MacroDaemonRunner.logDaemonError"), "dispatcher must not call upward into the runner")

        let forbiddenDispatcherProperties = [
            "var onPanelOpen:",
            "var onPanelOpenTab:",
            "var onPanelClose:",
            "var devicesProvider:",
            "var trustStatusProvider:",
            "var permissionsSnapshotProvider:",
            "var onRequestPermission:",
            "var onPermissionRequired:",
            "var onRelaunch:",
            "var onDeadlineChanged:",
            "var onBindingsChanged:",
        ]
        for symbol in forbiddenDispatcherProperties {
            XCTAssertFalse(dispatcher.contains(symbol), "MacroDispatcher must not keep post-init \(symbol)")
        }

        XCTAssertTrue(main.contains("MacroDaemonSession"), "headless and window modes must construct MacroDaemonSession")
        XCTAssertTrue(
            runner.contains("method == \"event.emit\" || method == themeChangedTopic || method == configChangedTopic")
                || sessionSourceContainsUnifiedRouter(),
            "theme/config notifications must share one router"
        )
        let session = try String(contentsOf: sessionURL, encoding: .utf8)
        let themeArms = session.components(separatedBy: "themeChangedTopic").count - 1
            + runner.components(separatedBy: "case .control(.notify(themeChangedTopic").count - 1
        XCTAssertLessThanOrEqual(
            session.components(separatedBy: "handleThemeChanged").count - 1
                + runner.components(separatedBy: "handleThemeChanged").count - 1,
            2,
            "duplicated themeChangedTopic switch arms must collapse; themeArms=\(themeArms)"
        )
    }

    func testLockFreeDispatchAndManualClockTimestamps() throws {
        let clock = ManualClock(initialMs: 4_000)
        clock.setUnixEpochMs(1_700_000_111_000)
        let sink = BlockingServiceCallSink()
        let binding = MacroBinding(
            id: "slow-call",
            key: "k1",
            gesture: .singleTap,
            action: .serviceCall(serviceId: "buddy", action: "minigame_start", arguments: [:])
        )
        let session = MacroDaemonSession(
            clock: clock,
            sink: sink,
            baseBindings: [binding]
        )

        let started = expectation(description: "blocking sink entered")
        sink.onEnter = { started.fulfill() }

        let fire = Thread {
            _ = try? session.dispatcher.triggerBinding(id: "slow-call")
        }
        fire.start()
        wait(for: [started], timeout: 2.0)

        let readDone = expectation(description: "concurrent dispatcher reads finished")
        Thread {
            _ = session.dispatcher.currentBindings()
            _ = session.dispatcher.nextDeadlineMs()
            _ = session.dispatcher.isPaused
            readDone.fulfill()
        }.start()
        wait(for: [readDone], timeout: 0.4)
        sink.release()
        fire.join()

        XCTAssertEqual(sink.logs.first?.tsMs, 1_700_000_111_000)
        clock.advance(ms: 25)
        XCTAssertEqual(session.clock.nowMs(), 4_025)
    }

    func testConcurrentPartialUpsertKeepsBothFields() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("owo-607-upsert-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        addTeardownBlock { try? FileManager.default.removeItem(at: root) }

        let vault = MacroVault(directoryURL: root)
        let original = MacroBinding(
            id: "b1",
            name: "Original",
            enabled: true,
            key: "k1",
            gesture: .singleTap,
            action: .observeOnly(label: "observe")
        )
        try vault.saveBindings([original])

        let dispatcher = MacroDispatcher(
            clock: ManualClock(),
            baseBindings: [original],
            sink: StandaloneControlPlaneSink(),
            vault: vault
        )
        let barrier = DispatchSemaphore(value: 0)
        let entered = DispatchSemaphore(value: 0)
        dispatcher.mutationBarrierForTests = {
            entered.signal()
            barrier.wait()
        }

        let firstDone = expectation(description: "rename upsert finished")
        let secondDone = expectation(description: "disable upsert finished")
        Thread {
            _ = try? dispatcher.handleServiceCall(
                action: "upsert",
                arguments: ["id": .string("b1"), "name": .string("Renamed")]
            )
            firstDone.fulfill()
        }.start()
        XCTAssertEqual(entered.wait(timeout: .now() + 2), .success)
        Thread {
            _ = try? dispatcher.handleServiceCall(
                action: "upsert",
                arguments: ["id": .string("b1"), "enabled": .bool(false)]
            )
            secondDone.fulfill()
        }.start()
        barrier.signal()
        barrier.signal()
        wait(for: [firstDone, secondDone], timeout: 3.0)

        let persisted = try XCTUnwrap(try vault.loadBindings()?.first { $0.id == "b1" })
        XCTAssertEqual(persisted.name, "Renamed")
        XCTAssertEqual(persisted.enabled, false)
    }

    func testShellTimeoutDoesNotStallRepostAndLoadBindingsIsReadOnlyAndDoctorFailsClosed() throws {
        let executor = SystemMacroActionExecutor(shellTimeoutMs: 200)
        let shellDone = expectation(description: "hung shell finished or timed out")
        executor.executeShellCommand(command: "/bin/sleep", args: ["30"], cwd: nil) { _ in
            shellDone.fulfill()
        }
        let repostDone = expectation(description: "repost ran without waiting on shell")
        let started = Date()
        executor.repostKeystroke(key: "a", modifiers: []) { _ in
            repostDone.fulfill()
        }
        wait(for: [repostDone], timeout: 1.0)
        XCTAssertLessThan(Date().timeIntervalSince(started), 1.0)
        wait(for: [shellDone], timeout: 2.0)
        XCTAssertGreaterThanOrEqual(executor.shellTimeoutCount, 1)

        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("owo-607-vault-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        addTeardownBlock { try? FileManager.default.removeItem(at: root) }
        let vault = MacroVault(directoryURL: root)
        let legacy = MacroBinding(
            id: "global_cmd_o_compare_wispr",
            name: "Compare",
            trigger: KeybindTrigger(scope: .global, key: "o", modifiers: ["cmd"], gesture: .doubleTap),
            action: .observeOnly(label: "compare")
        )
        let encoder = JSONEncoder()
        try encoder.encode(MacroVaultDocument(schemaVersion: 2, bindings: [legacy])).write(to: vault.macrosFileURL)
        XCTAssertEqual(Darwin.chmod(vault.macrosFileURL.path, 0o600), 0)
        let before = try Data(contentsOf: vault.macrosFileURL)
        let beforeAttrs = try FileManager.default.attributesOfItem(atPath: vault.macrosFileURL.path)
        let loaded = try XCTUnwrap(try vault.loadBindings())
        XCTAssertEqual(loaded, [legacy])
        let after = try Data(contentsOf: vault.macrosFileURL)
        let afterAttrs = try FileManager.default.attributesOfItem(atPath: vault.macrosFileURL.path)
        XCTAssertEqual(before, after)
        XCTAssertEqual(beforeAttrs[.modificationDate] as? Date, afterAttrs[.modificationDate] as? Date)

        let report = MacroDaemonRunner.doctorReport(
            socketPath: "/tmp/owo-607-missing-\(UUID().uuidString).sock",
            verifySocket: { _ in false }
        )
        XCTAssertEqual(report["ok"], .bool(false))
        XCTAssertEqual(MacroDaemonRunner.doctorExitCode(report: report), 1)

        let session = MacroDaemonSession(
            clock: ManualClock(initialMs: 1_000),
            sink: InMemoryMacroSessionTransport()
        )
        session.recordInputQueueDrop()
        session.recordSecurityHalted(true)
        let status = try session.handleServiceCall(action: "status", arguments: [:])
        XCTAssertEqual(status["input_queue_drops"], .int(1))
        XCTAssertEqual(status["security_halted"], .bool(true))
        XCTAssertEqual(status["action_timeouts"], .int(0))
        XCTAssertEqual(status["action_failures"], .int(0))
    }

    private func sessionSourceContainsUnifiedRouter() -> Bool {
        let url = Self.packageRoot.appendingPathComponent("Sources/OwoMacros/Core/MacroDaemonSession.swift")
        guard let session = try? String(contentsOf: url, encoding: .utf8) else { return false }
        return session.contains("handleNormalizedNotification")
    }

    private static var packageRoot: URL {
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
    }
}

private final class BlockingServiceCallSink: ControlPlaneSink, @unchecked Sendable {
    let clientId: String? = "cli_block"
    private let entered = DispatchSemaphore(value: 0)
    private let releaseGate = DispatchSemaphore(value: 0)
    var onEnter: (() -> Void)?
    private(set) var logs: [LogEmitParams] = []
    private let lock = NSLock()

    func emitObservationLog(_ params: LogEmitParams) throws {
        lock.lock()
        logs.append(params)
        lock.unlock()
    }

    func invokeServiceCall(_ params: ServiceCallParams) throws -> [String: JSONValue] {
        onEnter?()
        entered.signal()
        releaseGate.wait()
        return ["ok": .bool(true)]
    }

    func release() {
        releaseGate.signal()
    }
}

private extension Thread {
    func join() {
        while isExecuting {
            Thread.sleep(forTimeInterval: 0.01)
        }
    }
}
