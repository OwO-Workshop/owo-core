import Foundation
import OwoCtlSwift
import OwoFrameCore
import OwoKit
import XCTest

final class GeometryAndPermissionsUnitTests: XCTestCase {
    // MARK: - Tier 1: Pure Geometry

    func testAppKitAndAXYFlipIsExactInvolutionAcrossMultiMonitor() {
        let primaryHeight = 982.0
        let samples: [ScreenRect] = [
            // Primary display (0, 0)
            ScreenRect(x: 0, y: 0, width: 1512, height: 982),
            // Primary visible frame with bottom Dock (70pt) + top notch menu bar (38pt)
            ScreenRect(x: 0, y: 70, width: 1512, height: 874),
            // External monitor to the left with negative X
            ScreenRect(x: -2560, y: 0, width: 2560, height: 1440),
            // External monitor stacked above primary (AppKit Y > primaryHeight -> AX Y < 0)
            ScreenRect(x: 0, y: 982, width: 1920, height: 1080),
            // External monitor below primary (AppKit Y < 0)
            ScreenRect(x: 200, y: -1080, width: 1920, height: 1080),
        ]

        for appKitRect in samples {
            let axRect = FrameGeometry.appKitRectToAXRect(appKitRect, primaryScreenHeight: primaryHeight)
            let roundTripped = FrameGeometry.axRectToAppKitRect(axRect, primaryScreenHeight: primaryHeight)
            XCTAssertEqual(roundTripped, appKitRect)
        }

        // Verify exact numeric values for notch + bottom dock on primary screen:
        let visibleAX = FrameGeometry.appKitRectToAXRect(
            ScreenRect(x: 0, y: 70, width: 1512, height: 874),
            primaryScreenHeight: 982
        )
        XCTAssertEqual(visibleAX, ScreenRect(x: 0, y: 38, width: 1512, height: 874))

        // Verify stacked monitor above primary maps to negative AX Y:
        let aboveAX = FrameGeometry.appKitRectToAXRect(
            ScreenRect(x: 0, y: 982, width: 1920, height: 1080),
            primaryScreenHeight: 982
        )
        XCTAssertEqual(aboveAX, ScreenRect(x: 0, y: -1080, width: 1920, height: 1080))
    }

    func testAllFiveZonesWithZeroGapsAcrossTopologies() {
        let topologies: [(name: String, visible: ScreenRect)] = [
            ("standard_1080p", ScreenRect(x: 0, y: 25, width: 1920, height: 1055)),
            ("notch_bottom_dock", ScreenRect(x: 0, y: 38, width: 1512, height: 874)),
            ("left_dock", ScreenRect(x: 68, y: 25, width: 2492, height: 1415)),
            ("right_dock", ScreenRect(x: 0, y: 25, width: 2492, height: 1415)),
            ("negative_left_monitor", ScreenRect(x: -2560, y: 25, width: 2560, height: 1415)),
            ("odd_dimensions", ScreenRect(x: -1441, y: -901, width: 1441, height: 901)),
        ]

        for (_, visible) in topologies {
            let left = FrameGeometry.targetFrame(zone: .left, visibleFrame: visible)
            let right = FrameGeometry.targetFrame(zone: .right, visibleFrame: visible)
            let top = FrameGeometry.targetFrame(zone: .top, visibleFrame: visible)
            let bottom = FrameGeometry.targetFrame(zone: .bottom, visibleFrame: visible)
            let maxRect = FrameGeometry.targetFrame(zone: .maximize, visibleFrame: visible)

            // Left + Right: 0 px gap, 0 px overlap, full coverage.
            XCTAssertEqual(left.x, visible.x)
            XCTAssertEqual(left.maxX, right.x)
            XCTAssertEqual(right.maxX, visible.maxX)
            XCTAssertEqual(left.width + right.width, visible.width)
            XCTAssertEqual(left.height, visible.height)
            XCTAssertEqual(right.height, visible.height)
            XCTAssertFalse(left.intersects(right))

            // Top + Bottom: 0 px gap, 0 px overlap, full coverage.
            XCTAssertEqual(top.y, visible.y)
            XCTAssertEqual(top.maxY, bottom.y)
            XCTAssertEqual(bottom.maxY, visible.maxY)
            XCTAssertEqual(top.height + bottom.height, visible.height)
            XCTAssertEqual(top.width, visible.width)
            XCTAssertEqual(bottom.width, visible.width)
            XCTAssertFalse(top.intersects(bottom))

            // Maximize equals exact visibleFrame.
            XCTAssertEqual(maxRect, visible)
        }
    }

