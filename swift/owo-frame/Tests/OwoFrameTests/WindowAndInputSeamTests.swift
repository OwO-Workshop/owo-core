import Darwin
import Foundation
import OwoCtlSwift
import OwoFrameCore
import XCTest
@testable import owo_frame

private struct SeamSimRng {
    private var state: UInt64

    init(seed: UInt64) {
        self.state = seed == 0 ? 0x9E37_79B9_7F4A_7C15 : seed
    }

    mutating func nextUInt64() -> UInt64 {
        var x = state
        x ^= x >> 12
        x ^= x << 25
        x ^= x >> 27
        state = x
        return x &* 0x2545_F491_4F6C_DD1D
    }

    mutating func nextInt(in range: ClosedRange<Int>) -> Int {
        let span = UInt64(range.upperBound - range.lowerBound + 1)
        return range.lowerBound + Int(nextUInt64() % span)
    }
}

/// Tier 1, Tier 3, and Tier 5 verification for the AX / Input / Core alignment seam re-cut (#616).
final class WindowAndInputSeamTests: XCTestCase {
    // MARK: - AC #1: Explicit window_id targeted AX inspection (minSize + resizable, 0 list scans)

    func testExplicitWindowIdSnapAndSetBoundsUseTargetedInspectionWithoutListScan() throws {
        let display = MockWindowBackend.defaultPrimaryDisplay // visible: (0, 38, 1512, 874)
        let minSizeWin = WindowInfo(
            windowId: 202,
            pid: 5001,
            app: "Xcode",
            title: "Project",
            bounds: ScreenRect(x: 50, y: 80, width: 1000, height: 700),
            screenId: 1,
            focused: false,
            minSize: ScreenSize(width: 900, height: 600),
            resizable: true
        )
        let nonResizableWin = WindowInfo(
            windowId: 203,
            pid: 5002,
            app: "System Settings",
            title: "About",
            bounds: ScreenRect(x: 100, y: 100, width: 400, height: 300),
            screenId: 1,
            focused: false,
            minSize: nil,
            resizable: false
        )
        let windowBackend = MockWindowBackend(
            screens: [display],
            windows: [MockWindowBackend.defaultWindow, minSizeWin, nonResizableWin],
            focusedWindowId: 101
        )

        // Confirm MockWindowBackend.windows(...) mirrors AXWindowBackend.windows(...) (CGWindowList omits AX metadata).
        let listed = try windowBackend.windows(screenID: nil, app: nil, onScreenOnly: false)
        let listed202 = try XCTUnwrap(listed.first { $0.windowId == 202 })
        let listed203 = try XCTUnwrap(listed.first { $0.windowId == 203 })
        XCTAssertNil(listed202.minSize)
        XCTAssertTrue(listed203.resizable)
        windowBackend.resetCounters()

        let controller = FrameController(
            windowBackend: windowBackend,
            permissions: PermissionCoordinator(backend: MockPermissionBackend(accessibilityTrusted: true))
        )

        // 1. Explicit window_id snap enforces minSize = 900, right-anchors to x = 612, and never scans windows(...).
        let snapReply = try controller.handleServiceCall(
            action: "snap",
            arguments: ["zone": .string("right"), "window_id": .uint(202)]
        )
        let snappedBounds = try decodeFromJSONObject(
            ScreenRect.self,
            from: try XCTUnwrap(snapReply["bounds"]?.objectValue)
        )
        XCTAssertEqual(snappedBounds.width, 900)
        XCTAssertEqual(snappedBounds.x, 612)
        XCTAssertEqual(snappedBounds.maxX, display.visibleFrame.maxX)
        XCTAssertEqual(windowBackend.windowsCallCount, 0)
        XCTAssertEqual(windowBackend.windowLookupCount, 1)
        XCTAssertEqual(windowBackend.mutationCount, 1)

        // 2. Non-resizable explicit window_id fails closed with .conflict and 0 applyBounds calls.
        XCTAssertThrowsError(try controller.handleServiceCall(
            action: "snap",
            arguments: ["zone": .string("left"), "window_id": .uint(203)]
        )) { err in
            XCTAssertEqual((err as? FrameError)?.errorCode, .conflict)
        }
        XCTAssertEqual(windowBackend.windowsCallCount, 0)
        XCTAssertEqual(windowBackend.mutationCount, 1)

        // 3. Explicit window_id window_set_bounds also uses targeted inspection (rejects 203, updates 202, 0 list scans).
        XCTAssertThrowsError(try controller.handleServiceCall(
            action: "window_set_bounds",
            arguments: [
                "window_id": .uint(203),
                "x": .double(10),
                "y": .double(50),
                "width": .double(500),
                "height": .double(400),
            ]
        )) { err in
            XCTAssertEqual((err as? FrameError)?.errorCode, .conflict)
        }
        XCTAssertEqual(windowBackend.mutationCount, 1)

        let boundsReply = try controller.handleServiceCall(
            action: "window_set_bounds",
            arguments: [
                "window_id": .uint(202),
                "x": .double(20),
                "y": .double(60),
                "width": .double(950),
                "height": .double(650),
            ]
        )
        let updatedBounds = try decodeFromJSONObject(
            ScreenRect.self,
            from: try XCTUnwrap(boundsReply["bounds"]?.objectValue)
        )
        XCTAssertEqual(updatedBounds, ScreenRect(x: 20, y: 60, width: 950, height: 650))
        XCTAssertEqual(windowBackend.windowsCallCount, 0)
        XCTAssertEqual(windowBackend.mutationCount, 2)
    }

