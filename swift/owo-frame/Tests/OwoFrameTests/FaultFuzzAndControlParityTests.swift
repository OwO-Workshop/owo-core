import Foundation
import OwoCtlSwift
import OwoFrameCore
import XCTest
@testable import owo_frame

/// Tier 5 Control Parity snapshot captured after exercising a single surface from an equivalent starting state.
private struct ParitySurfaceOutcome: Equatable {
    let surface: String
    let finalBounds: ScreenRect
    let statusSummary: SummaryState?
    let permissionsSummary: SummaryState?
    let snapCountDelta: UInt64
    let mutationCountDelta: Int
}

private enum ParityViolation: Error, Equatable, CustomStringConvertible {
    case effectCountMismatch(surface: String, expected: Int, actual: Int)
    case boundsDiverged(baseline: String, other: String, expected: ScreenRect, actual: ScreenRect)
    case stateDiverged(baseline: String, other: String)

    var description: String {
        switch self {
        case .effectCountMismatch(let surface, let expected, let actual):
            return "Surface '\(surface)' caused \(actual) mutations (expected strictly \(expected))"
        case .boundsDiverged(let baseline, let other, let expected, let actual):
            return "Surface '\(other)' final bounds \(actual) diverged from '\(baseline)' \(expected)"
        case .stateDiverged(let baseline, let other):
            return "Surface '\(other)' StateTable diverged from '\(baseline)'"
        }
    }
}

private enum ControlParityComparator {
    static func verify(_ outcomes: [ParitySurfaceOutcome], expectedEffectsPerIntent: Int = 1) throws {
        guard let baseline = outcomes.first else { return }
        for outcome in outcomes {
            if outcome.mutationCountDelta != expectedEffectsPerIntent {
                throw ParityViolation.effectCountMismatch(
                    surface: outcome.surface,
                    expected: expectedEffectsPerIntent,
                    actual: outcome.mutationCountDelta
                )
            }
            if outcome.finalBounds != baseline.finalBounds {
                throw ParityViolation.boundsDiverged(
                    baseline: baseline.surface,
                    other: outcome.surface,
                    expected: baseline.finalBounds,
                    actual: outcome.finalBounds
                )
            }
            if outcome.statusSummary != baseline.statusSummary
                || outcome.permissionsSummary != baseline.permissionsSummary
                || outcome.snapCountDelta != baseline.snapCountDelta
            {
                throw ParityViolation.stateDiverged(baseline: baseline.surface, other: outcome.surface)
            }
        }
    }
}

final class FaultFuzzAndControlParityTests: XCTestCase {
    // MARK: - Tier 4: Fault & Fuzz Injection

    func testHungAXTimeoutAndNonModifiableWindowsFailClosedWithZeroMutations() {
        let permBackend = MockPermissionBackend(accessibilityTrusted: true)
        let windowBackend = MockWindowBackend()
        let controller = FrameController(
            windowBackend: windowBackend,
            permissions: PermissionCoordinator(backend: permBackend)
        )

        // 1. Hung AX timeout returns .timeout and performs 0 mutations.
        windowBackend.setInjectedError(.axTimeout("read focused window"))
        XCTAssertThrowsError(try controller.handleServiceCall(action: "snap", arguments: ["zone": .string("left")])) { err in
            XCTAssertEqual((err as? FrameError)?.errorCode, .timeout)
        }
        XCTAssertEqual(windowBackend.mutationCount, 0)

        // 2. Fullscreen & minimized errors return .conflict with 0 mutations.
        for reason in ["window is in fullscreen mode", "window is minimized"] {
            windowBackend.setInjectedError(.windowNotModifiable(reason: reason))
            XCTAssertThrowsError(try controller.handleServiceCall(action: "snap", arguments: ["zone": .string("right")])) { err in
                XCTAssertEqual((err as? FrameError)?.errorCode, .conflict)
            }
        }
        XCTAssertEqual(windowBackend.mutationCount, 0)

        // 3. Non-resizable window rejected with 0 mutations.
        windowBackend.setInjectedError(nil)
        let nonResizable = WindowInfo(
            windowId: 202,
            pid: 500,
            app: "System Settings",
            title: "About",
            bounds: ScreenRect(x: 100, y: 100, width: 400, height: 300),
            screenId: 1,
            focused: true,
            resizable: false
        )
        windowBackend.setWindow(nonResizable, focused: true)
        XCTAssertThrowsError(try controller.handleServiceCall(action: "snap", arguments: ["zone": .string("maximize")])) { err in
            XCTAssertEqual((err as? FrameError)?.errorCode, .conflict)
        }
        XCTAssertEqual(windowBackend.mutationCount, 0)
    }