    func testMinSizeClampingAndEdgeAnchoring() {
        let visible = ScreenRect(x: 100, y: 40, width: 1000, height: 600)
        let minSize = ScreenSize(width: 650, height: 420)

        let left = FrameGeometry.targetFrame(zone: .left, visibleFrame: visible, minSize: minSize)
        XCTAssertEqual(left, ScreenRect(x: 100, y: 40, width: 650, height: 600))

        // Right zone anchors to the right edge so it never spills outside visibleFrame.
        let right = FrameGeometry.targetFrame(zone: .right, visibleFrame: visible, minSize: minSize)
        XCTAssertEqual(right, ScreenRect(x: 450, y: 40, width: 650, height: 600))
        XCTAssertEqual(right.maxX, visible.maxX)

        // Bottom zone anchors to the bottom edge.
        let bottom = FrameGeometry.targetFrame(zone: .bottom, visibleFrame: visible, minSize: minSize)
        XCTAssertEqual(bottom, ScreenRect(x: 100, y: 220, width: 1000, height: 420))
        XCTAssertEqual(bottom.maxY, visible.maxY)

        // Oversized minSize clamps safely to visibleFrame.
        let huge = FrameGeometry.targetFrame(
            zone: .left,
            visibleFrame: visible,
            minSize: ScreenSize(width: 2400, height: 1500)
        )
        XCTAssertEqual(huge, visible)
    }

    func testTerminalCharacterGridSettledEdgeAlignment() {
        let visible = ScreenRect(x: 0, y: 38, width: 1512, height: 874)
        let requestedRight = FrameGeometry.targetFrame(zone: .right, visibleFrame: visible)
        // Terminal rounds width down by 7 pt (from 756 -> 749).
        let settledRight = ScreenRect(x: requestedRight.x, y: requestedRight.y, width: 749, height: 864)
        let alignedRight = FrameGeometry.alignSettledOrigin(
            zone: .right,
            requested: requestedRight,
            settled: settledRight,
            visibleFrame: visible
        )
        XCTAssertEqual(alignedRight, ScreenPoint(x: 1512 - 749, y: 38))

        let requestedBottom = FrameGeometry.targetFrame(zone: .bottom, visibleFrame: visible)
        let settledBottom = ScreenRect(x: requestedBottom.x, y: requestedBottom.y, width: 1500, height: 426)
        let alignedBottom = FrameGeometry.alignSettledOrigin(
            zone: .bottom,
            requested: requestedBottom,
            settled: settledBottom,
            visibleFrame: visible
        )
        XCTAssertEqual(alignedBottom, ScreenPoint(x: 0, y: (38 + 874) - 426))

        // Already flush -> returns nil (no redundant AXPosition write).
        let alreadyFlush = FrameGeometry.alignSettledOrigin(
            zone: .left,
            requested: FrameGeometry.targetFrame(zone: .left, visibleFrame: visible),
            settled: ScreenRect(x: 0, y: 38, width: 748, height: 864),
            visibleFrame: visible
        )
        XCTAssertNil(alreadyFlush)
    }

    func testImagePixelToGlobalPointInverseMath() {
        let bounds = ScreenRect(x: -1440, y: 25, width: 1440, height: 900)
        // Retina 2x capture (2880 x 1800)
        let topLeft = FrameGeometry.mapImagePixelToGlobalPoint(
            pixelX: 0, pixelY: 0, boundsPoints: bounds, imageWidth: 2880, imageHeight: 1800
        )
        XCTAssertEqual(topLeft, ScreenPoint(x: -1440, y: 25))

        let center = FrameGeometry.mapImagePixelToGlobalPoint(
            pixelX: 1440, pixelY: 900, boundsPoints: bounds, imageWidth: 2880, imageHeight: 1800
        )
        XCTAssertEqual(center, ScreenPoint(x: -720, y: 475))

        let bottomRight = FrameGeometry.mapImagePixelToGlobalPoint(
            pixelX: 2880, pixelY: 1800, boundsPoints: bounds, imageWidth: 2880, imageHeight: 1800
        )
        XCTAssertEqual(bottomRight, ScreenPoint(x: 0, y: 925))
    }