    // MARK: - AC #2: Terminal character-grid alignment owned directly in OwoFrameCore

    func testTerminalCharacterGridAlignmentExecutedInCoreWithoutAdapterAlignment() throws {
        let display = MockWindowBackend.defaultPrimaryDisplay // visible: (0, 38, 1512, 874), maxX = 1512, maxY = 912
        let windowBackend = MockWindowBackend(
            screens: [display],
            windows: [MockWindowBackend.defaultWindow],
            focusedWindowId: 101
        )
        // MockWindowBackend performs ONLY raw cell-grid size rounding; FrameController owns alignSettledOrigin.
        windowBackend.terminalCellSize = ScreenSize(width: 10, height: 20)

        let controller = FrameController(
            windowBackend: windowBackend,
            permissions: PermissionCoordinator(backend: MockPermissionBackend(accessibilityTrusted: true))
        )

        // Right half: requested width = 756 -> rounds to 750 -> aligned x = 1512 - 750 = 762 (flush against maxX).
        let rightReply = try controller.handleServiceCall(action: "snap", arguments: ["zone": .string("right")])
        let rightBounds = try decodeFromJSONObject(
            ScreenRect.self,
            from: try XCTUnwrap(rightReply["bounds"]?.objectValue)
        )
        XCTAssertEqual(rightBounds.width, 750)
        XCTAssertEqual(rightBounds.x, 762)
        XCTAssertEqual(rightBounds.maxX, display.visibleFrame.maxX, accuracy: 0.5)
        XCTAssertEqual(windowBackend.mutationCount, 1)

        // Bottom half: requested height = 437 -> rounds to 420 -> aligned y = 912 - 420 = 492 (flush against maxY).
        let bottomReply = try controller.handleServiceCall(action: "snap", arguments: ["zone": .string("bottom")])
        let bottomBounds = try decodeFromJSONObject(
            ScreenRect.self,
            from: try XCTUnwrap(bottomReply["bounds"]?.objectValue)
        )
        XCTAssertEqual(bottomBounds.height, 420)
        XCTAssertEqual(bottomBounds.y, 492)
        XCTAssertEqual(bottomBounds.maxY, display.visibleFrame.maxY, accuracy: 0.5)
        XCTAssertEqual(windowBackend.mutationCount, 2)

        // window_set_bounds passes settleOrigin: nil so explicit origin is not shifted.
        let explicitReply = try controller.handleServiceCall(
            action: "window_set_bounds",
            arguments: [
                "x": .double(100),
                "y": .double(100),
                "width": .double(756),
                "height": .double(437),
            ]
        )
        let explicitBounds = try decodeFromJSONObject(
            ScreenRect.self,
            from: try XCTUnwrap(explicitReply["bounds"]?.objectValue)
        )
        XCTAssertEqual(explicitBounds.x, 100)
        XCTAssertEqual(explicitBounds.y, 100)
        XCTAssertEqual(windowBackend.mutationCount, 3)
    }