    func testMidRunTCCRevocationAndRegrant() throws {
        let permBackend = MockPermissionBackend(accessibilityTrusted: true)
        let windowBackend = MockWindowBackend()
        let permissions = PermissionCoordinator(backend: permBackend, guiCapable: true)
        let controller = FrameController(windowBackend: windowBackend, permissions: permissions)

        // Initial snap succeeds.
        _ = try controller.handleServiceCall(action: "snap", arguments: ["zone": .string("left")])
        XCTAssertEqual(windowBackend.mutationCount, 1)
        XCTAssertEqual(try controller.permissionsStatePublish().summaryState, .idle)

        // Mid-run TCC revocation: snap fails closed with 0 mutations and alert state.
        permBackend.accessibilityTrusted = false
        XCTAssertThrowsError(try controller.handleServiceCall(action: "snap", arguments: ["zone": .string("right")])) { err in
            XCTAssertEqual(err as? FrameError, .accessibilityPermissionDenied)
            XCTAssertEqual((err as? FrameError)?.errorCode, .forbidden)
        }
        XCTAssertEqual(windowBackend.mutationCount, 1)
        XCTAssertEqual(try controller.permissionsStatePublish().summaryState, .alert)
        XCTAssertEqual(controller.statusStatePublish().summaryState, .alert)

        // Re-grant restores normal operation without restart.
        permBackend.accessibilityTrusted = true
        _ = try controller.handleServiceCall(action: "snap", arguments: ["zone": .string("right")])
        XCTAssertEqual(windowBackend.mutationCount, 2)
        XCTAssertEqual(try controller.permissionsStatePublish().summaryState, .idle)
        XCTAssertEqual(controller.statusStatePublish().summaryState, .idle)
    }

    func testFuzzInvalidArgumentsCauseZeroMutations() {
        let windowBackend = MockWindowBackend()
        let controller = FrameController(
            windowBackend: windowBackend,
            permissions: PermissionCoordinator(backend: MockPermissionBackend(accessibilityTrusted: true))
        )

        let badSnapArgs: [[String: JSONValue]] = [
            [:],
            ["zone": .string("diagonal")],
            ["zone": .int(1)],
            ["zone": .string("left"), "unexpected": .bool(true)],
            ["zone": .string("left"), "window_id": .int(0)],
            ["zone": .string("left"), "screen_id": .int(999)],
        ]
        for args in badSnapArgs {
            XCTAssertThrowsError(try controller.handleServiceCall(action: "snap", arguments: args))
        }

        let badBoundsArgs: [[String: JSONValue]] = [
            ["x": .double(0), "y": .double(0), "width": .double(0), "height": .double(500)],
            ["x": .double(0), "y": .double(0), "width": .double(-10), "height": .double(500)],
            ["x": .double(0), "y": .double(0), "width": .double(500)],
            ["x": .string("0"), "y": .double(0), "width": .double(500), "height": .double(500)],
        ]
        for args in badBoundsArgs {
            XCTAssertThrowsError(try controller.handleServiceCall(action: "window_set_bounds", arguments: args))
        }

        XCTAssertEqual(windowBackend.mutationCount, 0)
    }

