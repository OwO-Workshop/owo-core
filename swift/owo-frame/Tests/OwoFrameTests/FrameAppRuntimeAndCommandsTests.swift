import Foundation
import OwoCtlSwift
import OwoFrameCore
import XCTest
@testable import owo_frame

/// Comprehensive Tier 1, Tier 2, and Tier 5 acceptance tests for #619:
/// - Single-owner `FrameCommandRegistry` typed `Codable` decoder & schema matrix (all 15 commands)
/// - `frame.window_list` Accessibility TCC & drain gating
/// - `FrameAppRuntime` Quit routing via `owod`, non-fallback on reject/timeout, and standalone Quit
/// - Structured error surfacing (`FrameRuntimeErrorEvent` + `log.emit` + `statusPayload` telemetry)
/// - `FrameAppRuntime` in-flight drain, hotkey unregistration, `request_permission` drain gating, and rollback
final class FrameAppRuntimeAndCommandsTests: XCTestCase {
    // MARK: - AC #3: frame.window_list TCC & drain gating

    func testWindowListFailsClosedOnDeniedAccessibilityAndDraining() throws {
        let permBackend = MockPermissionBackend(accessibilityTrusted: false)
        let windowBackend = MockWindowBackend()
        let controller = FrameController(
            windowBackend: windowBackend,
            permissions: PermissionCoordinator(backend: permBackend, guiCapable: true)
        )

        XCTAssertThrowsError(try controller.handleServiceCall(action: "window_list", arguments: [:])) { err in
            XCTAssertEqual(err as? FrameError, .accessibilityPermissionDenied)
            XCTAssertEqual((err as? FrameError)?.errorCode, .forbidden)
        }
        XCTAssertEqual(windowBackend.windowsCallCount, 0)

        permBackend.accessibilityTrusted = true
        let listed = try controller.handleServiceCall(action: "window_list", arguments: [:])
        XCTAssertEqual(listed["windows"]?.arrayValue?.count, 1)
        XCTAssertEqual(windowBackend.windowsCallCount, 1)

        _ = try controller.handleCommand(name: "update.drain", arguments: [:])
        XCTAssertThrowsError(try controller.handleServiceCall(action: "window_list", arguments: [:])) { err in
            XCTAssertEqual(err as? FrameError, .serviceDraining)
            XCTAssertEqual((err as? FrameError)?.errorCode, .unavailable)
        }
        XCTAssertEqual(windowBackend.windowsCallCount, 1)
    }

    // MARK: - AC #3: Schema/handler alignment (window_focus + status + all 15 commands matrix)

    func testManifestSchemasMatchWindowFocusAndStatusContracts() throws {
        let manifest = FrameController.abilityManifest()
        try manifest.validate()
        XCTAssertEqual(manifest.commands.count, 15)
        XCTAssertEqual(FrameCommandRegistry.all.count, 15)

        let focusSpec = try XCTUnwrap(manifest.commands.first { $0.name == "frame.window_focus" })
        let anyOf = try XCTUnwrap(focusSpec.inputSchema["anyOf"]?.arrayValue)
        XCTAssertEqual(anyOf.count, 2)

        let statusSpec = try XCTUnwrap(manifest.commands.first { $0.name == "frame.status" })
        XCTAssertEqual(statusSpec.outputSchema["additionalProperties"], .bool(false))
        let statusProps = try XCTUnwrap(statusSpec.outputSchema["properties"]?.objectValue)
        XCTAssertNotNil(statusProps["last_snap_zone"])
        XCTAssertNotNil(statusProps["in_flight_operations"])
        XCTAssertNotNil(statusProps["error_count"])
        XCTAssertNotNil(statusProps["last_command_latency_us"])
        XCTAssertNotNil(statusProps["last_error"])
        XCTAssertNotNil(statusProps["last_error_op_id"])

        let controller = FrameController(
            windowBackend: MockWindowBackend(),
            permissions: PermissionCoordinator(backend: MockPermissionBackend(accessibilityTrusted: true))
        )
        _ = try controller.handleServiceCall(action: "snap", arguments: ["zone": .string("left")])
        controller.recordOperationError(
            opId: "frame-op-1",
            action: "snap",
            error: FrameError.axTimeout("sim"),
            incrementCount: true
        )

        let payload = controller.statusPayload()
        for key in payload.keys {
            XCTAssertNotNil(statusProps[key], "statusPayload() key '\(key)' missing from frame.status outputSchema")
        }
        try controller.statusStatePublish().validate()
    }

    func testAllFifteenCommandsStrictCodableDecoderMatrix() throws {
        let tmpDir = URL(fileURLWithPath: "/tmp", isDirectory: true)
            .appendingPathComponent("owo-frame-619-matrix-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        func makeFreshController() -> (FrameController, MockWindowBackend, MockCaptureBackend, MockInputBackend) {
            let wb = MockWindowBackend()
            let cb = MockCaptureBackend(windowBackend: wb)
            let ib = MockInputBackend()
            let ctrl = FrameController(
                windowBackend: wb,
                captureBackend: cb,
                inputBackend: ib,
                captureDirectory: tmpDir,
                agentInputEnabled: true,
                permissions: PermissionCoordinator(
                    backend: MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true),
                    guiCapable: true
                )
            )
            return (ctrl, wb, cb, ib)
        }

