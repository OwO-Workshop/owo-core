import Foundation
import XCTest
@testable import OwoKit

final class TccPermissionCoordinatorTests: XCTestCase {
    private func frameDescriptors() -> [TccPermissionCoordinator.Descriptor] {
        [
            .init(
                id: "accessibility",
                label: "Accessibility",
                required: true,
                settingsUrl: "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
                affects: ["frame.click", "frame.scroll"],
                requiresPostEvent: true
            ),
            .init(
                id: "screen_recording",
                label: "Screen Recording",
                required: false,
                settingsUrl: "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
                affects: ["frame.screenshot"],
                restartIfDeniedAfterRequest: true
            ),
        ]
    }

    func testCompoundAccessibilityDeniedWhenPostEventMissing() {
        let adapter = FakeTccOsAdapter(accessibilityTrusted: true, postEventTrusted: false)
        let coordinator = TccPermissionCoordinator(
            adapter: adapter,
            descriptors: frameDescriptors(),
            serviceId: "frame",
            bundleId: "dev.owo.frame",
            guiCapable: true
        )
        let snap = coordinator.currentSnapshot(nowMs: 1_000, nowUnixMs: 2_000)
        XCTAssertEqual(snap.item(id: "accessibility")?.status, .denied)
        XCTAssertFalse(coordinator.isGranted("accessibility"))
    }

    func testConcurrentAutoRequestsPromptOnce() {
        let adapter = FakeTccOsAdapter(accessibilityTrusted: false, postEventTrusted: false)
        let coordinator = TccPermissionCoordinator(
            adapter: adapter,
            descriptors: frameDescriptors(),
            serviceId: "frame",
            bundleId: "dev.owo.frame",
            guiCapable: true
        )
        let group = DispatchGroup()
        let queue = DispatchQueue(label: "tcc-concurrent", attributes: .concurrent)
        for _ in 0..<8 {
            group.enter()
            queue.async {
                _ = coordinator.requestPermission("accessibility", mode: "auto", nowMs: 1_000, nowUnixMs: 2_000)
                group.leave()
            }
        }
        XCTAssertEqual(group.wait(timeout: .now() + 2), .success)
        XCTAssertEqual(adapter.accessibilityPromptCount, 1)
        let second = coordinator.requestPermission("accessibility", mode: "auto", nowMs: 1_100, nowUnixMs: 2_100)
        XCTAssertEqual(second.actionTaken, "opened_settings")
        XCTAssertEqual(adapter.accessibilityPromptCount, 1)
    }

    func testRequiresRestartLatchesUntilGrant() {
        let adapter = FakeTccOsAdapter(screenRecordingTrusted: false)
        let coordinator = TccPermissionCoordinator(
            adapter: adapter,
            descriptors: frameDescriptors(),
            serviceId: "frame",
            bundleId: "dev.owo.frame",
            guiCapable: true
        )
        let prompted = coordinator.requestPermission("screen_recording", mode: "prompt", nowMs: 1_000, nowUnixMs: 2_000)
        XCTAssertTrue(prompted.requiresRestart)
        let snap = coordinator.currentSnapshot(nowMs: 1_000, nowUnixMs: 2_000)
        XCTAssertEqual(snap.item(id: "screen_recording")?.requiresRestart, true)
        adapter.screenRecordingTrusted = true
        let granted = coordinator.currentSnapshot(nowMs: 1_100, nowUnixMs: 2_100)
        XCTAssertEqual(granted.item(id: "screen_recording")?.requiresRestart, false)
        XCTAssertEqual(granted.item(id: "screen_recording")?.status, .granted)
    }

    func testWatchExpiresAfterTTL() {
        let adapter = FakeTccOsAdapter()
        let coordinator = TccPermissionCoordinator(
            adapter: adapter,
            descriptors: frameDescriptors(),
            serviceId: "frame",
            bundleId: "dev.owo.frame",
            guiCapable: false,
            watchTTLMs: 120_000
        )
        _ = coordinator.requestPermission("accessibility", mode: "auto", nowMs: 1_000, nowUnixMs: 2_000)
        XCTAssertEqual(coordinator.currentSnapshot(nowMs: 1_000, nowUnixMs: 2_000).item(id: "accessibility")?.watching, true)
        XCTAssertEqual(coordinator.currentSnapshot(nowMs: 121_001, nowUnixMs: 122_001).item(id: "accessibility")?.watching, false)
        XCTAssertEqual(coordinator.activeWatchCount, 0)
    }

    func testReconnectResetsAuthPermReportLatch() {
        let adapter = FakeTccOsAdapter(accessibilityTrusted: true, postEventTrusted: true, screenRecordingTrusted: true)
        let coordinator = TccPermissionCoordinator(
            adapter: adapter,
            descriptors: frameDescriptors(),
            serviceId: "frame",
            bundleId: "dev.owo.frame",
            guiCapable: false
        )
        let snap = coordinator.currentSnapshot(nowMs: 1_000, nowUnixMs: 2_000)
        let first = coordinator.prepareAuthPermReport(snapshot: snap)
        XCTAssertNotNil(first)
        XCTAssertTrue(coordinator.markAuthPermReported(first!.token))
        XCTAssertNil(coordinator.prepareAuthPermReport(snapshot: snap))
        coordinator.resetAuthPermReportLatch()
        XCTAssertNotNil(coordinator.prepareAuthPermReport(snapshot: snap))
    }
}