    // MARK: - AC #3: frame.window_focus runs purely on FrameWindowBackend with inputBackend == nil

    func testWindowFocusRunsOnWindowBackendWithNilInputBackendAndFailsClosed() throws {
        let safariWin = WindowInfo(
            windowId: 205,
            pid: 6001,
            app: "Safari",
            title: "Documentation",
            bounds: ScreenRect(x: 80, y: 80, width: 1000, height: 700),
            screenId: 1,
            focused: false,
            resizable: true
        )
        let permBackend = MockPermissionBackend(accessibilityTrusted: true)
        let windowBackend = MockWindowBackend(
            windows: [MockWindowBackend.defaultWindow, safariWin],
            focusedWindowId: 101
        )
        let controller = FrameController(
            windowBackend: windowBackend,
            inputBackend: nil,
            agentInputEnabled: true,
            permissions: PermissionCoordinator(backend: permBackend)
        )

        // Focus by window_id succeeds with inputBackend == nil.
        let byId = try controller.handleServiceCall(
            action: "window_focus",
            arguments: ["window_id": .uint(101)]
        )
        XCTAssertEqual(byId["window_id"], .uint(101))
        XCTAssertEqual(byId["app"], .string("Ghostty"))
        XCTAssertEqual(windowBackend.focusCount, 1)
        XCTAssertEqual(windowBackend.windowsCallCount, 0)

        // Focus by app succeeds with inputBackend == nil, and single-focus invariant holds across windows.
        let byApp = try controller.handleServiceCall(
            action: "window_focus",
            arguments: ["app": .string("Safari")]
        )
        XCTAssertEqual(byApp["window_id"], .uint(205))
        XCTAssertEqual(byApp["app"], .string("Safari"))
        XCTAssertEqual(windowBackend.focusCount, 2)
        XCTAssertEqual(try windowBackend.window(windowID: 205)?.focused, true)
        XCTAssertEqual(try windowBackend.window(windowID: 101)?.focused, false)

        // CGEvent input still requires inputBackend != nil.
        XCTAssertThrowsError(try controller.handleServiceCall(
            action: "click",
            arguments: ["x": .double(100), "y": .double(100)]
        )) { err in
            XCTAssertEqual(err as? FrameError, .inputBackendUnavailable)
        }

        // Accessibility denied fails closed with 0 extra focus calls.
        permBackend.accessibilityTrusted = false
        XCTAssertThrowsError(try controller.handleServiceCall(
            action: "window_focus",
            arguments: ["window_id": .uint(101)]
        )) { err in
            XCTAssertEqual(err as? FrameError, .accessibilityPermissionDenied)
            XCTAssertEqual((err as? FrameError)?.errorCode, .forbidden)
        }
        XCTAssertEqual(windowBackend.focusCount, 2)

        // Draining service fails closed with 0 extra focus calls.
        permBackend.accessibilityTrusted = true
        _ = try controller.handleCommand(name: "update.drain", arguments: [:])
        XCTAssertThrowsError(try controller.handleServiceCall(
            action: "window_focus",
            arguments: ["app": .string("Ghostty")]
        )) { err in
            XCTAssertEqual(err as? FrameError, .serviceDraining)
            XCTAssertEqual((err as? FrameError)?.errorCode, .unavailable)
        }
        XCTAssertEqual(windowBackend.focusCount, 2)
    }

    // MARK: - AC #4: Offscreen display selection parity via FrameGeometry.displayContaining