        // Valid payload and invalid payloads (unknown key, missing required, out-of-range, wrong type)
        // for EVERY ONE of the 15 commands in FrameController.abilityManifest().
        let matrix: [(command: String, valid: [String: JSONValue], invalids: [[String: JSONValue]])] = [
            ("frame.status", [:], [["unexpected": .bool(true)]]),
            ("frame.screen_list", [:], [["extra": .int(1)]]),
            ("frame.window_list", ["screen_id": .int(1), "app": .string("Ghostty"), "on_screen_only": .bool(true)], [
                ["unknown": .int(1)],
                ["screen_id": .int(-1)],
                ["app": .string("")],
                ["on_screen_only": .string("yes")],
            ]),
            ("frame.snap", ["zone": .string("left")], [
                [:],
                ["zone": .string("center")],
                ["zone": .string("left"), "window_id": .int(0)],
                ["zone": .string("left"), "screen_id": .int(0)],
                ["zone": .string("left"), "bogus": .int(1)],
            ]),
            ("frame.window_set_bounds", ["x": .double(0), "y": .double(40), "width": .double(800), "height": .double(600)], [
                ["x": .double(0), "y": .double(40), "width": .double(800)],
                ["x": .double(0), "y": .double(40), "width": .double(0), "height": .double(600)],
                ["x": .double(0), "y": .double(40), "width": .double(800), "height": .double(-5)],
                ["x": .double(0), "y": .double(40), "width": .double(800), "height": .double(600), "window_id": .int(0)],
                ["x": .double(0), "y": .double(40), "width": .double(800), "height": .double(600), "extra": .bool(false)],
            ]),
            ("frame.screenshot", ["target": .string("screen"), "max_dim": .int(640)], [
                ["target": .string("unknown")],
                ["target": .string("screen"), "window_id": .int(101)],
                ["target": .string("region")],
                ["target": .string("region"), "rect": .object(["x": .double(0), "y": .double(0), "width": .double(100), "height": .double(100), "extra": .int(1)])],
                ["max_dim": .int(0)],
                ["unexpected": .string("x")],
            ]),
            ("frame.window_focus", ["window_id": .uint(101)], [
                [:],
                ["window_id": .int(0)],
                ["app": .string("")],
                ["window_id": .uint(101), "extra": .bool(true)],
            ]),
            ("frame.click", ["x": .double(100), "y": .double(120), "button": .string("left"), "clicks": .int(2), "modifiers": .array([.string("shift")]), "restore_cursor": .bool(true)], [
                ["x": .double(100)],
                ["x": .double(.nan), "y": .double(10)],
                ["x": .double(100), "y": .double(120), "clicks": .int(0)],
                ["x": .double(100), "y": .double(120), "clicks": .int(4)],
                ["x": .double(100), "y": .double(120), "button": .string("back")],
                ["x": .double(100), "y": .double(120), "extra": .int(1)],
            ]),
            ("frame.scroll", ["x": .double(100), "y": .double(120), "dx": .int(5), "dy": .int(-10)], [
                ["y": .double(120)],
                ["x": .double(.infinity), "y": .double(120)],
                ["x": .double(100), "y": .double(120), "dx": .string("bad")],
                ["x": .double(100), "y": .double(120), "extra": .bool(true)],
            ]),
            ("frame.set_agent_input", ["enabled": .bool(false)], [
                [:],
                ["enabled": .int(1)],
                ["enabled": .bool(true), "extra": .int(2)],
            ]),
            ("frame.request_permission", ["permission": .string("accessibility"), "mode": .string("recheck")], [
                [:],
                ["permission": .string("microphone")],
                ["permission": .string("accessibility"), "mode": .string("force")],
                ["permission": .string("accessibility"), "extra": .bool(true)],
            ]),
            ("lifecycle.quit", [:], [["extra": .bool(true)]]),
            ("lifecycle.close_windows", [:], [["extra": .bool(true)]]),
            ("update.prepare", [:], [["extra": .bool(true)]]),
            ("update.drain", ["rollback": .bool(false)], [
                ["rollback": .string("true")],
                ["extra": .int(1)],
            ]),
        ]

        let manifestNames = Set(FrameController.abilityManifest().commands.map(\.name))
        let testedNames = Set(matrix.map(\.command))
        XCTAssertEqual(testedNames, manifestNames, "Matrix must cover every command in abilityManifest()")