    // MARK: - Tier 1: Manifest, Component JSON & StateTable Bounds

    func testAbilityManifestAndComponentManifestValidation() throws {
        let manifest = FrameController.abilityManifest()
        try manifest.validate()

        let names = Set(manifest.commands.map(\.name))
        let expected: Set<String> = [
            "frame.status",
            "frame.screen_list",
            "frame.window_list",
            "frame.snap",
            "frame.window_set_bounds",
            "frame.screenshot",
            "frame.window_focus",
            "frame.click",
            "frame.scroll",
            "frame.set_agent_input",
            "frame.request_permission",
            "lifecycle.quit",
            "lifecycle.close_windows",
            "update.prepare",
            "update.drain",
        ]
        XCTAssertEqual(names, expected)

        for cmd in manifest.commands {
            XCTAssertTrue(isValidCommandName(cmd.name), "Command \(cmd.name) must match <service>.<snake_case>")
        }
        let snapSpec = try XCTUnwrap(manifest.commands.first { $0.name == "frame.snap" })
        XCTAssertEqual(snapSpec.riskTier, .write)
        XCTAssertTrue(snapSpec.idempotent)

        let screenshotSpec = try XCTUnwrap(manifest.commands.first { $0.name == "frame.screenshot" })
        XCTAssertEqual(screenshotSpec.riskTier, .readOnly)
        XCTAssertFalse(screenshotSpec.requiresApproval)
        XCTAssertFalse(screenshotSpec.idempotent)

        let focusSpec = try XCTUnwrap(manifest.commands.first { $0.name == "frame.window_focus" })
        XCTAssertEqual(focusSpec.riskTier, .write)
        XCTAssertFalse(focusSpec.requiresApproval)
        XCTAssertTrue(focusSpec.idempotent)

        let clickSpec = try XCTUnwrap(manifest.commands.first { $0.name == "frame.click" })
        XCTAssertEqual(clickSpec.riskTier, .privileged)
        XCTAssertTrue(clickSpec.requiresApproval)
        XCTAssertFalse(clickSpec.idempotent)

        let scrollSpec = try XCTUnwrap(manifest.commands.first { $0.name == "frame.scroll" })
        XCTAssertEqual(scrollSpec.riskTier, .privileged)
        XCTAssertTrue(scrollSpec.requiresApproval)
        XCTAssertFalse(scrollSpec.idempotent)

        let agentInputSpec = try XCTUnwrap(manifest.commands.first { $0.name == "frame.set_agent_input" })
        XCTAssertEqual(agentInputSpec.riskTier, .privileged)
        XCTAssertTrue(agentInputSpec.requiresApproval)
        XCTAssertTrue(agentInputSpec.idempotent)

        let reqPermSpec = try XCTUnwrap(manifest.commands.first { $0.name == "frame.request_permission" })
        XCTAssertEqual(reqPermSpec.riskTier, .privileged)

        // Validate repository owo-component.json with OwoCtlSwift's fail-closed validator.
        let repoRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let componentData = try Data(contentsOf: repoRoot.appendingPathComponent("owo-component.json"))
        let component = try ComponentManifest.loadAndValidate(data: componentData)
        XCTAssertEqual(component.schemaVersion, 2)
        XCTAssertEqual(component.serviceId, "frame")
        XCTAssertEqual(component.launch.bundleName, "OwO Frame.app")
        XCTAssertEqual(component.launch.executableRel, "Contents/MacOS/owo-frame")
        XCTAssertEqual(component.launch.label, "dev.owo.frame")

        // Verify all StateTable payloads pass validation (<= 4096 bytes each).
        let controller = FrameController(
            windowBackend: MockWindowBackend(),
            permissions: PermissionCoordinator(backend: MockPermissionBackend(), guiCapable: true)
        )
        for state in try controller.allStatePublishes() {
            try state.validate()
        }
    }

