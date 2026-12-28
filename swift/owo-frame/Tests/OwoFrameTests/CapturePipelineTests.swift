import CoreGraphics
import Darwin
import Foundation
import ImageIO
import OwoCtlSwift
import OwoFrameCore
import XCTest
@testable import owo_frame

private final class SendableBox<Value: Sendable>: @unchecked Sendable {
    private let lock = NSLock()
    private var value: Value

    init(_ initial: Value) {
        self.value = initial
    }

    func set(_ newValue: Value) {
        lock.withLock { value = newValue }
    }

    func get() -> Value {
        lock.withLock { value }
    }
}

final class CapturePipelineTests: XCTestCase {
    // MARK: - Acceptance Criterion 1: Region Clipping, Real PNG Crop/Downscale & ManualFrameClock

    func testRegionClippingRealPNGDecodeAndClockTimestamp() throws {
        let tmpDir = makeTempDir(prefix: "owo-frame-cap-pipe")
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let clock = ManualFrameClock(initialMs: 1_000, initialUnixMs: 1_760_000_000_123)
        let permBackend = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true)
        let windowBackend = MockWindowBackend()
        let captureBackend = MockCaptureBackend(windowBackend: windowBackend)
        let controller = FrameController(
            windowBackend: windowBackend,
            captureBackend: captureBackend,
            captureDirectory: tmpDir,
            permissions: PermissionCoordinator(backend: permBackend, clock: clock, guiCapable: true),
            clock: clock
        )

        // 1. Partially overlapping region on primary 1512x982@2x display with max_dim: 200.
        let overlapRect = ScreenRect(x: 1200, y: 100, width: 600, height: 400)
        let reply = try controller.handleServiceCall(
            action: "screenshot",
            arguments: [
                "target": .string("region"),
                "rect": .object(try encodeToJSONObject(overlapRect)),
                "max_dim": .int(200),
            ]
        )
        let result = try decodeFromJSONObject(ScreenshotResult.self, from: reply)

        XCTAssertEqual(result.target, "region")
        XCTAssertEqual(result.screenId, 1)
        XCTAssertNil(result.windowId)
        XCTAssertEqual(result.boundsPoints, ScreenRect(x: 1200, y: 100, width: 312, height: 400))
        XCTAssertEqual(max(result.imageWidth, result.imageHeight), 200)
        XCTAssertEqual(result.imageHeight, 200)
        XCTAssertEqual(result.imageWidth, 156)
        XCTAssertTrue(
            URL(fileURLWithPath: result.path).lastPathComponent.contains("1760000000123"),
            "Expected ManualFrameClock timestamp 1760000000123 in filename \(result.path)"
        )
        try assertSecurePermissions(dir: tmpDir, filePath: result.path)
        try assertRealPNGMatchesMetadata(result)
        XCTAssertEqual(captureBackend.captureCount, 1)

        // 2. Exact display bounds region capture stays unclipped and uses advanced ManualFrameClock.
        clock.advance(byMs: 500)
        let exactRect = ScreenRect(x: 0, y: 0, width: 1512, height: 982)
        let exactReply = try controller.handleServiceCall(
            action: "screenshot",
            arguments: [
                "target": .string("region"),
                "rect": .object(try encodeToJSONObject(exactRect)),
            ]
        )
        let exactResult = try decodeFromJSONObject(ScreenshotResult.self, from: exactReply)
        XCTAssertEqual(exactResult.boundsPoints, exactRect)
        XCTAssertEqual(exactResult.imageWidth, 3024)
        XCTAssertEqual(exactResult.imageHeight, 1964)
        XCTAssertTrue(URL(fileURLWithPath: exactResult.path).lastPathComponent.contains("1760000000623"))
        try assertRealPNGMatchesMetadata(exactResult)
        XCTAssertEqual(captureBackend.captureCount, 2)