        for entry in matrix {
            let (ctrl, wb, cb, ib) = makeFreshController()
            for invalid in entry.invalids {
                XCTAssertThrowsError(
                    try ctrl.handleCommand(name: entry.command, arguments: invalid),
                    "Expected \(entry.command) to reject invalid payload \(invalid)"
                ) { err in
                    guard case FrameError.invalidArguments = err else {
                        XCTFail("Expected FrameError.invalidArguments for \(entry.command) with \(invalid), got \(err)")
                        return
                    }
                }
            }
            XCTAssertEqual(wb.mutationCount, 0, "Invalid payloads for \(entry.command) must cause 0 window mutations")
            XCTAssertEqual(wb.focusCount, 0, "Invalid payloads for \(entry.command) must cause 0 focus changes")
            XCTAssertEqual(cb.captureCount, 0, "Invalid payloads for \(entry.command) must cause 0 captures")
            XCTAssertEqual(ib.totalEffectCount, 0, "Invalid payloads for \(entry.command) must cause 0 input effects")

            XCTAssertNoThrow(
                try ctrl.handleCommand(name: entry.command, arguments: entry.valid),
                "Expected valid payload for \(entry.command) to succeed"
            )
        }
    }

    // MARK: - AC #4: update.prepare, frame.request_permission drain gate & rollback

    func testUpdatePrepareDrainRequestPermissionAndRollbackLifecycle() throws {
        let tmpDir = URL(fileURLWithPath: "/tmp", isDirectory: true)
            .appendingPathComponent("owo-frame-619-drain-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let permBackend = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true)
        let windowBackend = MockWindowBackend()
        let captureBackend = MockCaptureBackend(windowBackend: windowBackend)
        captureBackend.armCaptureGate()

        let entered = DispatchSemaphore(value: 0)
        captureBackend.setOnCaptureEntered { entered.signal() }

        let controller = FrameController(
            windowBackend: windowBackend,
            captureBackend: captureBackend,
            captureDirectory: tmpDir,
            captureTimeoutMs: 2_000,
            permissions: PermissionCoordinator(backend: permBackend, guiCapable: true)
        )

        let idlePrepare = try controller.handleCommand(name: "update.prepare", arguments: [:])
        XCTAssertEqual(idlePrepare["ready"], .bool(true))
        XCTAssertEqual(idlePrepare["in_flight_operations"], .int(0))

        let shotDone = expectation(description: "in-flight screenshot finishes")
        DispatchQueue.global(qos: .userInitiated).async {
            _ = try? controller.handleServiceCall(action: "screenshot", arguments: [:])
            shotDone.fulfill()
        }
        XCTAssertEqual(entered.wait(timeout: .now() + 2.0), .success)

        let busyPrepare = try controller.handleCommand(name: "update.prepare", arguments: [:])
        XCTAssertEqual(busyPrepare["ready"], .bool(false))
        XCTAssertEqual(busyPrepare["in_flight_operations"], .int(1))

        let drainDone = expectation(description: "update.drain finishes")
        DispatchQueue.global(qos: .userInitiated).async {
            _ = try? controller.handleCommand(name: "update.drain", arguments: [:])
            drainDone.fulfill()
        }

        let deadline = Date().addingTimeInterval(1.0)
        while !controller.isDraining && Date() < deadline {
            usleep(5_000)
        }
        XCTAssertTrue(controller.isDraining)

        XCTAssertThrowsError(try controller.handleServiceCall(
            action: "request_permission",
            arguments: ["permission": .string("accessibility"), "mode": .string("recheck")]
        )) { err in
            XCTAssertEqual(err as? FrameError, .serviceDraining)
            XCTAssertEqual((err as? FrameError)?.errorCode, .unavailable)
        }

        captureBackend.releaseCaptureGate()
        wait(for: [shotDone, drainDone], timeout: 3.0)

        let drainedPrepare = try controller.handleCommand(name: "update.prepare", arguments: [:])
        XCTAssertEqual(drainedPrepare["ready"], .bool(false))
        XCTAssertEqual(drainedPrepare["draining"], .bool(true))

        let rollbackReply = try controller.handleCommand(
            name: "update.drain",
            arguments: ["rollback": .bool(true)]
        )
        XCTAssertEqual(rollbackReply["drained"], .bool(false))
        XCTAssertFalse(controller.isDraining)

        let resumedPrepare = try controller.handleCommand(name: "update.prepare", arguments: [:])
        XCTAssertEqual(resumedPrepare["ready"], .bool(true))
        XCTAssertNoThrow(try controller.handleServiceCall(action: "snap", arguments: ["zone": .string("left")]))
        XCTAssertEqual(windowBackend.mutationCount, 1)

        // Once lifecycle.quit commits, rollback MUST fail closed with serviceDraining.
        _ = try controller.handleCommand(name: "lifecycle.quit", arguments: [:])
        XCTAssertThrowsError(try controller.rollbackDrain()) { err in
            XCTAssertEqual(err as? FrameError, .serviceDraining)
        }
    }

    func testServiceCallQuitRoutesToLifecycleQuit() throws {
        let controller = FrameController(
            windowBackend: MockWindowBackend(),
            permissions: PermissionCoordinator(backend: MockPermissionBackend(accessibilityTrusted: true))
        )
        let quitFlag = DispatchSemaphore(value: 0)
        controller.setQuitHandler { quitFlag.signal() }

        let reply = try controller.handleServiceCall(action: "quit", arguments: [:])
        XCTAssertEqual(reply["quitting"], .bool(true))
        XCTAssertTrue(controller.isDraining)
        XCTAssertEqual(quitFlag.wait(timeout: .now() + 1.0), .success)
    }

    // MARK: - AC #1: Real FrameAppRuntime Quit & Request Permission Parity + Non-Fallback on Fault

    @MainActor
    func testFrameAppRuntimeQuitTraversesOwodAndDoesNotFallbackOnRejectionOrTimeout() throws {
        // Part A: Connected rejection & timeout cause 0 local termination, then accepted Quit terminates once.
        let hub = try MockOwodHub()
        hub.start()
        defer { hub.stop() }

        let permBackend = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: false)
        let windowBackend = MockWindowBackend()
        let clock = ManualFrameClock(initialMs: 1_000, initialUnixMs: 1_760_000_000_000)
        let permissions = PermissionCoordinator(backend: permBackend, clock: clock, guiCapable: true)
        let controller = FrameController(windowBackend: windowBackend, permissions: permissions, clock: clock)
        let router = FrameActionRouter(
            controller: controller,
            isConnectedToOwod: false,
            controlCaller: { call in
                try callFrameControl(call, socketPath: hub.socketPath, timeoutMs: 180)
            }
        )
        let hotkeySource = MockHotkeySource()
        let statusUI = FrameStatusItemController(installStatusItem: false, accessibilityTrusted: true)
        let errorsBox = TestAtomicBox<[FrameRuntimeErrorEvent]>([])
        let terminateCount = TestAtomicBox<Int>(0)
        let terminated = expectation(description: "runtime terminated after connected quit")

        let runtime = FrameAppRuntime(
            controller: controller,
            router: router,
            hotkeySource: hotkeySource,
            statusController: statusUI,
            socketPath: hub.socketPath,
            standaloneFallback: false,
            errorSink: { event in
                errorsBox.mutate { $0.append(event) }
            },
            onTerminate: {
                terminateCount.mutate { $0 += 1 }
                terminated.fulfill()
            }
        )
        runtime.start(startDaemon: true, pollIntervalMs: 10)
        defer { runtime.stop() }

        XCTAssertTrue(hub.waitForProductRegistration(timeoutSec: 3.0))
        let connectDeadline = Date().addingTimeInterval(2.0)
        while !router.isConnectedToOwod && Date() < connectDeadline {
            usleep(5_000)
        }
        XCTAssertTrue(router.isConnectedToOwod)
        XCTAssertTrue(hotkeySource.isRegistered)

        // 1. Trigger Grant Accessibility through Menu Bar -> traverses owod once.
        statusUI.triggerGrantAccessibility()
        runtime.waitForPendingDispatches()
        XCTAssertEqual(hub.forwardedClientCalls.last?.call.action, "request_permission")
        XCTAssertTrue(errorsBox.get().isEmpty)

        // 2. Reject connected Menu Bar Quit -> 0 termination, 0 drain, hotkeys stay registered, error surfaced.
        hub.setRejectNextClientError(ErrorObject(code: .policyDenied, message: "quit denied"))
        statusUI.triggerQuit()
        runtime.waitForPendingDispatches()
        XCTAssertEqual(terminateCount.get(), 0, "Rejected connected Quit must not terminate locally")
        XCTAssertFalse(controller.isDraining)
        XCTAssertTrue(hotkeySource.isRegistered)
        XCTAssertEqual(errorsBox.get().count, 1)
        XCTAssertEqual(errorsBox.get().last?.action, "lifecycle.quit")
        XCTAssertEqual(errorsBox.get().last?.errorCode, ErrorCode.policyDenied.rawValue)

        // 3. Timed-out connected Menu Bar Quit -> 0 termination, 0 drain, hotkeys stay registered, error surfaced.
        hub.setDropNextClientCallWithoutReply(true)
        statusUI.triggerQuit()
        runtime.waitForPendingDispatches()
        XCTAssertEqual(terminateCount.get(), 0, "Timed-out connected Quit must not fall back locally")
        XCTAssertFalse(controller.isDraining)
        XCTAssertTrue(hotkeySource.isRegistered)
        XCTAssertEqual(errorsBox.get().count, 2)
        XCTAssertEqual(errorsBox.get().last?.action, "lifecycle.quit")

        // 4. Allowed connected Menu Bar Quit -> traverses owod as service.call(action: "quit"), unregisters hotkeys, terminates once.
        let callsBeforeQuit = hub.forwardedClientCalls.count
        statusUI.triggerQuit()
        runtime.waitForPendingDispatches()
        wait(for: [terminated], timeout: 3.0)

        XCTAssertEqual(hub.forwardedClientCalls.count, callsBeforeQuit + 1)
        XCTAssertEqual(hub.forwardedClientCalls.last?.call.serviceId, "frame")
        XCTAssertEqual(hub.forwardedClientCalls.last?.call.action, "quit")
        XCTAssertTrue(controller.isDraining)
        XCTAssertTrue(controller.isQuitting)
        XCTAssertFalse(hotkeySource.isRegistered)
        XCTAssertEqual(terminateCount.get(), 1)
        XCTAssertEqual(errorsBox.get().count, 2, "Successful connected Quit must record 0 new errors")
    }

    @MainActor
    func testFrameAppRuntimeStandaloneQuitTerminatesLocallyWithoutOwod() {
        let controller = FrameController(
            windowBackend: MockWindowBackend(),
            permissions: PermissionCoordinator(backend: MockPermissionBackend(accessibilityTrusted: true), guiCapable: true)
        )
        let router = FrameActionRouter(controller: controller, isConnectedToOwod: false)
        let hotkeySource = MockHotkeySource()
        let statusUI = FrameStatusItemController(installStatusItem: false, accessibilityTrusted: true)
        let terminateCount = TestAtomicBox<Int>(0)
        let terminated = expectation(description: "standalone runtime terminated")

        let runtime = FrameAppRuntime(
            controller: controller,
            router: router,
            hotkeySource: hotkeySource,
            statusController: statusUI,
            socketPath: nil,
            errorSink: { _ in XCTFail("Unexpected error during standalone quit") },
            onTerminate: {
                terminateCount.mutate { $0 += 1 }
                terminated.fulfill()
            }
        )
        runtime.start(startDaemon: false)
        XCTAssertTrue(hotkeySource.isRegistered)

        statusUI.triggerQuit()
        runtime.waitForPendingDispatches()
        wait(for: [terminated], timeout: 2.0)

        XCTAssertTrue(controller.isDraining)
        XCTAssertFalse(hotkeySource.isRegistered)
        XCTAssertEqual(terminateCount.get(), 1)
    }

    // MARK: - AC #2: Zero Silent Error Swallowing (opId + statusPayload telemetry + log.emit)

    @MainActor
    func testFrameAppRuntimeSurfacesDispatchErrorsViaSinkTelemetryAndOwodLogEmit() throws {
        let hub = try MockOwodHub()
        hub.start()
        defer { hub.stop() }

        let permBackend = MockPermissionBackend(accessibilityTrusted: false)
        let windowBackend = MockWindowBackend()
        let clock = ManualFrameClock(initialMs: 1_000, initialUnixMs: 1_760_123_456_789)
        let permissions = PermissionCoordinator(backend: permBackend, clock: clock, guiCapable: true)
        let controller = FrameController(windowBackend: windowBackend, permissions: permissions, clock: clock)
        let router = FrameActionRouter(controller: controller, isConnectedToOwod: false, socketPath: hub.socketPath)
        let hotkeySource = MockHotkeySource()
        let statusUI = FrameStatusItemController(installStatusItem: false, accessibilityTrusted: false)
        let errorsBox = TestAtomicBox<[FrameRuntimeErrorEvent]>([])

        let runtime = FrameAppRuntime(
            controller: controller,
            router: router,
            hotkeySource: hotkeySource,
            statusController: statusUI,
            socketPath: hub.socketPath,
            standaloneFallback: false,
            errorSink: { event in
                errorsBox.mutate { $0.append(event) }
            },
            onTerminate: {}
        )
        runtime.start(startDaemon: true, pollIntervalMs: 10)
        defer { runtime.stop() }

        XCTAssertTrue(hub.waitForProductRegistration(timeoutSec: 3.0))
        let connectDeadline = Date().addingTimeInterval(2.0)
        while !router.isConnectedToOwod && Date() < connectDeadline {
            usleep(5_000)
        }
        XCTAssertTrue(router.isConnectedToOwod)

        // 1. Menu Bar snap with missing Accessibility -> 1 error event, error_count == 1, 0 window mutations.
        statusUI.triggerSnap(.left)
        runtime.waitForPendingDispatches()
        XCTAssertEqual(windowBackend.mutationCount, 0)
        XCTAssertEqual(controller.errorCount, 1)
        let firstErr = try XCTUnwrap(errorsBox.get().first)
        XCTAssertEqual(firstErr.surface, "menu_bar")
        XCTAssertEqual(firstErr.action, "snap")
        XCTAssertEqual(firstErr.errorCode, ErrorCode.forbidden.rawValue)
        XCTAssertEqual(controller.lastErrorOpId, firstErr.opId)

        // 2. Menu Bar set_agent_input rejected by owod policy -> 2nd error event with distinct opId, agentInput unchanged.
        hub.setRejectNextClientError(ErrorObject(code: .policyDenied, message: "approval required"))
        statusUI.triggerToggleAgentInput()
        runtime.waitForPendingDispatches()
        runtime.syncStatusUI()
        XCTAssertFalse(controller.agentInputEnabled)
        XCTAssertFalse(statusUI.currentPresentation.agentInputEnabled)
        XCTAssertEqual(controller.errorCount, 2)
        let secondErr = try XCTUnwrap(errorsBox.get().last)
        XCTAssertEqual(secondErr.surface, "menu_bar")
        XCTAssertEqual(secondErr.action, "set_agent_input")
        XCTAssertEqual(secondErr.errorCode, ErrorCode.policyDenied.rawValue)
        XCTAssertNotEqual(secondErr.opId, firstErr.opId)

        // 3. Hotkey snap rejected by owod policy -> 3rd error event with surface == "hotkey".
        hub.setRejectNextClientError(ErrorObject(code: .policyDenied, message: "hotkey blocked"))
        hotkeySource.fire(.right)
        runtime.waitForPendingDispatches()
        XCTAssertEqual(controller.errorCount, 3)
        let thirdErr = try XCTUnwrap(errorsBox.get().last)
        XCTAssertEqual(thirdErr.surface, "hotkey")
        XCTAssertEqual(thirdErr.action, "snap")

        // Verify frame.status telemetry includes exact error_count and last_error_op_id.
        let status = controller.statusPayload()
        XCTAssertEqual(status["error_count"], .uint(3))
        XCTAssertEqual(status["last_error_op_id"], .string(thirdErr.opId))
        XCTAssertNotNil(status["last_error"]?.stringValue)

        // Verify OwoCtlClient.emitLog actually delivered structured error logs over AF_UNIX to MockOwodHub.
        XCTAssertTrue(hub.waitForEmittedLogs(count: 3, timeoutSec: 2.0), "Expected 3 log.emit frames on hub")
        let logOpIds = hub.emittedLogs.compactMap(\.opId)
        XCTAssertTrue(logOpIds.contains(firstErr.opId))
        XCTAssertTrue(logOpIds.contains(secondErr.opId))
        XCTAssertTrue(logOpIds.contains(thirdErr.opId))
    }

    // MARK: - AC #4: Real FrameAppRuntime In-Flight Drain, Hotkey Unregistration & Rollback Return-Trip

    @MainActor
    func testFrameAppRuntimeInFlightDrainUnregistersHotkeysAndRollbackRestoresThem() throws {
        let hub = try MockOwodHub()
        hub.start()
        defer { hub.stop() }

        let tmpDir = URL(fileURLWithPath: "/tmp", isDirectory: true)
            .appendingPathComponent("owo-frame-619-rt-drain-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let permBackend = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true)
        let windowBackend = MockWindowBackend()
        let captureBackend = MockCaptureBackend(windowBackend: windowBackend)
        captureBackend.armCaptureGate()

        let captureEntered = DispatchSemaphore(value: 0)
        captureBackend.setOnCaptureEntered { captureEntered.signal() }

        let controller = FrameController(
            windowBackend: windowBackend,
            captureBackend: captureBackend,
            captureDirectory: tmpDir,
            captureTimeoutMs: 2_000,
            permissions: PermissionCoordinator(backend: permBackend, guiCapable: true)
        )
        let router = FrameActionRouter(controller: controller, isConnectedToOwod: false, socketPath: hub.socketPath)
        let hotkeySource = MockHotkeySource()
        let statusUI = FrameStatusItemController(installStatusItem: false, accessibilityTrusted: true)

        let runtime = FrameAppRuntime(
            controller: controller,
            router: router,
            hotkeySource: hotkeySource,
            statusController: statusUI,
            socketPath: hub.socketPath,
            standaloneFallback: false,
            errorSink: { _ in },
            onTerminate: {}
        )
        runtime.start(startDaemon: true, pollIntervalMs: 10)
        defer { runtime.stop() }

        XCTAssertTrue(hub.waitForProductRegistration(timeoutSec: 3.0))
        let connectDeadline = Date().addingTimeInterval(2.0)
        while !router.isConnectedToOwod && Date() < connectDeadline {
            usleep(5_000)
        }
        XCTAssertTrue(hotkeySource.isRegistered)
        XCTAssertTrue(controller.hotkeysRegistered)

        // Start a blocked in-flight frame.screenshot.
        let shotFinished = expectation(description: "in-flight screenshot completes")
        let shotErrBox = TestAtomicBox<Error?>(nil)
        DispatchQueue.global(qos: .userInitiated).async {
            do {
                _ = try controller.handleServiceCall(action: "screenshot", arguments: [:])
            } catch {
                shotErrBox.set(error)
            }
            shotFinished.fulfill()
        }
        XCTAssertEqual(captureEntered.wait(timeout: .now() + 2.0), .success)

        // 1. update.prepare reports ready == false while screenshot is in flight.
        let prepBusy = try hub.sendDirectProductRequest(method: "update.prepare")
        guard case .resOk(_, let prepBusyObj) = prepBusy else {
            return XCTFail("Expected resOk for update.prepare")
        }
        XCTAssertEqual(prepBusyObj["ready"], .bool(false))
        XCTAssertEqual(prepBusyObj["in_flight_operations"], .int(1))

        // 2. Issue update.drain over owod while capture is still blocked.
        let drainFinished = expectation(description: "update.drain completes after capture releases")
        let drainReplyBox = TestAtomicBox<WireEnvelope?>(nil)
        DispatchQueue.global(qos: .userInitiated).async {
            let reply = try? hub.sendDirectProductRequest(method: "update.drain")
            drainReplyBox.set(reply)
            drainFinished.fulfill()
        }

        let drainStartDeadline = Date().addingTimeInterval(1.0)
        while !controller.isDraining && Date() < drainStartDeadline {
            usleep(5_000)
        }
        XCTAssertTrue(controller.isDraining)
        // Hotkeys must be unregistered immediately on drain!
        XCTAssertFalse(hotkeySource.isRegistered, "update.drain must unregister global hotkeys")
        XCTAssertFalse(controller.hotkeysRegistered)
        // Drain must still be waiting for the in-flight capture!
        XCTAssertNil(drainReplyBox.get())

        // Concurrent snap & request_permission fail closed with serviceDraining.
        XCTAssertThrowsError(try controller.handleServiceCall(action: "snap", arguments: ["zone": .string("left")])) { err in
            XCTAssertEqual(err as? FrameError, .serviceDraining)
        }
        XCTAssertThrowsError(try controller.handleServiceCall(
            action: "request_permission",
            arguments: ["permission": .string("accessibility"), "mode": .string("recheck")]
        )) { err in
            XCTAssertEqual(err as? FrameError, .serviceDraining)
        }
        XCTAssertEqual(windowBackend.mutationCount, 0)

        // 3. Complete in-flight capture -> update.drain reports drained: true.
        captureBackend.releaseCaptureGate()
        wait(for: [shotFinished, drainFinished], timeout: 3.0)
        XCTAssertNil(shotErrBox.get())
        guard case .resOk(_, let drainObj) = drainReplyBox.get() else {
            return XCTFail("Expected resOk for update.drain, got \(String(describing: drainReplyBox.get()))")
        }
        XCTAssertEqual(drainObj["drained"], .bool(true))
        XCTAssertFalse(hotkeySource.isRegistered)

        // 4. Rollback / un-drain over owod -> restores hotkeys and command acceptance cleanly!
        let rollbackResp = try hub.sendDirectProductRequest(
            method: "update.drain",
            params: ["rollback": .bool(true)]
        )
        guard case .resOk(_, let rollbackObj) = rollbackResp else {
            return XCTFail("Expected resOk for update.drain rollback")
        }
        XCTAssertEqual(rollbackObj["drained"], .bool(false))
        XCTAssertFalse(controller.isDraining)
        XCTAssertTrue(hotkeySource.isRegistered, "Rollback must re-register global hotkeys")
        XCTAssertTrue(controller.hotkeysRegistered)

        // Hotkey snap now succeeds again through owod with strictly 1 mutation!
        hotkeySource.fire(.maximize)
        runtime.waitForPendingDispatches()
        XCTAssertEqual(windowBackend.mutationCount, 1)
    }

    // MARK: - Review fixes: UTF-8 status bounds + registry-owned drain/permission policy

    func testLastErrorTruncationBoundsUTF8BytesAndKeepsStatusPublishValid() throws {
        let controller = FrameController(
            windowBackend: MockWindowBackend(),
            permissions: PermissionCoordinator(backend: MockPermissionBackend(accessibilityTrusted: true))
        )
        let combiningBomb = "e" + String(repeating: "\u{0301}", count: 3_000)
        XCTAssertEqual(combiningBomb.count, 1, "Fixture must be a single extended grapheme cluster")
        XCTAssertGreaterThan(combiningBomb.utf8.count, 4_096)

        controller.recordOperationError(
            opId: "frame-op-" + combiningBomb,
            action: "snap",
            error: FrameError.axTimeout(combiningBomb),
            incrementCount: true
        )

        let lastError = try XCTUnwrap(controller.lastError)
        let lastOpId = try XCTUnwrap(controller.lastErrorOpId)
        XCTAssertLessThanOrEqual(lastError.utf8.count, 200)
        XCTAssertLessThanOrEqual(lastOpId.utf8.count, 64)
        XCTAssertNoThrow(try controller.statusStatePublish().validate())
        let encoded = try JSONValue.object(controller.statusPayload()).encodeUTF8()
        XCTAssertLessThanOrEqual(encoded.count, MAX_STATE_PAYLOAD_BYTES)
    }

    func testRegistryDrainAndPermissionPoliciesMatchAllFifteenCommands() throws {
        let tmpDir = URL(fileURLWithPath: "/tmp", isDirectory: true)
            .appendingPathComponent("owo-frame-619-policy-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let validPayloads: [String: [String: JSONValue]] = [
            "frame.status": [:],
            "frame.screen_list": [:],
            "frame.window_list": [:],
            "frame.snap": ["zone": .string("left")],
            "frame.window_set_bounds": ["x": .double(0), "y": .double(40), "width": .double(800), "height": .double(600)],
            "frame.screenshot": ["target": .string("screen")],
            "frame.window_focus": ["window_id": .uint(101)],
            "frame.click": ["x": .double(100), "y": .double(120)],
            "frame.scroll": ["x": .double(100), "y": .double(120), "dy": .int(-10)],
            "frame.set_agent_input": ["enabled": .bool(true)],
            "frame.request_permission": ["permission": .string("accessibility"), "mode": .string("recheck")],
            "lifecycle.quit": [:],
            "lifecycle.close_windows": [:],
            "update.prepare": [:],
            "update.drain": [:],
        ]
        XCTAssertEqual(Set(validPayloads.keys), Set(FrameCommandRegistry.all.map(\.spec.name)))

        for descriptor in FrameCommandRegistry.all {
            let payload = try XCTUnwrap(validPayloads[descriptor.spec.name])

            if descriptor.drainPolicy == .rejectWhileDraining {
                let draining = FrameController(
                    windowBackend: MockWindowBackend(),
                    captureBackend: MockCaptureBackend(windowBackend: MockWindowBackend()),
                    inputBackend: MockInputBackend(),
                    captureDirectory: tmpDir,
                    agentInputEnabled: true,
                    permissions: PermissionCoordinator(
                        backend: MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true),
                        guiCapable: true
                    )
                )
                _ = try draining.handleCommand(name: "update.drain", arguments: [:])
                XCTAssertThrowsError(
                    try draining.handleCommand(name: descriptor.spec.name, arguments: payload),
                    "\(descriptor.spec.name) declares rejectWhileDraining"
                ) { err in
                    XCTAssertEqual(err as? FrameError, .serviceDraining)
                }
            }

            switch descriptor.permissionPolicy {
            case .none:
                break
            case .accessibility, .accessibilityAndAgentInput:
                let deniedAX = FrameController(
                    windowBackend: MockWindowBackend(),
                    captureBackend: MockCaptureBackend(windowBackend: MockWindowBackend()),
                    inputBackend: MockInputBackend(),
                    captureDirectory: tmpDir,
                    agentInputEnabled: true,
                    permissions: PermissionCoordinator(
                        backend: MockPermissionBackend(accessibilityTrusted: false, screenRecordingTrusted: true),
                        guiCapable: true
                    )
                )
                XCTAssertThrowsError(
                    try deniedAX.handleCommand(name: descriptor.spec.name, arguments: payload),
                    "\(descriptor.spec.name) declares Accessibility gating"
                ) { err in
                    XCTAssertEqual(err as? FrameError, .accessibilityPermissionDenied)
                }
            case .screenRecordingLazy:
                let deniedSR = FrameController(
                    windowBackend: MockWindowBackend(),
                    captureBackend: MockCaptureBackend(windowBackend: MockWindowBackend()),
                    captureDirectory: tmpDir,
                    permissions: PermissionCoordinator(
                        backend: MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: false),
                        guiCapable: false
                    )
                )
                XCTAssertThrowsError(
                    try deniedSR.handleCommand(name: descriptor.spec.name, arguments: payload),
                    "\(descriptor.spec.name) declares lazy Screen Recording gating"
                ) { err in
                    XCTAssertEqual(err as? FrameError, .screenRecordingPermissionDenied)
                }
            }

            if descriptor.permissionPolicy == .accessibilityAndAgentInput {
                let gated = FrameController(
                    windowBackend: MockWindowBackend(),
                    inputBackend: MockInputBackend(),
                    agentInputEnabled: false,
                    permissions: PermissionCoordinator(
                        backend: MockPermissionBackend(accessibilityTrusted: true),
                        guiCapable: true
                    )
                )
                XCTAssertThrowsError(
                    try gated.handleCommand(name: descriptor.spec.name, arguments: payload),
                    "\(descriptor.spec.name) declares agent-input gating"
                ) { err in
                    XCTAssertEqual(err as? FrameError, .agentInputDisabled)
                }
            }
        }
    }

    @MainActor
    func testFrameAppRuntimeWiresSleepWakeObserverAndUsesSharedLifecycleWithZeroRawPoll() throws {
        let controller = FrameController(
            windowBackend: MockWindowBackend(),
            permissions: PermissionCoordinator(backend: MockPermissionBackend(accessibilityTrusted: true), guiCapable: true)
        )
        let router = FrameActionRouter(controller: controller, isConnectedToOwod: false)
        let wakeCenter = NotificationCenter()
        let runtime = FrameAppRuntime(
            controller: controller,
            router: router,
            hotkeySource: MockHotkeySource(),
            statusController: FrameStatusItemController(installStatusItem: false, accessibilityTrusted: true),
            socketPath: "/tmp/owo-frame-wake-test-\(UUID().uuidString.prefix(8))/owod.sock",
            standaloneFallback: true,
            wakeNotificationCenter: wakeCenter,
            errorSink: { _ in },
            onTerminate: {}
        )
        runtime.start(startDaemon: false)
        defer { runtime.stop() }

        let session = try XCTUnwrap(runtime.session)
        XCTAssertEqual(session.wakeSignalCount, 0)
        wakeCenter.post(name: NSWorkspace.didWakeNotification, object: nil)
        XCTAssertEqual(session.wakeSignalCount, 1, "didWakeNotification must signal FrameDaemonSession wake")

        runtime.stop()
        wakeCenter.post(name: NSWorkspace.didWakeNotification, object: nil)
        XCTAssertEqual(session.wakeSignalCount, 1, "stop() must unsubscribe sleep-wake observer")

        // Calling stop() before start() must never install a late sleep-wake observer.
        let wakeCenter2 = NotificationCenter()
        let runtime2 = FrameAppRuntime(
            controller: controller,
            router: router,
            hotkeySource: MockHotkeySource(),
            statusController: FrameStatusItemController(installStatusItem: false, accessibilityTrusted: true),
            socketPath: "/tmp/owo-frame-wake-test-\(UUID().uuidString.prefix(8))/owod.sock",
            standaloneFallback: true,
            wakeNotificationCenter: wakeCenter2,
            errorSink: { _ in },
            onTerminate: {}
        )
        runtime2.stop()
        runtime2.start(startDaemon: false)
        let session2 = try XCTUnwrap(runtime2.session)
        wakeCenter2.post(name: NSWorkspace.didWakeNotification, object: nil)
        XCTAssertEqual(session2.wakeSignalCount, 0, "stop() before start() must prevent late observer registration")

        // shutdownFromSignal() must also unsubscribe sleep-wake observer.
        let wakeCenter3 = NotificationCenter()
        let runtime3 = FrameAppRuntime(
            controller: controller,
            router: router,
            hotkeySource: MockHotkeySource(),
            statusController: FrameStatusItemController(installStatusItem: false, accessibilityTrusted: true),
            socketPath: "/tmp/owo-frame-wake-test-\(UUID().uuidString.prefix(8))/owod.sock",
            standaloneFallback: true,
            wakeNotificationCenter: wakeCenter3,
            errorSink: { _ in },
            onTerminate: {}
        )
        runtime3.start(startDaemon: false)
        let session3 = try XCTUnwrap(runtime3.session)
        wakeCenter3.post(name: NSWorkspace.didWakeNotification, object: nil)
        XCTAssertEqual(session3.wakeSignalCount, 1)
        runtime3.shutdownFromSignal()
        wakeCenter3.post(name: NSWorkspace.didWakeNotification, object: nil)
        XCTAssertEqual(session3.wakeSignalCount, 1, "shutdownFromSignal() must unsubscribe sleep-wake observer")

        let pkgRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let sessionSource = try String(
            contentsOf: pkgRoot.appendingPathComponent("Sources/OwoFrameCore/FrameDaemonSession.swift"),
            encoding: .utf8
        )
        let mainSource = try String(
            contentsOf: pkgRoot.appendingPathComponent("Sources/OwoFrameApp/OwoFrameMain.swift"),
            encoding: .utf8
        )
        XCTAssertFalse(sessionSource.contains("Darwin.poll("), "FrameDaemonSession must delegate polling to OwoDaemonLifecycle")
        XCTAssertTrue(sessionSource.contains("UnixOwoDaemonLifecycle"), "FrameDaemonSession must use shared OwoDaemonLifecycle")
        XCTAssertTrue(sessionSource.contains("OwoSharedRoleClientPoolCache"), "callFrameControl must use pooled role=client")
        XCTAssertTrue(mainSource.contains("NSWorkspace.shared.notificationCenter"), "OwoFrameMain must wire host sleep-wake NotificationCenter")
    }
}