    // MARK: - Tier 1: PermissionCoordinator State Machine & 5s Debounce

    func testPermissionCoordinatorNeverPromptsOnStartupOrHeadless() {
        let backend = MockPermissionBackend(accessibilityTrusted: false, screenRecordingTrusted: false)
        let clock = ManualFrameClock(initialMs: 10_000)

        let headless = PermissionCoordinator(backend: backend, clock: clock, guiCapable: false)
        let snap = headless.currentSnapshot()
        XCTAssertEqual(snap.schemaVersion, 1)
        XCTAssertEqual(snap.serviceId, "frame")
        XCTAssertFalse(snap.guiCapable)
        XCTAssertEqual(snap.summaryState, .alert)
        XCTAssertEqual(snap.items.map(\.id), ["accessibility", "screen_recording"])
        XCTAssertEqual(snap.item(for: .accessibility)?.required, true)
        XCTAssertEqual(snap.item(for: .screenRecording)?.required, false)
        XCTAssertEqual(backend.promptCalls, 0)
        XCTAssertEqual(backend.openAXSettingsCalls, 0)

        // Headless request_permission returns settings_url_returned without prompting.
        let res = headless.requestPermission(permission: .accessibility, mode: .auto)
        XCTAssertEqual(res.actionTaken, "settings_url_returned")
        XCTAssertEqual(res.settingsUrl, FramePermissionId.accessibility.settingsURL)
        XCTAssertEqual(backend.promptCalls, 0)
        XCTAssertEqual(backend.openAXSettingsCalls, 0)
    }