        // 3. Disjoint region must fail closed with FrameError.invalidArguments, 0 files written, 0 raw grabs.
        let filesBefore = try FileManager.default.contentsOfDirectory(atPath: tmpDir.path)
        let disjointRect = ScreenRect(x: 5000, y: 5000, width: 100, height: 100)
        XCTAssertThrowsError(try controller.handleServiceCall(
            action: "screenshot",
            arguments: [
                "target": .string("region"),
                "rect": .object(try encodeToJSONObject(disjointRect)),
            ]
        )) { err in
            guard case FrameError.invalidArguments = err else {
                XCTFail("Expected FrameError.invalidArguments, got \(err)")
                return
            }
        }
        let filesAfter = try FileManager.default.contentsOfDirectory(atPath: tmpDir.path)
        XCTAssertEqual(filesAfter.count, filesBefore.count, "Disjoint region capture must write 0 files")
        XCTAssertEqual(captureBackend.captureCount, 2, "Disjoint region capture must fail before OS pixel grab")
    }

    func testPixelCropExtractsExpectedRegionCoordinates() throws {
        // Create a 200x100 RGB image: left half red (255,0,0), right half green (0,255,0).
        let colorSpace = CGColorSpaceCreateDeviceRGB()
        let ctx = try XCTUnwrap(CGContext(
            data: nil,
            width: 200,
            height: 100,
            bitsPerComponent: 8,
            bytesPerRow: 0,
            space: colorSpace,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ))
        ctx.setFillColor(red: 1.0, green: 0.0, blue: 0.0, alpha: 1.0)
        ctx.fill(CGRect(x: 0, y: 0, width: 100, height: 100))
        ctx.setFillColor(red: 0.0, green: 1.0, blue: 0.0, alpha: 1.0)
        ctx.fill(CGRect(x: 100, y: 0, width: 100, height: 100))
        let fullImage = try XCTUnwrap(ctx.makeImage())

        let displayBounds = ScreenRect(x: 0, y: 0, width: 100, height: 50)
        let rightRegion = ScreenRect(x: 50, y: 0, width: 50, height: 50)
        let cropped = try FrameCapturePipeline.cropImage(
            fullImage,
            clippedBounds: rightRegion,
            displayBounds: displayBounds
        )
        XCTAssertEqual(cropped.width, 100)
        XCTAssertEqual(cropped.height, 100)

        // Read back the first pixel of the cropped image and verify it is green, not red.
        var pixel: [UInt8] = [0, 0, 0, 0]
        let sampleCtx = try XCTUnwrap(CGContext(
            data: &pixel,
            width: 1,
            height: 1,
            bitsPerComponent: 8,
            bytesPerRow: 4,
            space: colorSpace,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ))
        sampleCtx.draw(cropped, in: CGRect(x: 0, y: 0, width: 1, height: 1))
        XCTAssertLessThan(pixel[0], 10)
        XCTAssertGreaterThan(pixel[1], 240)
        XCTAssertLessThan(pixel[2], 10)
    }

    // MARK: - Acceptance Criterion 2: Canonical Offscreen Display Fallback & Default Window Rule

    func testOffscreenDisplayFallbackMatchesFrameGeometryAndDefaultWindowRule() throws {
        let tmpDir = makeTempDir(prefix: "owo-frame-cap-disp")
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let displays: [DisplayInfo] = [
            DisplayInfo(
                displayId: 1,
                name: "Primary",
                frame: ScreenRect(x: 0, y: 0, width: 1512, height: 982),
                visibleFrame: ScreenRect(x: 0, y: 38, width: 1512, height: 944),
                scale: 2.0,
                primary: true
            ),
            DisplayInfo(
                displayId: 2,
                name: "Secondary",
                frame: ScreenRect(x: 1512, y: 0, width: 1920, height: 1080),
                visibleFrame: ScreenRect(x: 1512, y: 25, width: 1920, height: 1055),
                scale: 1.0,
                primary: false
            ),
        ]

        // Window 501 is completely offscreen beyond the right edge of Secondary (nearest center = Display 2).
        // Window 502 straddles the boundary with more area on Secondary (Display 2).
        let offscreenNearSecondary = WindowInfo(
            windowId: 501,
            pid: 9001,
            app: "OffscreenApp",
            title: "Offscreen",
            bounds: ScreenRect(x: 3600, y: 200, width: 400, height: 300),
            screenId: 2,
            focused: false,
            resizable: true
        )
        let straddlingSecondary = WindowInfo(
            windowId: 502,
            pid: 9002,
            app: "StraddleApp",
            title: "Straddle",
            bounds: ScreenRect(x: 1450, y: 100, width: 500, height: 400),
            screenId: 2,
            focused: true,
            resizable: true
        )

        let windowBackend = MockWindowBackend(
            screens: displays,
            windows: [offscreenNearSecondary, straddlingSecondary],
            focusedWindowId: 502
        )
        let captureBackend = MockCaptureBackend(windowBackend: windowBackend)
        let permBackend = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true)
        let clock = ManualFrameClock(initialUnixMs: 1_760_000_111_000)
        let controller = FrameController(
            windowBackend: windowBackend,
            captureBackend: captureBackend,
            captureDirectory: tmpDir,
            permissions: PermissionCoordinator(backend: permBackend, clock: clock, guiCapable: true),
            clock: clock
        )

        // 1. Offscreen window nearest to Secondary resolves screen_id == 2 (matching FrameGeometry.displayContaining).
        let expectedOffscreenScreen = FrameGeometry.displayContaining(
            rect: offscreenNearSecondary.bounds,
            displays: displays
        )?.displayId
        XCTAssertEqual(expectedOffscreenScreen, 2)

        let offscreenReply = try controller.handleServiceCall(
            action: "screenshot",
            arguments: ["target": .string("window"), "window_id": .uint(501)]
        )
        let offscreenShot = try decodeFromJSONObject(ScreenshotResult.self, from: offscreenReply)
        XCTAssertEqual(offscreenShot.windowId, 501)
        XCTAssertEqual(offscreenShot.screenId, expectedOffscreenScreen)
        try assertRealPNGMatchesMetadata(offscreenShot)

        // 2. Omitted window_id with AX trusted picks focused window (502) and matches Secondary display.
        let defaultFocusedReply = try controller.handleServiceCall(
            action: "screenshot",
            arguments: ["target": .string("window")]
        )
        let defaultFocusedShot = try decodeFromJSONObject(ScreenshotResult.self, from: defaultFocusedReply)
        XCTAssertEqual(defaultFocusedShot.windowId, 502)
        XCTAssertEqual(
            defaultFocusedShot.screenId,
            FrameGeometry.displayContaining(rect: straddlingSecondary.bounds, displays: displays)?.displayId
        )

        // 3. Omitted window_id when AX is NOT trusted falls back deterministically to the first
        // on-screen layer-0 owned surface, skipping offscreen/non-layer-0/ownerless windows.
        permBackend.accessibilityTrusted = false
        captureBackend.setSurfacesOverride(CaptureSurfaceSnapshot(
            displays: displays,
            windows: [
                CaptureWindowSurface(windowId: 700, bounds: ScreenRect(x: 10, y: 10, width: 200, height: 200), isOnScreen: false, layer: 0, hasOwner: true),
                CaptureWindowSurface(windowId: 701, bounds: ScreenRect(x: 10, y: 10, width: 200, height: 200), isOnScreen: true, layer: 25, hasOwner: true),
                CaptureWindowSurface(windowId: 702, bounds: ScreenRect(x: 10, y: 10, width: 200, height: 200), isOnScreen: true, layer: 0, hasOwner: false),
                CaptureWindowSurface(windowId: 703, bounds: ScreenRect(x: 1600, y: 100, width: 320, height: 240), isOnScreen: true, layer: 0, hasOwner: true),
            ]
        ))
        let fallbackReply = try controller.handleServiceCall(
            action: "screenshot",
            arguments: ["target": .string("window")]
        )
        let fallbackShot = try decodeFromJSONObject(ScreenshotResult.self, from: fallbackReply)
        XCTAssertEqual(fallbackShot.windowId, 703)
        XCTAssertEqual(fallbackShot.screenId, 2)
    }

    // MARK: - Acceptance Criterion 3: Bounded Capture Timeout Protects Daemon Serve Loop

    func testBoundedCaptureTimeoutCancelsTaskAndKeepsDaemonServeLoopResponsive() throws {
        let hub = try MockOwodHub()
        hub.start()
        defer { hub.stop() }

        let tmpDir = makeTempDir(prefix: "owo-frame-cap-timeout")
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let permBackend = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true)
        let windowBackend = MockWindowBackend()
        let captureBackend = MockCaptureBackend(windowBackend: windowBackend)
        captureBackend.setHangUntilCancelled(true)

        // 1. Direct controller bounded timeout (150ms) returns FrameError.captureTimeout(.timeout),
        // cancels the stalled task, and writes 0 files.
        let directController = FrameController(
            windowBackend: windowBackend,
            captureBackend: captureBackend,
            captureDirectory: tmpDir,
            captureTimeoutMs: 150,
            permissions: PermissionCoordinator(backend: permBackend, guiCapable: true)
        )
        let directStart = Date()
        XCTAssertThrowsError(try directController.handleServiceCall(action: "screenshot", arguments: [:])) { err in
            XCTAssertEqual(err as? FrameError, .captureTimeout(timeoutMs: 150))
            XCTAssertEqual((err as? FrameError)?.errorCode, .timeout)
        }
        XCTAssertLessThan(Date().timeIntervalSince(directStart) * 1_000.0, 2_000.0)
        XCTAssertEqual(directController.inFlightCaptureCount, 0)

        // 2. Over isolated AF_UNIX FrameDaemonSession (30ms < MockOwodHub 100ms read timeout):
        // timed-out screenshot returns ErrorCode.timeout without wedging subsequent RPCs.
        let controller = FrameController(
            windowBackend: windowBackend,
            captureBackend: captureBackend,
            captureDirectory: tmpDir,
            captureTimeoutMs: 30,
            permissions: PermissionCoordinator(backend: permBackend, guiCapable: true)
        )
        let session = FrameDaemonSession(socketPath: hub.socketPath, controller: controller, standaloneFallback: false)
        let daemonDone = expectation(description: "daemon exited")
        let daemonThread = Thread {
            _ = session.run(pollIntervalMs: 5)
            daemonDone.fulfill()
        }
        daemonThread.start()
        defer { session.requestStop() }

        XCTAssertTrue(hub.waitForProductRegistration(timeoutSec: 3.0))

        let startedAt = Date()
        XCTAssertThrowsError(try callClientWithIdentity(
            instanceId: "owo-cli-timeout",
            call: ServiceCallParams(serviceId: "frame", action: "screenshot", arguments: [:]),
            socketPath: hub.socketPath
        )) { err in
            guard case OwoCtlError.remoteError(let obj) = err else {
                XCTFail("Expected OwoCtlError.remoteError(.timeout), got \(err)")
                return
            }
            XCTAssertEqual(obj.code, .timeout)
        }
        let elapsedMs = Date().timeIntervalSince(startedAt) * 1_000.0
        XCTAssertLessThan(elapsedMs, 2_000.0, "Timed-out screenshot hung for \(elapsedMs)ms")

        let writtenFiles = (try? FileManager.default.contentsOfDirectory(atPath: tmpDir.path)) ?? []
        XCTAssertEqual(writtenFiles.count, 0, "Timed-out capture must write 0 files")
        XCTAssertEqual(controller.inFlightCaptureCount, 0)

        // Wait briefly for the detached tasks to observe cancellation.
        let cancelDeadline = Date().addingTimeInterval(1.0)
        while captureBackend.cancelledCount < 2 && Date() < cancelDeadline {
            usleep(10_000)
        }
        XCTAssertEqual(captureBackend.cancelledCount, 2, "Stalled capture tasks should be cancelled on timeout")

        // 2. Subsequent frame.status and frame.snap on the SAME daemon loop succeed promptly.
        let statusReply = try callClientWithIdentity(
            instanceId: "owo-cli-after-timeout",
            call: ServiceCallParams(serviceId: "frame", action: "status"),
            socketPath: hub.socketPath
        )
        XCTAssertEqual(statusReply["service_id"], .string("frame"))
        XCTAssertEqual(statusReply["accessibility_trusted"], .bool(true))

        let snapReply = try callClientWithIdentity(
            instanceId: "owo-mcp-after-timeout",
            call: ServiceCallParams(serviceId: "frame", action: "snap", arguments: ["zone": .string("left")]),
            socketPath: hub.socketPath
        )
        XCTAssertEqual(snapReply["zone"], .string("left"))
        XCTAssertEqual(windowBackend.mutationCount, 1)

        session.requestStop()
        wait(for: [daemonDone], timeout: 3.0)
    }

    // MARK: - Acceptance Criterion 4: Drain Fencing & In-Flight Capture Accounting

    func testDrainFencingRejectsNewScreenshotsAndWaitsForInFlightCapture() throws {
        let tmpDir = makeTempDir(prefix: "owo-frame-cap-drain")
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        // Case A: Already draining -> fails closed before invoking captureBackend, 0 files written.
        do {
            let permBackend = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true)
            let windowBackend = MockWindowBackend()
            let captureBackend = MockCaptureBackend(windowBackend: windowBackend)
            let controller = FrameController(
                windowBackend: windowBackend,
                captureBackend: captureBackend,
                captureDirectory: tmpDir,
                permissions: PermissionCoordinator(backend: permBackend, guiCapable: true)
            )
            let drainReply = try controller.handleCommand(name: "update.drain", arguments: [:])
            XCTAssertEqual(drainReply["drained"], .bool(true))
            XCTAssertTrue(controller.isDraining)

            XCTAssertThrowsError(try controller.handleServiceCall(action: "screenshot", arguments: [:])) { err in
                XCTAssertEqual(err as? FrameError, .serviceDraining)
                XCTAssertEqual((err as? FrameError)?.errorCode, .unavailable)
            }
            XCTAssertEqual(captureBackend.captureCount, 0)
            XCTAssertEqual(controller.inFlightCaptureCount, 0)
            let files = (try? FileManager.default.contentsOfDirectory(atPath: tmpDir.path)) ?? []
            XCTAssertEqual(files.count, 0)
        }

        // Case B: In-flight capture running concurrently with update.drain.
        do {
            let permBackend = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true)
            let windowBackend = MockWindowBackend()
            let captureBackend = MockCaptureBackend(windowBackend: windowBackend)
            captureBackend.setDelayMs(150)

            let entered = DispatchSemaphore(value: 0)
            captureBackend.setOnCaptureEntered {
                entered.signal()
            }

            let controller = FrameController(
                windowBackend: windowBackend,
                captureBackend: captureBackend,
                captureDirectory: tmpDir,
                captureTimeoutMs: 2_000,
                permissions: PermissionCoordinator(backend: permBackend, guiCapable: true)
            )

            let inFlightFinished = expectation(description: "in-flight screenshot completed")
            let inFlightError = SendableBox<Error?>(nil)
            DispatchQueue.global(qos: .userInitiated).async {
                do {
                    _ = try controller.handleServiceCall(action: "screenshot", arguments: [:])
                } catch {
                    inFlightError.set(error)
                }
                inFlightFinished.fulfill()
            }

            XCTAssertEqual(entered.wait(timeout: .now() + 2.0), .success)
            XCTAssertEqual(controller.inFlightCaptureCount, 1)

            // Trigger update.drain while the first capture is active; it fences new captures
            // and waits for the active capture to settle.
            let drainDone = expectation(description: "update.drain completed")
            let drainObservedCountAfter = SendableBox<Int>(-1)
            DispatchQueue.global(qos: .userInitiated).async {
                _ = try? controller.handleCommand(name: "update.drain", arguments: [:])
                drainObservedCountAfter.set(controller.inFlightCaptureCount)
                drainDone.fulfill()
            }

            // Wait until _isDraining flips true, then prove a concurrent new screenshot fails closed.
            let flipDeadline = Date().addingTimeInterval(1.0)
            while !controller.isDraining && Date() < flipDeadline {
                usleep(5_000)
            }
            XCTAssertTrue(controller.isDraining)

            XCTAssertThrowsError(try controller.handleServiceCall(action: "screenshot", arguments: [:])) { err in
                XCTAssertEqual(err as? FrameError, .serviceDraining)
            }

            wait(for: [inFlightFinished, drainDone], timeout: 3.0)
            XCTAssertNil(inFlightError.get())
            XCTAssertEqual(drainObservedCountAfter.get(), 0)
            XCTAssertEqual(controller.inFlightCaptureCount, 0)
            XCTAssertEqual(captureBackend.captureCount, 1)
        }
    }

    // MARK: - Tier 5: Control Parity Across Direct Controller, CLI, and MCP Over Isolated AF_UNIX Hub

    func testScreenshotControlParityAcrossDirectControllerCliAndMcpViaIsolatedOwodHub() throws {
        let hub = try MockOwodHub()
        hub.start()
        defer { hub.stop() }

        let tmpDir = makeTempDir(prefix: "owo-frame-cap-parity")
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let clock = ManualFrameClock(initialMs: 1_000, initialUnixMs: 1_760_555_000_000)
        let permBackend = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true)
        let windowBackend = MockWindowBackend()
        let captureBackend = MockCaptureBackend(windowBackend: windowBackend)
        let controller = FrameController(
            windowBackend: windowBackend,
            captureBackend: captureBackend,
            captureDirectory: tmpDir,
            permissions: PermissionCoordinator(backend: permBackend, clock: clock, guiCapable: true),
            clock: clock
        )
        let session = FrameDaemonSession(socketPath: hub.socketPath, controller: controller, standaloneFallback: false)
        let daemonDone = expectation(description: "daemon stopped")
        let daemonThread = Thread {
            _ = session.run(pollIntervalMs: 10)
            daemonDone.fulfill()
        }
        daemonThread.start()
        defer { session.requestStop() }

        XCTAssertTrue(hub.waitForProductRegistration(timeoutSec: 3.0))

        let regionArgs: [String: JSONValue] = [
            "target": .string("region"),
            "rect": .object(try encodeToJSONObject(ScreenRect(x: 1200, y: 100, width: 600, height: 400))),
            "max_dim": .int(256),
        ]

        // 1. Direct controller surface.
        let directShot = try decodeFromJSONObject(
            ScreenshotResult.self,
            from: try controller.handleServiceCall(action: "screenshot", arguments: regionArgs)
        )
        // 2. CLI client surface via isolated owod socket.
        clock.advance(byMs: 10)
        let cliShot = try decodeFromJSONObject(
            ScreenshotResult.self,
            from: try callClientWithIdentity(
                instanceId: "owo-cli-screenshot-parity",
                call: ServiceCallParams(serviceId: "frame", action: "screenshot", arguments: regionArgs),
                socketPath: hub.socketPath
            )
        )
        // 3. MCP client surface via isolated owod socket.
        clock.advance(byMs: 10)
        let mcpShot = try decodeFromJSONObject(
            ScreenshotResult.self,
            from: try callClientWithIdentity(
                instanceId: "owo-mcp-screenshot-parity",
                call: ServiceCallParams(serviceId: "frame", action: "screenshot", arguments: regionArgs),
                socketPath: hub.socketPath
            )
        )

        let shots = [directShot, cliShot, mcpShot]
        for shot in shots {
            XCTAssertEqual(shot.target, "region")
            XCTAssertEqual(shot.screenId, 1)
            XCTAssertNil(shot.windowId)
            XCTAssertEqual(shot.boundsPoints, ScreenRect(x: 1200, y: 100, width: 312, height: 400))
            XCTAssertEqual(shot.imageWidth, directShot.imageWidth)
            XCTAssertEqual(shot.imageHeight, directShot.imageHeight)
            XCTAssertEqual(shot.backingScale, directShot.backingScale, accuracy: 0.0001)
            XCTAssertEqual(shot.effectiveScaleX, directShot.effectiveScaleX, accuracy: 0.0001)
            XCTAssertEqual(shot.effectiveScaleY, directShot.effectiveScaleY, accuracy: 0.0001)
            try assertSecurePermissions(dir: tmpDir, filePath: shot.path)
            try assertRealPNGMatchesMetadata(shot)

            // Verify pixel-to-global-point center round-trip matches clipped bounds center.
            let center = FrameGeometry.mapImagePixelToGlobalPoint(
                pixelX: Double(shot.imageWidth) / 2.0,
                pixelY: Double(shot.imageHeight) / 2.0,
                boundsPoints: shot.boundsPoints,
                imageWidth: shot.imageWidth,
                imageHeight: shot.imageHeight
            )
            XCTAssertEqual(center.x, shot.boundsPoints.midX, accuracy: 0.5)
            XCTAssertEqual(center.y, shot.boundsPoints.midY, accuracy: 0.5)
        }
        XCTAssertEqual(captureBackend.captureCount, 3)

        // Rejected disjoint calls over CLI and MCP produce 0 extra files and 0 raw captures.
        let disjointArgs: [String: JSONValue] = [
            "target": .string("region"),
            "rect": .object(try encodeToJSONObject(ScreenRect(x: 9000, y: 9000, width: 50, height: 50))),
        ]
        for clientId in ["owo-cli-disjoint", "owo-mcp-disjoint"] {
            XCTAssertThrowsError(try callClientWithIdentity(
                instanceId: clientId,
                call: ServiceCallParams(serviceId: "frame", action: "screenshot", arguments: disjointArgs),
                socketPath: hub.socketPath
            )) { err in
                guard case OwoCtlError.remoteError(let obj) = err else {
                    XCTFail("Expected remote invalidParams error, got \(err)")
                    return
                }
                XCTAssertEqual(obj.code, .invalidParams)
            }
        }
        XCTAssertEqual(captureBackend.captureCount, 3)
        let totalFiles = try FileManager.default.contentsOfDirectory(atPath: tmpDir.path)
        XCTAssertEqual(totalFiles.count, 3)

        session.requestStop()
        wait(for: [daemonDone], timeout: 3.0)
    }

    // MARK: - Sequoia -3801 & Backend Error Propagation

    func testSequoia3801ErrorPropagatesThroughPipelineAndNotifiesPermissions() {
        let tmpDir = makeTempDir(prefix: "owo-frame-cap-3801")
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let permBackend = MockPermissionBackend(accessibilityTrusted: true, screenRecordingTrusted: true)
        let windowBackend = MockWindowBackend()
        let captureBackend = MockCaptureBackend(windowBackend: windowBackend)
        captureBackend.setOnCaptureEntered {
            // Simulate Sequoia 30-day re-auth expiry detected when ScreenCaptureKit returns -3801.
            permBackend.screenRecordingTrusted = false
        }
        captureBackend.setInjectedError(.screenRecordingPermissionDenied)

        let stateChanged = SendableBox<Int>(0)
        let controller = FrameController(
            windowBackend: windowBackend,
            captureBackend: captureBackend,
            captureDirectory: tmpDir,
            permissions: PermissionCoordinator(backend: permBackend, guiCapable: true),
            onStateChanged: { stateChanged.set(stateChanged.get() + 1) }
        )

        XCTAssertThrowsError(try controller.handleServiceCall(action: "screenshot", arguments: [:])) { err in
            XCTAssertEqual(err as? FrameError, .screenRecordingPermissionDenied)
        }
        XCTAssertEqual(stateChanged.get(), 1)
        XCTAssertEqual(permBackend.srPromptCalls, 1)
        let files = (try? FileManager.default.contentsOfDirectory(atPath: tmpDir.path)) ?? []
        XCTAssertEqual(files.count, 0)

        let sequoiaErr = NSError(domain: "com.apple.ScreenCaptureKit.SCStreamErrorDomain", code: -3801)
        XCTAssertEqual(LiveScreenCaptureBackend.mapCaptureError(sequoiaErr), .screenRecordingPermissionDenied)
        let genericErr = NSError(domain: "test", code: 42, userInfo: [NSLocalizedDescriptionKey: "boom"])
        XCTAssertEqual(LiveScreenCaptureBackend.mapCaptureError(genericErr), .captureFailed("boom"))
    }

    // MARK: - Helpers

    private func makeTempDir(prefix: String) -> URL {
        URL(fileURLWithPath: "/tmp", isDirectory: true)
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
    }

    private func assertSecurePermissions(dir: URL, filePath: String) throws {
        var dirStat = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(dir.path, &dirStat), 0)
        XCTAssertEqual(dirStat.st_mode & S_IFMT, S_IFDIR)
        XCTAssertEqual(dirStat.st_mode & 0o777, 0o700)

        var fileStat = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(filePath, &fileStat), 0)
        XCTAssertEqual(fileStat.st_mode & S_IFMT, S_IFREG)
        XCTAssertEqual(fileStat.st_mode & 0o777, 0o600)
    }

    private func assertRealPNGMatchesMetadata(_ result: ScreenshotResult) throws {
        let pngData = try Data(contentsOf: URL(fileURLWithPath: result.path))
        let source = try XCTUnwrap(
            CGImageSourceCreateWithData(pngData as CFData, nil),
            "Captured PNG file is not decodable by ImageIO"
        )
        let image = try XCTUnwrap(
            CGImageSourceCreateImageAtIndex(source, 0, nil),
            "Failed to decode CGImage from captured PNG"
        )
        XCTAssertEqual(image.width, result.imageWidth)
        XCTAssertEqual(image.height, result.imageHeight)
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