    func testOffscreenRectSelectsNearestSecondaryDisplayViaSharedGeometry() {
        let displays = [
            DisplayInfo(
                displayId: 1,
                name: "Primary",
                frame: ScreenRect(x: 0, y: 0, width: 1512, height: 982),
                visibleFrame: ScreenRect(x: 0, y: 38, width: 1512, height: 874),
                scale: 2.0,
                primary: true
            ),
            DisplayInfo(
                displayId: 2,
                name: "Secondary",
                frame: ScreenRect(x: 1512, y: 0, width: 2560, height: 1440),
                visibleFrame: ScreenRect(x: 1512, y: 25, width: 2560, height: 1415),
                scale: 2.0,
                primary: false
            ),
        ]

        let offscreenNearSecondary = ScreenRect(x: 4200, y: 100, width: 200, height: 200)
        XCTAssertEqual(
            FrameGeometry.displayContaining(rect: offscreenNearSecondary, displays: displays)?.displayId,
            2,
            "Offscreen rect past secondary display must resolve to nearest secondary display (id 2), not primary"
        )

        let offscreenNearPrimary = ScreenRect(x: -500, y: 100, width: 200, height: 200)
        XCTAssertEqual(
            FrameGeometry.displayContaining(rect: offscreenNearPrimary, displays: displays)?.displayId,
            1
        )
    }

    // MARK: - Tier 3: Deterministic Multi-Window Snap & Focus Simulation

    func testDeterministicMultiWindowSnapAndFocusSimulation() throws {
        var rng = SeamSimRng(seed: 0x6160_2026_1228)
        let displays = [
            DisplayInfo(
                displayId: 1,
                name: "Primary",
                frame: ScreenRect(x: 0, y: 0, width: 1512, height: 982),
                visibleFrame: ScreenRect(x: 0, y: 38, width: 1512, height: 874),
                scale: 2.0,
                primary: true
            ),
            DisplayInfo(
                displayId: 2,
                name: "External",
                frame: ScreenRect(x: 1512, y: 0, width: 1920, height: 1080),
                visibleFrame: ScreenRect(x: 1512, y: 25, width: 1920, height: 1055),
                scale: 1.0,
                primary: false
            ),
        ]

        let windows: [WindowInfo] = [
            WindowInfo(
                windowId: 101, pid: 1001, app: "Ghostty", title: "Shell",
                bounds: ScreenRect(x: 40, y: 60, width: 800, height: 600),
                screenId: 1, focused: true, minSize: ScreenSize(width: 400, height: 300), resizable: true
            ),
            WindowInfo(
                windowId: 102, pid: 1002, app: "Xcode", title: "Workspace",
                bounds: ScreenRect(x: 100, y: 80, width: 1000, height: 700),
                screenId: 1, focused: false, minSize: ScreenSize(width: 920, height: 520), resizable: true
            ),
            WindowInfo(
                windowId: 103, pid: 1003, app: "Calculator", title: "Calc",
                bounds: ScreenRect(x: 1600, y: 100, width: 320, height: 420),
                screenId: 2, focused: false, minSize: ScreenSize(width: 320, height: 420), resizable: false
            ),
        ]
        let minSizes: [UInt32: ScreenSize] = [
            101: ScreenSize(width: 400, height: 300),
            102: ScreenSize(width: 920, height: 520),
        ]

        let windowBackend = MockWindowBackend(screens: displays, windows: windows, focusedWindowId: 101)
        let controller = FrameController(
            windowBackend: windowBackend,
            inputBackend: nil,
            permissions: PermissionCoordinator(backend: MockPermissionBackend(accessibilityTrusted: true))
        )

        let zones = SnapZone.allCases
        var expectedMutations = 0
        var expectedFocuses = 0

        for _ in 0..<120 {
            let op = rng.nextInt(in: 0...3)
            switch op {
            case 0:
                // Explicit window_id snap (including resizable and non-resizable + unknown).
                let targetId = [UInt32(101), UInt32(102), UInt32(103), UInt32(999)][rng.nextInt(in: 0...3)]
                let zone = zones[rng.nextInt(in: 0...(zones.count - 1))]
                let targetScreen = displays[rng.nextInt(in: 0...(displays.count - 1))]
                if targetId == 103 || targetId == 999 {
                    XCTAssertThrowsError(try controller.handleServiceCall(
                        action: "snap",
                        arguments: [
                            "zone": .string(zone.rawValue),
                            "window_id": .uint(UInt64(targetId)),
                            "screen_id": .uint(UInt64(targetScreen.displayId)),
                        ]
                    ))
                } else {
                    let reply = try controller.handleServiceCall(
                        action: "snap",
                        arguments: [
                            "zone": .string(zone.rawValue),
                            "window_id": .uint(UInt64(targetId)),
                            "screen_id": .uint(UInt64(targetScreen.displayId)),
                        ]
                    )
                    expectedMutations += 1
                    let settled = try decodeFromJSONObject(ScreenRect.self, from: try XCTUnwrap(reply["bounds"]?.objectValue))
                    let vis = targetScreen.visibleFrame
                    let minSize = try XCTUnwrap(minSizes[targetId])
                    XCTAssertGreaterThanOrEqual(settled.x, vis.x - 0.5)
                    XCTAssertGreaterThanOrEqual(settled.y, vis.y - 0.5)
                    XCTAssertLessThanOrEqual(settled.maxX, vis.maxX + 0.5)
                    XCTAssertLessThanOrEqual(settled.maxY, vis.maxY + 0.5)
                    XCTAssertGreaterThanOrEqual(settled.width, min(minSize.width, vis.width) - 0.5)
                    XCTAssertGreaterThanOrEqual(settled.height, min(minSize.height, vis.height) - 0.5)
                }

            case 1:
                // Focused-window snap.
                let zone = zones[rng.nextInt(in: 0...(zones.count - 1))]
                let focusedId = try windowBackend.focusedWindow()?.windowId
                if focusedId == 103 {
                    XCTAssertThrowsError(try controller.handleServiceCall(
                        action: "snap",
                        arguments: ["zone": .string(zone.rawValue)]
                    ))
                } else {
                    let reply = try controller.handleServiceCall(
                        action: "snap",
                        arguments: ["zone": .string(zone.rawValue)]
                    )
                    expectedMutations += 1
                    let settled = try decodeFromJSONObject(ScreenRect.self, from: try XCTUnwrap(reply["bounds"]?.objectValue))
                    if let fid = focusedId, let minSize = minSizes[fid] {
                        XCTAssertGreaterThanOrEqual(settled.width, minSize.width - 0.5)
                        XCTAssertGreaterThanOrEqual(settled.height, minSize.height - 0.5)
                    }
                }

            case 2:
                // Focus by window_id.
                let targetId = [UInt32(101), UInt32(102), UInt32(103)][rng.nextInt(in: 0...2)]
                let reply = try controller.handleServiceCall(
                    action: "window_focus",
                    arguments: ["window_id": .uint(UInt64(targetId))]
                )
                expectedFocuses += 1
                XCTAssertEqual(reply["window_id"]?.uintValue, UInt64(targetId))

            default:
                // Focus by app name.
                let app = ["Ghostty", "Xcode", "Calculator"][rng.nextInt(in: 0...2)]
                let reply = try controller.handleServiceCall(
                    action: "window_focus",
                    arguments: ["app": .string(app)]
                )
                expectedFocuses += 1
                XCTAssertEqual(reply["app"]?.stringValue, app)
            }
        }

        XCTAssertEqual(windowBackend.mutationCount, expectedMutations)
        XCTAssertEqual(windowBackend.focusCount, expectedFocuses)
        XCTAssertEqual(windowBackend.windowsCallCount, 0, "Zero full-system windows(...) scans across entire snap/focus sim")
    }