    func testPermissionCoordinatorDebounceAndDeepLinkWhenDenied() {
        let backend = MockPermissionBackend(accessibilityTrusted: false, screenRecordingTrusted: false)
        let clock = ManualFrameClock(initialMs: 1_000)
        let coord = PermissionCoordinator(backend: backend, clock: clock, guiCapable: true)

        // First action-time request prompts Accessibility.
        let first = coord.handleActionTimeMissingPermission(.accessibility)
        XCTAssertEqual(first?.actionTaken, "prompted")
        XCTAssertEqual(backend.promptCalls, 1)
        XCTAssertEqual(backend.activateCalls, 1)
        XCTAssertEqual(backend.openAXSettingsCalls, 0)

        // Within 5s debounce -> suppressed (nil).
        clock.advance(byMs: 4_999)
        XCTAssertNil(coord.handleActionTimeMissingPermission(.accessibility))
        XCTAssertEqual(backend.promptCalls, 1)
        XCTAssertEqual(backend.openAXSettingsCalls, 0)

        // At >= 5s while still denied -> deep-links System Settings Accessibility pane.
        clock.advance(byMs: 1)
        let second = coord.handleActionTimeMissingPermission(.accessibility)
        XCTAssertEqual(second?.actionTaken, "opened_settings")
        XCTAssertEqual(second?.settingsUrl, "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        XCTAssertEqual(backend.openAXSettingsCalls, 1)

        // Once granted -> returns already_granted and summaryState returns to .idle.
        backend.accessibilityTrusted = true
        let third = coord.requestPermission(permission: .accessibility, mode: .auto)
        XCTAssertEqual(third.status, .granted)
        XCTAssertEqual(third.actionTaken, "already_granted")
        XCTAssertEqual(coord.currentSnapshot().summaryState, .idle)
    }

    // MARK: - Tier 1: CLI Options & Single-Instance Flock

    func testCLIOptionsParsingAndFlockSingleInstance() throws {
        XCTAssertEqual(
            try FrameCLIOptions.parse(["/Applications/OwO Frame.app/Contents/MacOS/owo-frame", "-psn_0_12345"]),
            .window(socketArg: nil)
        )
        XCTAssertEqual(
            try FrameCLIOptions.parse(["owo-frame", "--headless", "--socket", "${OWO_HOME}/global/run/owod.sock"]),
            .headless(socketArg: "${OWO_HOME}/global/run/owod.sock")
        )
        XCTAssertEqual(
            try FrameCLIOptions.parse(["owo-frame", "--doctor"]),
            .doctor(socketArg: nil)
        )
        XCTAssertEqual(
            try FrameCLIOptions.parse(["owo-frame", "--manifest"]),
            .manifest
        )
        XCTAssertThrowsError(try FrameCLIOptions.parse(["owo-frame", "--bogus"]))

        let expanded = FrameCLIOptions.expandSocketArg(
            "${OWO_HOME}/global/run/owod.sock",
            environment: ["OWO_HOME": "/tmp/owo-test-home"]
        )
        XCTAssertEqual(expanded, "/tmp/owo-test-home/global/run/owod.sock")

        // Single-instance 0600 flock guard.
        let lockDir = URL(fileURLWithPath: "/tmp", isDirectory: true)
            .appendingPathComponent("owo-frame-lock-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: lockDir) }
        let lockURL = lockDir.appendingPathComponent("frame.lock")

        let first = try InstanceLock.acquire(at: lockURL, pid: 12345)
        XCTAssertThrowsError(try InstanceLock.acquire(at: lockURL, pid: 12346)) { error in
            guard case InstanceLockError.alreadyRunning(let pid, _) = error else {
                return XCTFail("Expected alreadyRunning, got \(error)")
            }
            XCTAssertEqual(pid, 12345)
        }
        first.release()

        let second = try InstanceLock.acquire(at: lockURL, pid: 12346)
        second.release()

        // Ancestor symlink under products/ must fail closed (OwoKit.InstanceLock).
        let realParent = lockDir.appendingPathComponent("real-parent", isDirectory: true)
        try FileManager.default.createDirectory(at: realParent, withIntermediateDirectories: true)
        let linkedParent = lockDir.appendingPathComponent("linked-parent", isDirectory: true)
        try FileManager.default.createSymbolicLink(at: linkedParent, withDestinationURL: realParent)
        let linkedLock = linkedParent.appendingPathComponent("frame.lock")
        XCTAssertThrowsError(try InstanceLock.acquire(at: linkedLock, pid: 12347)) { error in
            guard case OwoCtlError.symlinkRefused = error else {
                return XCTFail("Expected symlinkRefused for ancestor symlink, got \(error)")
            }
        }
    }

    // MARK: - Tier 1: Screenshot Storage (0700/0600), Downscale Math & Coord Roundtrip

    func testScreenshotValidationSecureStorageAndCoordinateRoundtrip() throws {
        let tmpDir = URL(fileURLWithPath: "/tmp", isDirectory: true)
            .appendingPathComponent("owo-frame-cap-\(UUID().uuidString.prefix(8))", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let permBackend = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true)
        let windowBackend = MockWindowBackend()
        let captureBackend = MockCaptureBackend(windowBackend: windowBackend)
        let controller = FrameController(
            windowBackend: windowBackend,
            captureBackend: captureBackend,
            captureDirectory: tmpDir,
            permissions: PermissionCoordinator(backend: permBackend, guiCapable: true)
        )

        // 1. Native 2x screen capture (1512x982 -> 3024x1964) writes 0600 file in 0700 dir.
        let nativeObj = try controller.handleServiceCall(action: "screenshot", arguments: [:])
        let native = try decodeFromJSONObject(ScreenshotResult.self, from: nativeObj)
        XCTAssertEqual(native.target, "screen")
        XCTAssertEqual(native.imageWidth, 3024)
        XCTAssertEqual(native.imageHeight, 1964)
        XCTAssertEqual(native.backingScale, 2.0, accuracy: 0.001)
        XCTAssertEqual(native.effectiveScaleX, 2.0, accuracy: 0.001)
        XCTAssertEqual(native.effectiveScaleY, 2.0, accuracy: 0.001)

        var dirStat = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(tmpDir.path, &dirStat), 0)
        XCTAssertEqual(dirStat.st_mode & S_IFMT, S_IFDIR)
        XCTAssertEqual(dirStat.st_mode & 0o777, 0o700)

        var fileStat = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(native.path, &fileStat), 0)
        XCTAssertEqual(fileStat.st_mode & S_IFMT, S_IFREG)
        XCTAssertEqual(fileStat.st_mode & 0o777, 0o600)

        // 2. Downscaled capture (max_dim: 1568) preserves aspect ratio and maps pixels cleanly back to points.
        let scaledObj = try controller.handleServiceCall(
            action: "screenshot",
            arguments: ["target": .string("screen"), "max_dim": .int(1568)]
        )
        let scaled = try decodeFromJSONObject(ScreenshotResult.self, from: scaledObj)
        XCTAssertEqual(scaled.imageWidth, 1568)
        XCTAssertLessThan(scaled.imageHeight, scaled.imageWidth)
        let centerGlobal = FrameGeometry.mapImagePixelToGlobalPoint(
            pixelX: Double(scaled.imageWidth) / 2.0,
            pixelY: Double(scaled.imageHeight) / 2.0,
            boundsPoints: scaled.boundsPoints,
            imageWidth: scaled.imageWidth,
            imageHeight: scaled.imageHeight
        )
        XCTAssertEqual(centerGlobal.x, 756.0, accuracy: 0.5)
        XCTAssertEqual(centerGlobal.y, 491.0, accuracy: 0.5)

        // 3. Window & region captures.
        let winObj = try controller.handleServiceCall(
            action: "screenshot",
            arguments: ["target": .string("window"), "window_id": .uint(101)]
        )
        let winRes = try decodeFromJSONObject(ScreenshotResult.self, from: winObj)
        XCTAssertEqual(winRes.windowId, 101)
        XCTAssertEqual(winRes.boundsPoints, MockWindowBackend.defaultWindow.bounds)

        let regRect = ScreenRect(x: 100, y: 120, width: 400, height: 300)
        let regObj = try controller.handleServiceCall(
            action: "screenshot",
            arguments: [
                "target": .string("region"),
                "rect": .object(try encodeToJSONObject(regRect)),
            ]
        )
        let regRes = try decodeFromJSONObject(ScreenshotResult.self, from: regObj)
        XCTAssertEqual(regRes.target, "region")
        XCTAssertEqual(regRes.boundsPoints, regRect)
        XCTAssertEqual(captureBackend.captureCount, 4)

        // 4. Invalid screenshot arguments fail before capture.
        let badArgs: [[String: JSONValue]] = [
            ["target": .string("bogus")],
            ["target": .string("region")],
            ["target": .string("screen"), "window_id": .int(101)],
            ["target": .string("screen"), "max_dim": .int(0)],
            ["target": .string("region"), "rect": .object(["x": .double(0), "y": .double(0), "width": .double(-5), "height": .double(10)])],
        ]
        for args in badArgs {
            XCTAssertThrowsError(try controller.handleServiceCall(action: "screenshot", arguments: args))
        }
        XCTAssertEqual(captureBackend.captureCount, 4)

        // 5. Default capture dir respects OWO_HOME.
        let resolvedDir = FrameCaptureStorage.defaultCaptureDirectory(environment: ["OWO_HOME": "/tmp/custom-owo"])
        XCTAssertEqual(resolvedDir.path, "/tmp/custom-owo/global/captures")
    }