    func testScreenRecordingDeniedLazyPreflightAndSequoia3801Mapping() {
        let tmpDir = URL(fileURLWithPath: "/tmp", isDirectory: true)
            .appendingPathComponent("owo-frame-sr-fault-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        // 1. Headless mode: Screen Recording denied -> 0 captures AND 0 GUI prompts/Settings opens.
        let headlessPerms = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: false)
        let windowBackend = MockWindowBackend()
        let captureBackend = MockCaptureBackend(windowBackend: windowBackend)
        let headlessController = FrameController(
            windowBackend: windowBackend,
            captureBackend: captureBackend,
            captureDirectory: tmpDir,
            permissions: PermissionCoordinator(backend: headlessPerms, guiCapable: false)
        )

        XCTAssertThrowsError(try headlessController.handleServiceCall(action: "screenshot", arguments: [:])) { err in
            XCTAssertEqual(err as? FrameError, .screenRecordingPermissionDenied)
            XCTAssertEqual((err as? FrameError)?.errorCode, .forbidden)
        }
        XCTAssertEqual(captureBackend.captureCount, 0)
        XCTAssertEqual(headlessPerms.srPromptCalls, 0)
        XCTAssertEqual(headlessPerms.openSRSettingsCalls, 0)

        // 2. GUI mode: first denied screenshot prompts once (5s debounce), second opens Settings after 5s.
        let guiPerms = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: false)
        let clock = ManualFrameClock(initialMs: 1_000)
        let guiController = FrameController(
            windowBackend: windowBackend,
            captureBackend: captureBackend,
            captureDirectory: tmpDir,
            permissions: PermissionCoordinator(backend: guiPerms, clock: clock, guiCapable: true)
        )
        // Snapping must NEVER touch Screen Recording prompts.
        XCTAssertNoThrow(try guiController.handleServiceCall(action: "snap", arguments: ["zone": .string("left")]))
        XCTAssertEqual(guiPerms.srPromptCalls, 0)

        XCTAssertThrowsError(try guiController.handleServiceCall(action: "screenshot", arguments: [:]))
        XCTAssertEqual(guiPerms.srPromptCalls, 1)
        XCTAssertEqual(captureBackend.captureCount, 0)

        // Within 5s debounce: no extra prompt or settings launch.
        clock.advance(byMs: 4_000)
        XCTAssertThrowsError(try guiController.handleServiceCall(action: "screenshot", arguments: [:]))
        XCTAssertEqual(guiPerms.srPromptCalls, 1)
        XCTAssertEqual(guiPerms.openSRSettingsCalls, 0)

        // After 5s: opens System Settings Screen Recording pane.
        clock.advance(byMs: 1_500)
        XCTAssertThrowsError(try guiController.handleServiceCall(action: "screenshot", arguments: [:]))
        XCTAssertEqual(guiPerms.openSRSettingsCalls, 1)