    // MARK: - Tier 5: OwO Control Parity (CLI vs MCP over isolated AF_UNIX owod hub)

    func testControlParityForExplicitWindowIdSnapFocusAndClickViaIsolatedOwodHub() throws {
        let hub = try MockOwodHub()
        hub.start()
        defer { hub.stop() }

        let targetWin = WindowInfo(
            windowId: 202,
            pid: 7001,
            app: "Xcode",
            title: "Main",
            bounds: ScreenRect(x: 40, y: 60, width: 1000, height: 700),
            screenId: 1,
            focused: false,
            minSize: ScreenSize(width: 900, height: 600),
            resizable: true
        )
        let windowBackend = MockWindowBackend(
            windows: [MockWindowBackend.defaultWindow, targetWin],
            focusedWindowId: 101
        )
        let inputBackend = MockInputBackend()
        let controller = FrameController(
            windowBackend: windowBackend,
            inputBackend: inputBackend,
            agentInputEnabled: true,
            permissions: PermissionCoordinator(backend: MockPermissionBackend(accessibilityTrusted: true))
        )
        let session = FrameDaemonSession(socketPath: hub.socketPath, controller: controller, standaloneFallback: false)

        let daemonThread = Thread {
            _ = session.run(pollIntervalMs: 10)
        }
        daemonThread.start()
        defer { session.requestStop() }

        XCTAssertTrue(hub.waitForProductRegistration(timeoutSec: 3.0))

        // 1. Parity for frame.snap --window-id 202 (CLI vs MCP from equivalent starting state).
        windowBackend.setWindow(targetWin)
        let cliSnap = try callClient(
            instanceId: "owo-cli-seam-parity",
            call: ServiceCallParams(
                serviceId: "frame",
                action: "snap",
                arguments: ["zone": .string("right"), "window_id": .uint(202)]
            ),
            socketPath: hub.socketPath
        )
        XCTAssertEqual(windowBackend.mutationCount, 1)

        windowBackend.setWindow(targetWin)
        let mcpSnap = try callClient(
            instanceId: "owo-mcp-seam-parity",
            call: ServiceCallParams(
                serviceId: "frame",
                action: "snap",
                arguments: ["zone": .string("right"), "window_id": .uint(202)]
            ),
            socketPath: hub.socketPath
        )
        XCTAssertEqual(windowBackend.mutationCount, 2)
        XCTAssertEqual(cliSnap, mcpSnap)
        let snappedBounds = try decodeFromJSONObject(ScreenRect.self, from: try XCTUnwrap(cliSnap["bounds"]?.objectValue))
        XCTAssertEqual(snappedBounds.width, 900)
        XCTAssertEqual(snappedBounds.x, 612)

        // 2. Parity for frame.window_focus (CLI vs MCP routed through windowBackend).
        windowBackend.setWindow(MockWindowBackend.defaultWindow, focused: true)
        let cliFocus = try callClient(
            instanceId: "owo-cli-seam-parity",
            call: ServiceCallParams(serviceId: "frame", action: "window_focus", arguments: ["window_id": .uint(202)]),
            socketPath: hub.socketPath
        )
        XCTAssertEqual(windowBackend.focusCount, 1)

        windowBackend.setWindow(MockWindowBackend.defaultWindow, focused: true)
        let mcpFocus = try callClient(
            instanceId: "owo-mcp-seam-parity",
            call: ServiceCallParams(serviceId: "frame", action: "window_focus", arguments: ["window_id": .uint(202)]),
            socketPath: hub.socketPath
        )
        XCTAssertEqual(windowBackend.focusCount, 2)
        XCTAssertEqual(cliFocus, mcpFocus)

        // 3. Parity for frame.click (CLI vs MCP routed through pure CGEvent inputBackend).
        let cliClick = try callClient(
            instanceId: "owo-cli-seam-parity",
            call: ServiceCallParams(
                serviceId: "frame",
                action: "click",
                arguments: ["x": .double(320), "y": .double(240), "clicks": .int(1)]
            ),
            socketPath: hub.socketPath
        )
        let mcpClick = try callClient(
            instanceId: "owo-mcp-seam-parity",
            call: ServiceCallParams(
                serviceId: "frame",
                action: "click",
                arguments: ["x": .double(320), "y": .double(240), "clicks": .int(1)]
            ),
            socketPath: hub.socketPath
        )
        XCTAssertEqual(cliClick, mcpClick)
        XCTAssertEqual(inputBackend.clicks.count, 2)
        XCTAssertEqual(windowBackend.windowsCallCount, 0)

        // 4. Rejected hub call causes strictly 0 mutations.
        hub.setRejectNextClientError(ErrorObject(code: .policyDenied, message: "denied"))
        XCTAssertThrowsError(try callClient(
            instanceId: "owo-cli-seam-parity",
            call: ServiceCallParams(serviceId: "frame", action: "window_focus", arguments: ["window_id": .uint(202)]),
            socketPath: hub.socketPath
        ))
        XCTAssertEqual(windowBackend.focusCount, 2)
        XCTAssertEqual(windowBackend.mutationCount, 2)
        XCTAssertEqual(inputBackend.clicks.count, 2)
    }

    private func callClient(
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