    // MARK: - Tier 1: Input Commands, Safety Gate Default & Validation

    func testInputCommandsSafetyGateDefaultFocusClickAndScroll() throws {
        let windowBackend = MockWindowBackend()
        let secondWin = WindowInfo(
            windowId: 202,
            pid: 5150,
            app: "Safari",
            title: "Docs",
            bounds: ScreenRect(x: 200, y: 120, width: 1000, height: 700),
            screenId: 1,
            focused: false,
            resizable: true
        )
        windowBackend.setWindow(secondWin)
        let inputBackend = MockInputBackend()
        let controller = FrameController(
            windowBackend: windowBackend,
            inputBackend: inputBackend,
            permissions: PermissionCoordinator(backend: MockPermissionBackend(accessibilityTrusted: true))
        )

        // Safety gate defaults to false and is published in frame.status.
        XCTAssertFalse(controller.agentInputEnabled)
        XCTAssertEqual(controller.statusPayload()["agent_input_enabled"], .bool(false))

        // window_focus works with Accessibility TCC even when agentInputEnabled == false.
        let focusByApp = try controller.handleServiceCall(action: "window_focus", arguments: ["app": .string("Safari")])
        XCTAssertEqual(focusByApp["window_id"], .uint(202))
        XCTAssertEqual(focusByApp["app"], .string("Safari"))
        XCTAssertEqual(windowBackend.focusCount, 1)

        let focusById = try controller.handleServiceCall(action: "window_focus", arguments: ["window_id": .uint(101)])
        XCTAssertEqual(focusById["window_id"], .uint(101))
        XCTAssertEqual(windowBackend.focusCount, 2)

        // click & scroll fail closed when agentInputEnabled == false.
        XCTAssertThrowsError(try controller.handleServiceCall(
            action: "click",
            arguments: ["x": .double(300), "y": .double(400)]
        )) { err in
            XCTAssertEqual(err as? FrameError, .agentInputDisabled)
            XCTAssertEqual((err as? FrameError)?.errorCode, .forbidden)
        }
        XCTAssertThrowsError(try controller.handleServiceCall(
            action: "scroll",
            arguments: ["x": .double(300), "y": .double(400), "dy": .int(-120)]
        )) { err in
            XCTAssertEqual(err as? FrameError, .agentInputDisabled)
            XCTAssertEqual((err as? FrameError)?.errorCode, .forbidden)
        }
        XCTAssertEqual(inputBackend.clicks.count, 0)
        XCTAssertEqual(inputBackend.scrolls.count, 0)

        // Arm via frame.set_agent_input(enabled: true).
        let armReply = try controller.handleServiceCall(action: "set_agent_input", arguments: ["enabled": .bool(true)])
        XCTAssertEqual(armReply["agent_input_enabled"], .bool(true))
        XCTAssertTrue(controller.agentInputEnabled)
        XCTAssertEqual(controller.statusPayload()["agent_input_enabled"], .bool(true))

        // Click with defaults and custom options.
        let clickObj = try controller.handleServiceCall(
            action: "click",
            arguments: [
                "x": .double(512.5),
                "y": .double(240.0),
                "button": .string("right"),
                "clicks": .int(2),
                "modifiers": .array([.string("command"), .string("shift")]),
                "restore_cursor": .bool(false),
            ]
        )
        let clickRes = try decodeFromJSONObject(InputActionResult.self, from: clickObj)
        XCTAssertEqual(clickRes.action, "click")
        XCTAssertEqual(clickRes.button, "right")
        XCTAssertEqual(clickRes.clicks, 2)
        XCTAssertEqual(clickRes.modifiers, ["command", "shift"])
        XCTAssertEqual(clickRes.restoreCursor, false)
        XCTAssertEqual(clickRes.reversible, false)
        XCTAssertEqual(inputBackend.clicks.count, 1)

        // Scroll with dx/dy.
        let scrollObj = try controller.handleServiceCall(
            action: "scroll",
            arguments: ["x": .double(600), "y": .double(300), "dx": .int(15), "dy": .int(-240)]
        )
        let scrollRes = try decodeFromJSONObject(InputActionResult.self, from: scrollObj)
        XCTAssertEqual(scrollRes.action, "scroll")
        XCTAssertEqual(scrollRes.dx, 15)
        XCTAssertEqual(scrollRes.dy, -240)
        XCTAssertEqual(inputBackend.scrolls.count, 1)

        // Disarm returns to fail-closed.
        _ = try controller.handleServiceCall(action: "set_agent_input", arguments: ["enabled": .bool(false)])
        XCTAssertFalse(controller.agentInputEnabled)
        XCTAssertThrowsError(try controller.handleServiceCall(
            action: "click",
            arguments: ["x": .double(100), "y": .double(100)]
        ))
        XCTAssertEqual(inputBackend.clicks.count, 1)
    }
}
