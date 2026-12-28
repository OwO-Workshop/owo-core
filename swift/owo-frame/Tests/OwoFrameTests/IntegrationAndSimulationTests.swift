import Foundation
import OwoCtlSwift
import OwoFrameCore
import XCTest
@testable import owo_frame

private struct DeterministicRng {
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

final class IntegrationAndSimulationTests: XCTestCase {
    // MARK: - Tier 2: Real AF_UNIX Mock Hub Integration

    func testDaemonSessionHandshakeRegisterServiceCallAndStatePublishOverUnixSocket() throws {
        let hub = try MockOwodHub()
        hub.start()
        defer { hub.stop() }

        let tmpDir = URL(fileURLWithPath: "/tmp", isDirectory: true)
            .appendingPathComponent("owo-frame-int-cap-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let permBackend = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true)
        let windowBackend = MockWindowBackend()
        let captureBackend = MockCaptureBackend(windowBackend: windowBackend)
        let inputBackend = MockInputBackend()
        let permissions = PermissionCoordinator(backend: permBackend, guiCapable: true)
        let controller = FrameController(
            windowBackend: windowBackend,
            captureBackend: captureBackend,
            inputBackend: inputBackend,
            captureDirectory: tmpDir,
            permissions: permissions
        )
        let session = FrameDaemonSession(socketPath: hub.socketPath, controller: controller, standaloneFallback: false)

        let daemonDone = expectation(description: "daemon exited cleanly")
        let daemonThread = Thread {
            _ = session.run(pollIntervalMs: 15)
            daemonDone.fulfill()
        }
        daemonThread.start()
        defer { session.requestStop() }

        XCTAssertTrue(hub.waitForProductRegistration(timeoutSec: 3.0), "Product failed to register with mock owod hub")
        XCTAssertTrue(hub.permReports.isEmpty, "Frame must skip auth.perm_report when discover shows auth offline")
        XCTAssertEqual(hub.registeredManifest?.commands.count, 15)
        XCTAssertEqual(hub.stateTable["status"]?.summaryState, .idle)
        XCTAssertEqual(hub.stateTable["permissions"]?.summaryState, .idle)
        XCTAssertNotNil(hub.stateTable["screens"])

        // Invoke read-only & mutating commands through real AF_UNIX client connection.
        let statusReply = try callFrameControl(
            ServiceCallParams(serviceId: "frame", action: "status"),
            socketPath: hub.socketPath
        )
        XCTAssertEqual(statusReply["service_id"], .string("frame"))
        XCTAssertEqual(statusReply["accessibility_trusted"], .bool(true))

        let snapReply = try callFrameControl(
            ServiceCallParams(serviceId: "frame", action: "snap", arguments: ["zone": .string("left")]),
            socketPath: hub.socketPath
        )
        XCTAssertEqual(snapReply["zone"], .string("left"))
        XCTAssertEqual(windowBackend.mutationCount, 1)

        let boundsReply = try callFrameControl(
            ServiceCallParams(
                serviceId: "frame",
                action: "window_set_bounds",
                arguments: [
                    "x": .double(50),
                    "y": .double(60),
                    "width": .double(800),
                    "height": .double(500),
                ]
            ),
            socketPath: hub.socketPath
        )
        let settledBounds = try decodeFromJSONObject(
            ScreenRect.self,
            from: try XCTUnwrap(boundsReply["bounds"]?.objectValue)
        )
        XCTAssertEqual(settledBounds, ScreenRect(x: 50, y: 60, width: 800, height: 500))
        XCTAssertEqual(windowBackend.mutationCount, 2)

        let shotReply = try callFrameControl(
            ServiceCallParams(
                serviceId: "frame",
                action: "screenshot",
                arguments: ["target": .string("screen"), "max_dim": .int(1568)]
            ),
            socketPath: hub.socketPath
        )
        let shot = try decodeFromJSONObject(ScreenshotResult.self, from: shotReply)
        XCTAssertEqual(shot.target, "screen")
        XCTAssertEqual(shot.imageWidth, 1568)
        XCTAssertTrue(FileManager.default.fileExists(atPath: shot.path))
        XCTAssertEqual(captureBackend.captureCount, 1)

        // Focus, arm agent input, click, and scroll over the real AF_UNIX socket.
        let focusReply = try callFrameControl(
            ServiceCallParams(serviceId: "frame", action: "window_focus", arguments: ["window_id": .uint(101)]),
            socketPath: hub.socketPath
        )
        XCTAssertEqual(focusReply["window_id"]?.uintValue, 101)
        XCTAssertEqual(windowBackend.focusCount, 1)

        let armReply = try callFrameControl(
            ServiceCallParams(serviceId: "frame", action: "set_agent_input", arguments: ["enabled": .bool(true)]),
            socketPath: hub.socketPath
        )
        XCTAssertEqual(armReply["agent_input_enabled"], .bool(true))
        XCTAssertEqual(hub.stateTable["status"]?.payload["agent_input_enabled"], .bool(true))

        let clickReply = try callFrameControl(
            ServiceCallParams(
                serviceId: "frame",
                action: "click",
                arguments: ["x": .double(320), "y": .double(240), "clicks": .int(2)]
            ),
            socketPath: hub.socketPath
        )
        XCTAssertEqual(clickReply["action"], .string("click"))
        XCTAssertEqual(inputBackend.clicks.count, 1)

        let scrollReply = try callFrameControl(
            ServiceCallParams(
                serviceId: "frame",
                action: "scroll",
                arguments: ["x": .double(320), "y": .double(240), "dy": .int(-90)]
            ),
            socketPath: hub.socketPath
        )
        XCTAssertEqual(scrollReply["action"], .string("scroll"))
        XCTAssertEqual(inputBackend.scrolls.count, 1)

        // Direct lifecycle/update RPCs.
        let prep = try hub.sendDirectProductRequest(method: "update.prepare")
        guard case .resOk(_, let prepObj) = prep else { return XCTFail("Expected resOk for update.prepare") }
        XCTAssertEqual(prepObj["ready"], .bool(true))

        let quit = try hub.sendDirectProductRequest(method: "lifecycle.quit")
        guard case .resOk(_, let quitObj) = quit else { return XCTFail("Expected resOk for lifecycle.quit") }
        XCTAssertEqual(quitObj["quitting"], .bool(true))

        wait(for: [daemonDone], timeout: 3.0)
    }

    func testBundleScriptPrintSigningPlan() throws {
        let repoRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let scriptPath = repoRoot.appendingPathComponent("scripts/bundle-app.sh").path

        let tmpDir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("owo-frame-sign-plan-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let fakeSecurity = tmpDir.appendingPathComponent("security")
        try """
        #!/usr/bin/env bash
        set -euo pipefail
        if [ "${1:-}" = "find-identity" ]; then
          printf '  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA "Apple Development: Test Signer (ABCDE12345)"\\n'
          exit 0
        fi
        exit 1
        """.write(to: fakeSecurity, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeSecurity.path)

        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/bash")
        proc.arguments = [scriptPath, "--print-signing-plan"]
        var env = ProcessInfo.processInfo.environment
        let basePath = env["PATH"] ?? "/usr/bin:/bin"
        env["PATH"] = "\(tmpDir.path):\(basePath)"
        env["OWO_CODESIGN_IDENTITY"] = "Apple Development: Test Signer (ABCDE12345)"
        env["OWO_TEAM_ID"] = "ABCDE12345"
        proc.environment = env

        let outPipe = Pipe()
        let errPipe = Pipe()
        proc.standardOutput = outPipe
        proc.standardError = errPipe
        try proc.run()
        proc.waitUntilExit()

        let stdout = String(data: outPipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
        let stderr = String(data: errPipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
        XCTAssertEqual(proc.terminationStatus, 0, "stderr: \(stderr)")
        XCTAssertTrue(stdout.contains("codesign"), stdout)
        XCTAssertTrue(stdout.contains("--sign "), stdout)
        XCTAssertTrue(stdout.contains("--options runtime"), stdout)
        XCTAssertTrue(stdout.contains("identifier \"dev.owo.frame\""), stdout)
        XCTAssertTrue(stdout.contains("1.2.840.113635.100.6.1.13"), stdout)
        XCTAssertTrue(stdout.contains("1.2.840.113635.100.6.1.2"), stdout)

        // Verify --sign appears before --options runtime (macOS 15.7 requirement).
        let signRange = try XCTUnwrap(stdout.range(of: "--sign "))
        let runtimeRange = try XCTUnwrap(stdout.range(of: "--options runtime"))
        XCTAssertLessThan(signRange.lowerBound, runtimeRange.lowerBound)
    }

    func testDaemonSessionReportsAuthPermWhenDiscoverShowsAuthOnline() throws {
        let hub = try MockOwodHub()
        hub.setAuthServiceOnline(true)
        hub.start()
        defer { hub.stop() }

        let permBackend = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true)
        let windowBackend = MockWindowBackend()
        let permissions = PermissionCoordinator(backend: permBackend, guiCapable: true)
        let controller = FrameController(
            windowBackend: windowBackend,
            captureBackend: MockCaptureBackend(windowBackend: windowBackend),
            inputBackend: MockInputBackend(),
            permissions: permissions
        )
        let session = FrameDaemonSession(socketPath: hub.socketPath, controller: controller, standaloneFallback: false)
        let daemonDone = expectation(description: "daemon exited cleanly")
        let daemonThread = Thread {
            _ = session.run(pollIntervalMs: 15)
            daemonDone.fulfill()
        }
        daemonThread.start()
        defer { session.requestStop() }

        XCTAssertTrue(hub.waitForProductRegistration(timeoutSec: 3.0), "Product failed to register with mock owod hub")
        let deadline = Date().addingTimeInterval(2.0)
        while Date() < deadline && hub.permReports.isEmpty {
            usleep(10_000)
        }
        XCTAssertEqual(hub.permReports.count, 1, "Frame must report once when auth is online")
        XCTAssertEqual(hub.permReports.first?["bundle_id"], .string("dev.owo.frame"))

        session.requestStop()
        wait(for: [daemonDone], timeout: 3.0)
    }

    func testAccessibilityTrustWatcherStopsTimerOnceTrusted() {
        let permBackend = MockPermissionBackend(accessibilityTrusted: false)
        let center = NotificationCenter()
        let flipped = expectation(description: "trust flipped to true")

        let watcher = AccessibilityTrustWatcher(
            isTrustedProvider: { permBackend.isAccessibilityTrusted() },
            onTrustChanged: { trusted in
                if trusted { flipped.fulfill() }
            },
            pollIntervalSec: 0.05,
            distributedCenter: center,
            appCenter: center
        )
        watcher.start()
        XCTAssertTrue(watcher.isPollingTimerActive, "Timer should be active while untrusted")

        permBackend.accessibilityTrusted = true
        center.post(name: AccessibilityTrustWatcher.accessibilityNotificationName, object: nil)
        wait(for: [flipped], timeout: 2.0)

        XCTAssertFalse(watcher.isPollingTimerActive, "Timer must cancel immediately once trusted for 0% idle CPU")
        watcher.stop()
    }

    func testAccessibilityTrustWatcherStopsTimerAfterWatchTTL() {
        let permBackend = MockPermissionBackend(accessibilityTrusted: false)
        let center = NotificationCenter()
        let watcher = AccessibilityTrustWatcher(
            isTrustedProvider: { permBackend.isAccessibilityTrusted() },
            onTrustChanged: { _ in },
            pollIntervalSec: 0.05,
            watchTTLMs: 80,
            distributedCenter: center,
            appCenter: center
        )
        watcher.start()
        XCTAssertTrue(watcher.isPollingTimerActive, "Timer should run while untrusted and inside watch TTL")
        let expired = expectation(description: "watch TTL elapsed")
        DispatchQueue.global().asyncAfter(deadline: .now() + .milliseconds(150)) {
            watcher.recheckNow()
            expired.fulfill()
        }
        wait(for: [expired], timeout: 1.0)
        XCTAssertFalse(watcher.isPollingTimerActive, "Timer must stop after watch TTL even if still untrusted")
        watcher.stop()
    }

    @MainActor
    func testStatusItemControllerPresentationAndMenuItems() {
        let controller = FrameStatusItemController(
            installStatusItem: false,
            accessibilityTrusted: true,
            hotkeyConflict: false,
        )
        XCTAssertTrue(controller.currentGlyphImage.isTemplate)
        XCTAssertEqual(controller.currentPresentation.statusTitle, "OwO Frame • Ready")
        let healthyTitles = controller.buildMenu().items.map(\.title)
        XCTAssertTrue(healthyTitles.contains("Left Half"))
        XCTAssertTrue(healthyTitles.contains("Right Half"))
        XCTAssertTrue(healthyTitles.contains("Maximize"))
        XCTAssertTrue(healthyTitles.contains("Top Half"))
        XCTAssertTrue(healthyTitles.contains("Bottom Half"))
        XCTAssertTrue(healthyTitles.contains("Allow Agent Input"))
        XCTAssertTrue(healthyTitles.contains("Quit OwO Frame"))
        XCTAssertFalse(healthyTitles.contains("Grant Accessibility…"))
        XCTAssertFalse(healthyTitles.contains("Retry Hotkeys"))

        let disabledAgentItem = controller.buildMenu().items.first { $0.title == "Allow Agent Input" }
        XCTAssertEqual(disabledAgentItem?.state, .off)

        var toggleCount = 0
        controller.onToggleAgentInput = { toggleCount += 1 }
        controller.triggerToggleAgentInput()
        XCTAssertEqual(toggleCount, 1)

        controller.apply(accessibilityTrusted: true, hotkeyConflict: false, agentInputEnabled: true)
        let enabledAgentItem = controller.buildMenu().items.first { $0.title == "Allow Agent Input" }
        XCTAssertEqual(enabledAgentItem?.state, .on)
        controller.triggerToggleAgentInput()
        XCTAssertEqual(toggleCount, 2)

        // Missing Accessibility shows amber dot (non-template) + 1-click fix item.
        controller.apply(accessibilityTrusted: false, hotkeyConflict: false)
        XCTAssertFalse(controller.currentGlyphImage.isTemplate)
        XCTAssertEqual(controller.currentPresentation.statusTitle, "Accessibility Required")
        XCTAssertTrue(controller.buildMenu().items.map(\.title).contains("Grant Accessibility…"))

        // Hotkey conflict shows amber dot + Retry Hotkeys item.
        controller.apply(accessibilityTrusted: true, hotkeyConflict: true)
        XCTAssertFalse(controller.currentGlyphImage.isTemplate)
        XCTAssertEqual(controller.currentPresentation.statusTitle, "Hotkey Conflict (Quit Rectangle Pro?)")
        XCTAssertTrue(controller.buildMenu().items.map(\.title).contains("Retry Hotkeys"))
    }

    // MARK: - Tier 3: Seeded Deterministic Multi-Monitor Simulation (35 topologies x 50 snaps)

    func testDeterministicMultiMonitorRapidSnapSimulation() throws {
        var rng = DeterministicRng(seed: 0x0F0F_2026_1222)
        let zones = SnapZone.allCases

        for topoIndex in 0..<35 {
            let monitorCount = rng.nextInt(in: 1...3)
            var displays: [DisplayInfo] = []
            var cursorX = -Double(rng.nextInt(in: 0...1)) * Double(rng.nextInt(in: 1280...2560))

            for idx in 0..<monitorCount {
                let w = Double(rng.nextInt(in: 1024...3840) | (idx % 2)) // mix even & odd widths
                let h = Double(rng.nextInt(in: 720...2160) | ((topoIndex + idx) % 2))
                let yOffset = idx == 0 ? 0.0 : Double(rng.nextInt(in: -600...400))
                let topInset = Double(rng.nextInt(in: 24...44))
                let dockSide = rng.nextInt(in: 0...3) // 0=none, 1=bottom, 2=left, 3=right
                let dockSize = Double(rng.nextInt(in: 48...88))

                var visX = cursorX
                let visY = yOffset + topInset
                var visW = w
                var visH = h - topInset
                switch dockSide {
                case 1: visH -= dockSize
                case 2: visX += dockSize; visW -= dockSize
                case 3: visW -= dockSize
                default: break
                }

                let frame = ScreenRect(x: cursorX, y: yOffset, width: w, height: h)
                let visible = ScreenRect(x: visX, y: visY, width: visW, height: visH)
                displays.append(DisplayInfo(
                    displayId: UInt32(idx + 1),
                    name: "Display-\(idx + 1)",
                    frame: frame,
                    visibleFrame: visible,
                    scale: idx == 0 ? 2.0 : 1.0,
                    primary: idx == 0
                ))
                cursorX += w
            }

            let minW = Double(rng.nextInt(in: 220...640))
            let minH = Double(rng.nextInt(in: 180...420))
            let startDisplay = displays[0]
            let startWindow = WindowInfo(
                windowId: 777,
                pid: 999,
                app: "SimTerm",
                title: "Sim-\(topoIndex)",
                bounds: ScreenRect(
                    x: startDisplay.visibleFrame.x + 20,
                    y: startDisplay.visibleFrame.y + 20,
                    width: 600,
                    height: 400
                ),
                screenId: startDisplay.displayId,
                focused: true,
                minSize: ScreenSize(width: minW, height: minH),
                resizable: true
            )

            let windowBackend = MockWindowBackend(screens: displays, windows: [startWindow], focusedWindowId: 777)
            if topoIndex % 3 == 0 {
                windowBackend.terminalCellSize = ScreenSize(width: 9, height: 18)
            }
            let controller = FrameController(
                windowBackend: windowBackend,
                permissions: PermissionCoordinator(backend: MockPermissionBackend(accessibilityTrusted: true))
            )

            var lastZone: SnapZone?
            var lastScreenId: UInt32?
            var lastSettled: ScreenRect?

            for _ in 0..<50 {
                let zone = zones[rng.nextInt(in: 0...(zones.count - 1))]
                let targetDisplay = displays[rng.nextInt(in: 0...(displays.count - 1))]

                let reply = try controller.handleServiceCall(
                    action: "snap",
                    arguments: [
                        "zone": .string(zone.rawValue),
                        "screen_id": .uint(UInt64(targetDisplay.displayId)),
                    ]
                )
                let settled = try decodeFromJSONObject(ScreenRect.self, from: try XCTUnwrap(reply["bounds"]?.objectValue))
                let vis = targetDisplay.visibleFrame

                XCTAssertTrue(settled.isFiniteAndValid, "Topology \(topoIndex) produced invalid rect \(settled)")
                XCTAssertTrue(settled.intersects(vis), "Settled rect \(settled) must intersect visibleFrame \(vis)")
                XCTAssertGreaterThanOrEqual(settled.x, vis.x - 0.5)
                XCTAssertGreaterThanOrEqual(settled.y, vis.y - 0.5)
                XCTAssertLessThanOrEqual(settled.maxX, vis.maxX + 0.5)
                XCTAssertLessThanOrEqual(settled.maxY, vis.maxY + 0.5)

                if windowBackend.terminalCellSize == nil {
                    XCTAssertGreaterThanOrEqual(settled.width, min(minW, vis.width) - 0.5)
                    XCTAssertGreaterThanOrEqual(settled.height, min(minH, vis.height) - 0.5)
                }

                // Idempotency invariant: repeating the same zone on the same screen yields identical bounds.
                if lastZone == zone && lastScreenId == targetDisplay.displayId, let prev = lastSettled {
                    XCTAssertEqual(settled, prev, "Repeat snap must be strictly idempotent")
                }
                lastZone = zone
                lastScreenId = targetDisplay.displayId
                lastSettled = settled
            }

            XCTAssertEqual(windowBackend.mutationCount, 50)
        }
    }

    // MARK: - Tier 3: Seeded Screenshot -> Pixel -> Click Roundtrip Simulation

    func testDeterministicScreenshotPixelToClickRoundtripSimulation() throws {
        let tmpDir = URL(fileURLWithPath: "/tmp", isDirectory: true)
            .appendingPathComponent("owo-frame-sim-cap-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        var rng = DeterministicRng(seed: 0xC00D_2026_CAFE)
        let displays: [DisplayInfo] = [
            DisplayInfo(
                displayId: 1,
                name: "Primary Retina",
                frame: ScreenRect(x: 0, y: 0, width: 1512, height: 982),
                visibleFrame: ScreenRect(x: 0, y: 38, width: 1512, height: 874),
                scale: 2.0,
                primary: true
            ),
            DisplayInfo(
                displayId: 2,
                name: "Left Negative Origin",
                frame: ScreenRect(x: -2560, y: -120, width: 2560, height: 1440),
                visibleFrame: ScreenRect(x: -2560, y: -95, width: 2560, height: 1415),
                scale: 2.0,
                primary: false
            ),
            DisplayInfo(
                displayId: 3,
                name: "Right 1x Monitor",
                frame: ScreenRect(x: 1512, y: 0, width: 1920, height: 1080),
                visibleFrame: ScreenRect(x: 1512, y: 25, width: 1920, height: 1055),
                scale: 1.0,
                primary: false
            ),
        ]

        let windowBackend = MockWindowBackend(screens: displays)
        let captureBackend = MockCaptureBackend(windowBackend: windowBackend)
        let inputBackend = MockInputBackend()
        let controller = FrameController(
            windowBackend: windowBackend,
            captureBackend: captureBackend,
            inputBackend: inputBackend,
            captureDirectory: tmpDir,
            agentInputEnabled: true,
            permissions: PermissionCoordinator(
                backend: MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true),
                guiCapable: true
            )
        )

        let maxDims: [Int?] = [nil, 1568, 1024, 640]
        var totalClicks = 0

        for display in displays {
            for maxDim in maxDims {
                var args: [String: JSONValue] = [
                    "target": .string("screen"),
                    "screen_id": .uint(UInt64(display.displayId)),
                ]
                if let maxDim {
                    args["max_dim"] = .int(Int64(maxDim))
                }
                let shotObj = try controller.handleServiceCall(action: "screenshot", arguments: args)
                let shot = try decodeFromJSONObject(ScreenshotResult.self, from: shotObj)
                XCTAssertEqual(shot.boundsPoints, display.frame)

                for _ in 0..<10 {
                    // Pick an exact logical target point on this display, project into captured image pixels,
                    // then invert back via FrameGeometry.mapImagePixelToGlobalPoint and click it.
                    let expectedX = display.frame.x + Double(rng.nextInt(in: 10...(Int(display.frame.width) - 10)))
                    let expectedY = display.frame.y + Double(rng.nextInt(in: 10...(Int(display.frame.height) - 10)))

                    let px = (expectedX - shot.boundsPoints.x) * shot.effectiveScaleX
                    let py = (expectedY - shot.boundsPoints.y) * shot.effectiveScaleY
                    let mapped = FrameGeometry.mapImagePixelToGlobalPoint(
                        pixelX: px,
                        pixelY: py,
                        boundsPoints: shot.boundsPoints,
                        imageWidth: shot.imageWidth,
                        imageHeight: shot.imageHeight
                    )

                    _ = try controller.handleServiceCall(
                        action: "click",
                        arguments: ["x": .double(mapped.x), "y": .double(mapped.y)]
                    )
                    totalClicks += 1

                    let recorded = try XCTUnwrap(inputBackend.clicks.last)
                    XCTAssertEqual(recorded.x, expectedX, accuracy: 0.5)
                    XCTAssertEqual(recorded.y, expectedY, accuracy: 0.5)
                }
            }
        }

        XCTAssertEqual(inputBackend.clicks.count, totalClicks)
        XCTAssertEqual(totalClicks, displays.count * maxDims.count * 10)
    }
}