        // 3. Sequoia -3801 (SCStreamError.userDeclined) maps cleanly to screenRecordingPermissionDenied.
        let sequoiaErr = NSError(domain: "com.apple.ScreenCaptureKit.SCStreamErrorDomain", code: -3801)
        XCTAssertEqual(LiveScreenCaptureBackend.mapCaptureError(sequoiaErr), .screenRecordingPermissionDenied)
    }

    func testInputFaultsDisabledSafetyGateAndInvalidArgsCauseZeroEffects() {
        let permBackend = MockPermissionBackend(accessibilityTrusted: true)
        let windowBackend = MockWindowBackend()
        let inputBackend = MockInputBackend()
        let controller = FrameController(
            windowBackend: windowBackend,
            inputBackend: inputBackend,
            agentInputEnabled: false,
            permissions: PermissionCoordinator(backend: permBackend, guiCapable: true)
        )

        // 1. Disabled safety gate -> 0 click/scroll effects and NO false Accessibility prompt via router.
        let router = FrameActionRouter(controller: controller, isConnectedToOwod: false)
        XCTAssertThrowsError(try router.dispatch(
            action: "click",
            arguments: ["x": .double(100), "y": .double(200)],
            triggerPermissionPromptIfDenied: true
        )) { err in
            XCTAssertEqual(err as? FrameError, .agentInputDisabled)
        }
        XCTAssertThrowsError(try router.dispatch(
            action: "scroll",
            arguments: ["x": .double(100), "y": .double(200), "dy": .int(-50)],
            triggerPermissionPromptIfDenied: true
        )) { err in
            XCTAssertEqual(err as? FrameError, .agentInputDisabled)
        }
        XCTAssertEqual(permBackend.promptCalls, 0)
        XCTAssertEqual(windowBackend.focusCount, 0)
        XCTAssertEqual(inputBackend.totalEffectCount, 0)

        // 2. Arm safety gate and fuzz invalid coordinates, click counts, buttons, modifiers, and focus args.
        XCTAssertNoThrow(try controller.handleServiceCall(action: "set_agent_input", arguments: ["enabled": .bool(true)]))

        let badClickArgs: [[String: JSONValue]] = [
            ["x": .double(.nan), "y": .double(10)],
            ["x": .double(.infinity), "y": .double(10)],
            ["x": .double(10), "y": .double(-.infinity)],
            ["x": .double(10), "y": .double(10), "clicks": .int(0)],
            ["x": .double(10), "y": .double(10), "clicks": .int(4)],
            ["x": .double(10), "y": .double(10), "button": .string("thumb")],
            ["x": .double(10), "y": .double(10), "modifiers": .array([.string("hyper")])],
            ["x": .double(10), "y": .double(10), "modifiers": .string("command")],
            ["x": .double(10), "y": .double(10), "extra": .bool(true)],
        ]
        for args in badClickArgs {
            XCTAssertThrowsError(try controller.handleServiceCall(action: "click", arguments: args))
        }

        let badScrollArgs: [[String: JSONValue]] = [
            ["x": .double(.nan), "y": .double(10)],
            ["x": .double(10), "y": .double(.infinity), "dy": .int(10)],
            ["x": .double(10), "y": .double(10), "dx": .string("nope")],
            ["x": .double(10), "y": .double(10), "unexpected": .int(1)],
        ]
        for args in badScrollArgs {
            XCTAssertThrowsError(try controller.handleServiceCall(action: "scroll", arguments: args))
        }

        let badFocusArgs: [[String: JSONValue]] = [
            [:],
            ["window_id": .int(0)],
            ["app": .string("")],
            ["extra": .bool(true)],
        ]
        for args in badFocusArgs {
            XCTAssertThrowsError(try controller.handleServiceCall(action: "window_focus", arguments: args))
        }

        // 3. Accessibility revoked while armed -> 0 effects on focus, click, scroll.
        permBackend.accessibilityTrusted = false
        XCTAssertThrowsError(try controller.handleServiceCall(action: "window_focus", arguments: ["window_id": .uint(101)]))
        XCTAssertThrowsError(try controller.handleServiceCall(action: "click", arguments: ["x": .double(10), "y": .double(10)]))
        XCTAssertThrowsError(try controller.handleServiceCall(action: "scroll", arguments: ["x": .double(10), "y": .double(10), "dy": .int(5)]))

        XCTAssertEqual(windowBackend.focusCount, 0)
        XCTAssertEqual(inputBackend.totalEffectCount, 0)
    }

    func testConcurrentHotkeyCliMcpMutationsAreSerialized() async throws {
        let windowBackend = MockWindowBackend()
        let controller = FrameController(
            windowBackend: windowBackend,
            permissions: PermissionCoordinator(backend: MockPermissionBackend(accessibilityTrusted: true))
        )
        let zones = SnapZone.allCases

        try await withThrowingTaskGroup(of: ScreenRect.self) { group in
            for i in 0..<40 {
                let zone = zones[i % zones.count]
                group.addTask {
                    let reply = try controller.handleServiceCall(
                        action: "snap",
                        arguments: ["zone": .string(zone.rawValue)]
                    )
                    guard let obj = reply["bounds"]?.objectValue else {
                        throw FrameError.axOperationFailed("missing bounds")
                    }
                    return try decodeFromJSONObject(ScreenRect.self, from: obj)
                }
            }
            for try await rect in group {
                XCTAssertTrue(rect.isFiniteAndValid)
            }
        }

        XCTAssertEqual(windowBackend.mutationCount, 40)
        XCTAssertEqual(controller.snapCount, 40)
    }

    // MARK: - Tier 5: OwO Control Parity (Real FrameAppRuntime: Menu Bar + Hotkey + CLI + MCP over AF_UNIX hub)

    @MainActor
    func testControlParityAcrossMenuBarHotkeyCliAndMcpViaIsolatedOwodHub() throws {
        let hub = try MockOwodHub()
        hub.start()
        defer { hub.stop() }

        let permBackend = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: false)
        let windowBackend = MockWindowBackend()
        let clock = ManualFrameClock(initialMs: 1_000)
        let permissions = PermissionCoordinator(backend: permBackend, clock: clock, guiCapable: true)
        let controller = FrameController(windowBackend: windowBackend, permissions: permissions, clock: clock)
        let router = FrameActionRouter(
            controller: controller,
            isConnectedToOwod: false,
            socketPath: hub.socketPath
        )
        let hotkeySource = MockHotkeySource()
        let statusUI = FrameStatusItemController(installStatusItem: false, accessibilityTrusted: true)

        let recordedErrors = TestAtomicBox<[FrameRuntimeErrorEvent]>([])
        let runtime = FrameAppRuntime(
            controller: controller,
            router: router,
            hotkeySource: hotkeySource,
            statusController: statusUI,
            socketPath: hub.socketPath,
            standaloneFallback: false,
            errorSink: { event in
                recordedErrors.mutate { $0.append(event) }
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
        XCTAssertTrue(hotkeySource.isRegistered)

        func exerciseSurface(_ name: String, zone: SnapZone, invoke: () throws -> Void) throws -> ParitySurfaceOutcome {
            // Reset starting window state to identical starting bounds before each surface run.
            windowBackend.setWindow(MockWindowBackend.defaultWindow, focused: true)
            let mutationsBefore = windowBackend.mutationCount
            let snapsBefore = controller.snapCount

            try invoke()

            let finalWindow = try XCTUnwrap(windowBackend.window(id: MockWindowBackend.defaultWindow.windowId))
            return ParitySurfaceOutcome(
                surface: name,
                finalBounds: finalWindow.bounds,
                statusSummary: hub.stateTable["status"]?.summaryState,
                permissionsSummary: hub.stateTable["permissions"]?.summaryState,
                snapCountDelta: controller.snapCount - snapsBefore,
                mutationCountDelta: windowBackend.mutationCount - mutationsBefore
            )
        }

        for zone in [SnapZone.left, SnapZone.right, SnapZone.maximize] {
            let outcomes: [ParitySurfaceOutcome] = [
                try exerciseSurface("menu_bar", zone: zone) {
                    statusUI.triggerSnap(zone)
                    runtime.waitForPendingDispatches()
                    XCTAssertTrue(recordedErrors.get().isEmpty)
                },
                try exerciseSurface("hotkey", zone: zone) {
                    hotkeySource.fire(zone)
                    runtime.waitForPendingDispatches()
                    XCTAssertTrue(recordedErrors.get().isEmpty)
                },
                try exerciseSurface("owo_cli", zone: zone) {
                    _ = try callClientWithIdentity(
                        instanceId: "owo-cli-parity",
                        call: ServiceCallParams(serviceId: "frame", action: "snap", arguments: ["zone": .string(zone.rawValue)]),
                        socketPath: hub.socketPath
                    )
                },
                try exerciseSurface("owo_mcp", zone: zone) {
                    _ = try callClientWithIdentity(
                        instanceId: "owo-mcp-parity",
                        call: ServiceCallParams(serviceId: "frame", action: "snap", arguments: ["zone": .string(zone.rawValue)]),
                        socketPath: hub.socketPath
                    )
                },
            ]
            try ControlParityComparator.verify(outcomes, expectedEffectsPerIntent: 1)
        }

        // Verify ALL 12 calls traversed the AF_UNIX owod hub through real FrameAppRuntime wiring.
        XCTAssertEqual(hub.forwardedClientCalls.count, 12)

        // Verify 0 mutations on rejected and timed-out connected calls AND structured error surfacing.
        let mutationsBeforeFaults = windowBackend.mutationCount
        hub.setRejectNextClientError(ErrorObject(code: .policyDenied, message: "policy rejected"))
        statusUI.triggerSnap(.top)
        runtime.waitForPendingDispatches()
        XCTAssertEqual(windowBackend.mutationCount, mutationsBeforeFaults, "Rejected call must cause 0 mutations")
        XCTAssertEqual(recordedErrors.get().count, 1)
        XCTAssertEqual(recordedErrors.get().first?.errorCode, ErrorCode.policyDenied.rawValue)

        let fastTimeoutRouter = FrameActionRouter(
            controller: controller,
            isConnectedToOwod: true,
            controlCaller: { call in
                try callFrameControl(call, socketPath: hub.socketPath, timeoutMs: 150)
            }
        )
        hub.setDropNextClientCallWithoutReply(true)
        XCTAssertThrowsError(try fastTimeoutRouter.dispatch(action: "snap", arguments: ["zone": .string("bottom")]))
        XCTAssertEqual(windowBackend.mutationCount, mutationsBeforeFaults, "Timed-out call must cause 0 mutations")

        // Negative Tier 5 comparator test: inject duplicate effect and prove comparator catches it.
        windowBackend.injectDuplicateMutation = true
        defer { windowBackend.injectDuplicateMutation = false }
        let duplicatedOutcome = try exerciseSurface("menu_bar_duplicate", zone: .left) {
            statusUI.triggerSnap(.left)
            runtime.waitForPendingDispatches()
        }
        XCTAssertThrowsError(try ControlParityComparator.verify([duplicatedOutcome], expectedEffectsPerIntent: 1)) { err in
            XCTAssertEqual(
                err as? ParityViolation,
                .effectCountMismatch(surface: "menu_bar_duplicate", expected: 1, actual: 2)
            )
        }
    }

    @MainActor
    func testAgentInputToggleAndClickParityAcrossMenuBarCliAndMcp() throws {
        let hub = try MockOwodHub()
        hub.start()
        defer { hub.stop() }

        let permBackend = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true)
        let windowBackend = MockWindowBackend()
        let inputBackend = MockInputBackend()
        let permissions = PermissionCoordinator(backend: permBackend, guiCapable: true)
        let controller = FrameController(
            windowBackend: windowBackend,
            inputBackend: inputBackend,
            agentInputEnabled: false,
            permissions: permissions
        )
        let router = FrameActionRouter(controller: controller, isConnectedToOwod: false, socketPath: hub.socketPath)
        let statusUI = FrameStatusItemController(
            installStatusItem: false,
            accessibilityTrusted: true,
            agentInputEnabled: false
        )
        let recordedErrors = TestAtomicBox<[FrameRuntimeErrorEvent]>([])
        let runtime = FrameAppRuntime(
            controller: controller,
            router: router,
            hotkeySource: MockHotkeySource(),
            statusController: statusUI,
            socketPath: hub.socketPath,
            standaloneFallback: false,
            errorSink: { event in
                recordedErrors.mutate { $0.append(event) }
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
        XCTAssertEqual(hub.stateTable["status"]?.payload["agent_input_enabled"], .bool(false))

        // Disabled click via CLI fails closed with 0 effects.
        XCTAssertThrowsError(try callClientWithIdentity(
            instanceId: "owo-cli-input-parity",
            call: ServiceCallParams(serviceId: "frame", action: "click", arguments: ["x": .double(40), "y": .double(50)]),
            socketPath: hub.socketPath
        ))
        XCTAssertEqual(inputBackend.clicks.count, 0)

        // 1. Toggle ON via Menu Bar through real FrameAppRuntime -> StateTable + controller + CLI + MCP agree.
        statusUI.triggerToggleAgentInput()
        runtime.waitForPendingDispatches()
        runtime.syncStatusUI()
        XCTAssertTrue(recordedErrors.get().isEmpty)
        XCTAssertTrue(controller.agentInputEnabled)
        XCTAssertTrue(statusUI.currentPresentation.agentInputEnabled)
        XCTAssertEqual(hub.stateTable["status"]?.payload["agent_input_enabled"], .bool(true))

        // 2. Click via CLI and MCP -> strictly 1 effect per intent with identical payload.
        let cliClick = try callClientWithIdentity(
            instanceId: "owo-cli-input-parity",
            call: ServiceCallParams(serviceId: "frame", action: "click", arguments: ["x": .double(250), "y": .double(180)]),
            socketPath: hub.socketPath
        )
        let mcpClick = try callClientWithIdentity(
            instanceId: "owo-mcp-input-parity",
            call: ServiceCallParams(serviceId: "frame", action: "click", arguments: ["x": .double(250), "y": .double(180)]),
            socketPath: hub.socketPath
        )
        XCTAssertEqual(cliClick, mcpClick)
        XCTAssertEqual(inputBackend.clicks.count, 2)

        // 3. Disarm via MCP, re-arm via CLI, disarm via Menu Bar -> identical state across surfaces.
        _ = try callClientWithIdentity(
            instanceId: "owo-mcp-input-parity",
            call: ServiceCallParams(serviceId: "frame", action: "set_agent_input", arguments: ["enabled": .bool(false)]),
            socketPath: hub.socketPath
        )
        XCTAssertFalse(controller.agentInputEnabled)
        XCTAssertEqual(hub.stateTable["status"]?.payload["agent_input_enabled"], .bool(false))

        _ = try callClientWithIdentity(
            instanceId: "owo-cli-input-parity",
            call: ServiceCallParams(serviceId: "frame", action: "set_agent_input", arguments: ["enabled": .bool(true)]),
            socketPath: hub.socketPath
        )
        XCTAssertTrue(controller.agentInputEnabled)
        XCTAssertEqual(hub.stateTable["status"]?.payload["agent_input_enabled"], .bool(true))

        statusUI.triggerToggleAgentInput()
        runtime.waitForPendingDispatches()
        runtime.syncStatusUI()
        XCTAssertTrue(recordedErrors.get().isEmpty)
        XCTAssertFalse(controller.agentInputEnabled)
        XCTAssertFalse(statusUI.currentPresentation.agentInputEnabled)
        XCTAssertEqual(hub.stateTable["status"]?.payload["agent_input_enabled"], .bool(false))

        // Rejected & timed-out click calls cause strictly 0 mutations.
        let clicksBeforeFaults = inputBackend.clicks.count
        hub.setRejectNextClientError(ErrorObject(code: .policyDenied, message: "approval denied"))
        XCTAssertThrowsError(try router.dispatch(
            action: "click",
            arguments: ["x": .double(10), "y": .double(20)],
            triggerPermissionPromptIfDenied: false
        ))
        XCTAssertEqual(inputBackend.clicks.count, clicksBeforeFaults)

        let fastTimeoutRouter = FrameActionRouter(
            controller: controller,
            isConnectedToOwod: true,
            controlCaller: { call in
                try callFrameControl(call, socketPath: hub.socketPath, timeoutMs: 150)
            }
        )
        hub.setDropNextClientCallWithoutReply(true)
        XCTAssertThrowsError(try fastTimeoutRouter.dispatch(
            action: "scroll",
            arguments: ["x": .double(10), "y": .double(20), "dy": .int(-100)],
            triggerPermissionPromptIfDenied: false
        ))
        XCTAssertEqual(inputBackend.scrolls.count, 0)
    }

    private func callClientWithIdentity(
        instanceId: String,
        call: ServiceCallParams,
        socketPath: String
    ) throws -> [String: JSONValue] {
        let transport = try UnixSocketStream.connect(path: socketPath, timeoutMs: HANDSHAKE_TIMEOUT_MS)
        let client = OwoCtlClient(transport: transport, peer: transport.peer)
        defer { client.close() }
        _ = try client.handshake(HelloParams(
            role: .client,
            client: ClientIdentity(serviceId: nil, version: "2.0.0", pid: UInt32(Darwin.getpid()), instanceId: instanceId)
        ))
        return try client.callService(call)
    }
}
