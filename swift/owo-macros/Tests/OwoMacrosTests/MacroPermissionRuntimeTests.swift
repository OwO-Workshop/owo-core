import AppKit
import Foundation
import OwoKit
import XCTest
@testable import OwoCtlSwift
@testable import OwoMacros

/// Tier 1 / 3 / 4 checks for OwO-Workshop/owo-core#615.
final class MacroPermissionRuntimeTests: XCTestCase {
    func testMacOS15CachedDenialLatchesRequiresRestartAndStopsUnarmedTimer() {
        let adapter = FakeSystemTCCAdapter(
            accessibilityTrusted: true,
            inputMonitoring: .granted,
            automation: .granted
        )
        let arming = FakeMacroInputArmingPort()
        arming.hidStartError = HidKeypadError.inputMonitoringPermissionDenied
        let runtime = MacroPermissionRuntime(
            adapter: adapter,
            arming: arming,
            clock: ManualClock(initialMs: 1_000),
            guiCapable: true,
            hasHidSource: true
        )

        runtime.attemptArming()

        let snap = runtime.currentSnapshot()
        XCTAssertEqual(runtime.hidRequiresRestart, true)
        XCTAssertEqual(snap.item(for: .inputMonitoring)?.status, .granted)
        XCTAssertEqual(snap.item(for: .inputMonitoring)?.requiresRestart, true)
        XCTAssertFalse(arming.isUnarmedTimerActive, "unarmed timer must stop once requires_restart is latched")
        XCTAssertTrue(arming.isHotkeyArmed)
        XCTAssertFalse(arming.isHidArmed)
    }

    func testDaemonInputLoopSourceHasNoTccPolicySymbols() throws {
        let runner = try String(
            contentsOf: Self.packageRoot.appendingPathComponent("Sources/OwoMacros/Core/MacroDaemonRunner.swift"),
            encoding: .utf8
        )
        let loopSlice = Self.daemonInputLoopSlice(runner)
        XCTAssertFalse(loopSlice.contains("hidRequiresRestart"), "DaemonInputLoop must not own hidRequiresRestart")
        XCTAssertFalse(loopSlice.contains("NotificationCenter"), "DaemonInputLoop must not own TCC observers")
        XCTAssertFalse(loopSlice.contains("isAccessibilityTrusted"), "DaemonInputLoop must not probe Accessibility")
        XCTAssertFalse(loopSlice.contains("inputMonitoringAccessStatus"), "DaemonInputLoop must not probe Input Monitoring")
        XCTAssertFalse(runner.contains("setRearmHandler"), "circular setRearmHandler knot must be deleted")
        XCTAssertFalse(runner.contains("updateHidRequiresRestart"), "runner must not mirror hidRequiresRestart")
        XCTAssertFalse(runner.contains("onArmingPassCompleted"), "arming-pass callback knot must be deleted")
        XCTAssertFalse(runner.contains("AuthPermReportLatch"), "runner must not own a second auth.perm_report latch")
        XCTAssertFalse(runner.contains("authPermLatch"), "runner must drain MacroPermissionRuntime instead of a local latch")
    }

    func testPromptLatchDebounceAndSharedAdapterTruthAcrossSurfaces() throws {
        let clock = ManualClock(initialMs: 10_000)
        let adapter = FakeSystemTCCAdapter(
            accessibilityTrusted: false,
            inputMonitoring: .notDetermined,
            automation: .denied
        )
        let runtime = MacroPermissionRuntime(
            adapter: adapter,
            clock: clock,
            guiCapable: true
        )
        let host = ClosureMacroDispatcherHostPort()
        host.requestPermissionHandler = { perm, mode in
            runtime.requestPermission(permission: perm, mode: mode)
        }
        host.permissionsSnapshotHandler = { runtime.currentSnapshot() }
        host.trustStatusHandler = {
            (
                accessibility: adapter.isAccessibilityTrusted(),
                inputMonitoring: adapter.inputMonitoringStatus() == .granted
            )
        }
        let dispatcher = MacroDispatcher(clock: clock, sink: StandaloneControlPlaneSink(), host: host)

        let first = try dispatcher.handleServiceCall(
            action: "request_permission",
            arguments: ["permission": .string("accessibility"), "mode": .string("auto")]
        )
        XCTAssertEqual(first["action_taken"], .string("prompted"))
        XCTAssertEqual(adapter.accessibilityPromptCount, 1)

        clock.advance(ms: 1_000)
        _ = runtime.handleActionTimeMissingPermission(.accessibility)
        clock.advance(ms: 6_000)
        let retry = runtime.handleActionTimeMissingPermission(.accessibility)
        XCTAssertEqual(retry?.actionTaken, "rechecked")
        XCTAssertEqual(adapter.accessibilityPromptCount, 1, "Accessibility must prompt at most once")
        XCTAssertEqual(adapter.activateCount, 1, "only the explicit request may activate the app")

        let doctor = MacroDaemonRunner.doctorReport(
            tccAdapter: adapter,
            socketPath: "/tmp/owo-615-missing.sock",
            verifySocket: { _ in false }
        )
        XCTAssertEqual(doctor["accessibility_trusted"], .bool(false))
        XCTAssertEqual(doctor["input_monitoring_status"], .string("not_determined"))
        XCTAssertEqual(doctor["automation_status"], .string("denied"))

        let executor = SystemMacroActionExecutor(tccAdapter: adapter)
        XCTAssertEqual(executor.accessibilityTrustedForTests(), false)
        XCTAssertEqual(runtime.currentSnapshot().item(for: .automation)?.status, .denied)
        XCTAssertEqual(dispatcher.permissionsSnapshot()?.item(for: .automation)?.status, .denied)

        let dispatcherSource = try String(
            contentsOf: Self.packageRoot.appendingPathComponent("Sources/OwoMacros/Core/MacroDispatcher.swift"),
            encoding: .utf8
        )
        XCTAssertFalse(
            dispatcherSource.contains("watching: false,\n                    requiresRestart: false"),
            "divergent fallback request_permission builder must be deleted"
        )
        let studioBackend = try String(
            contentsOf: Self.packageRoot.appendingPathComponent("Sources/OwoMacros/UI/MacrosStudioBackend.swift"),
            encoding: .utf8
        )
        XCTAssertFalse(
            studioBackend.contains("x-apple.systempreferences:com.apple.preference.security?Privacy_"),
            "Studio must not duplicate Settings URLs"
        )
        XCTAssertFalse(studioBackend.contains("MacrosSystemSettingsPane"), "MacrosSystemSettingsPane must be deleted")
        XCTAssertFalse(studioBackend.contains("defaultOpenSystemSettings"), "Studio must not keep a second Settings opener")
        let inputTypes = try String(
            contentsOf: Self.packageRoot.appendingPathComponent("Sources/OwoMacros/Core/InputTypes.swift"),
            encoding: .utf8
        )
        let hidSource = try String(
            contentsOf: Self.packageRoot.appendingPathComponent("Sources/OwoMacros/Core/HidKeypadSource.swift"),
            encoding: .utf8
        )
        XCTAssertFalse(
            inputTypes.contains("CGEventTapHotkeySource: GlobalHotkeySource, MacroAccessibilityProbe"),
            "production hotkey source must not own TCC probe/prompt methods"
        )
        XCTAssertFalse(
            hidSource.contains("IOHIDManagerKeypadSource: HidKeypadSource, MacroInputMonitoringProbe"),
            "production HID source must not own TCC probe/prompt methods"
        )
        XCTAssertFalse(runnerContainsRearmAPI(), "runtime must not keep setRearmHandler")
    }

    func testWatchTTLExpiresAfter120Seconds() {
        let clock = ManualClock(initialMs: 1_000)
        let adapter = FakeSystemTCCAdapter(
            accessibilityTrusted: false,
            inputMonitoring: .denied,
            automation: .denied
        )
        let runtime = MacroPermissionRuntime(adapter: adapter, clock: clock, guiCapable: true)
        let result = runtime.requestPermission(permission: .accessibility, mode: .auto)
        XCTAssertEqual(result.watching, true)
        XCTAssertEqual(runtime.currentSnapshot().item(for: .accessibility)?.watching, true)
        clock.advance(ms: MacroPermissionRuntime.defaultWatchTTLMs)
        XCTAssertEqual(runtime.currentSnapshot().item(for: .accessibility)?.watching, false)
    }

    func testAuthPermReportReconnectReplayWithoutSockets() throws {
        let clock = ManualClock(initialMs: 5_000)
        let adapter = FakeSystemTCCAdapter(
            accessibilityTrusted: true,
            inputMonitoring: .granted,
            automation: .granted
        )
        let sink = FakeMacroPermissionOutboundSink()
        let runtime = MacroPermissionRuntime(
            adapter: adapter,
            clock: clock,
            guiCapable: false,
            outbound: sink
        )

        runtime.onAuthOnlineChanged(false)
        try runtime.drainPendingOutbound()
        XCTAssertEqual(sink.authReports.count, 0)

        runtime.onAuthOnlineChanged(true)
        try runtime.drainPendingOutbound()
        XCTAssertEqual(sink.authReports.count, 1, "exactly one auth.perm_report when auth comes online")

        try runtime.drainPendingOutbound()
        XCTAssertEqual(sink.authReports.count, 1, "unchanged snapshots must be deduplicated")

        runtime.onSessionReset()
        runtime.onAuthOnlineChanged(true)
        try runtime.drainPendingOutbound()
        XCTAssertEqual(sink.authReports.count, 2, "session reset must replay auth.perm_report once")

        adapter.accessibilityTrusted = false
        runtime.attemptArming()
        try runtime.drainPendingOutbound()
        XCTAssertEqual(sink.publishedSnapshots.last?.item(for: .accessibility)?.status, .denied)

        adapter.accessibilityTrusted = true
        runtime.attemptArming()
        try runtime.drainPendingOutbound()
        XCTAssertEqual(sink.publishedSnapshots.last?.item(for: .accessibility)?.status, .granted)
        XCTAssertGreaterThanOrEqual(sink.authReports.count, 3)
    }

    func testAuthPermReportRetriesAfterFailedSendWithoutDuplicatingSuccess() throws {
        let adapter = FakeSystemTCCAdapter(
            accessibilityTrusted: true,
            inputMonitoring: .granted,
            automation: .granted
        )
        let sink = FakeMacroPermissionOutboundSink()
        let runtime = MacroPermissionRuntime(
            adapter: adapter,
            clock: ManualClock(initialMs: 8_000),
            guiCapable: false,
            outbound: sink
        )

        runtime.onAuthOnlineChanged(true)
        sink.failNextReport = true
        XCTAssertThrowsError(try runtime.drainPendingOutbound())
        XCTAssertEqual(sink.authReports.count, 0, "failed send must not count as a delivered report")

        try runtime.drainPendingOutbound()
        XCTAssertEqual(sink.authReports.count, 1, "retry after a failed send must deliver exactly once")
        try runtime.drainPendingOutbound()
        XCTAssertEqual(sink.authReports.count, 1, "successful retry must stay deduplicated")
    }

    func testDiscardPendingSnapshotPreventsDuplicateStateTablePublish() throws {
        let sink = FakeMacroPermissionOutboundSink()
        let runtime = MacroPermissionRuntime(
            adapter: FakeSystemTCCAdapter(
                accessibilityTrusted: true,
                inputMonitoring: .granted,
                automation: .granted
            ),
            clock: ManualClock(initialMs: 1_000),
            outbound: sink
        )
        _ = runtime.refreshAndNotifyIfChanged(force: true)
        runtime.discardPendingSnapshot()
        try runtime.drainPendingOutbound()
        XCTAssertEqual(sink.publishedSnapshots.count, 0)
    }

    func testManualClockInterleavingKeepsSinglePromptAndConsistentReports() throws {
        let clock = ManualClock(initialMs: 20_000)
        let adapter = FakeSystemTCCAdapter(
            accessibilityTrusted: false,
            inputMonitoring: .denied,
            automation: .notDetermined
        )
        let arming = FakeMacroInputArmingPort()
        let sink = FakeMacroPermissionOutboundSink()
        let runtime = MacroPermissionRuntime(
            adapter: adapter,
            arming: arming,
            clock: clock,
            guiCapable: true,
            hasHidSource: true,
            outbound: sink
        )

        runtime.onAuthOnlineChanged(true)
        try runtime.drainPendingOutbound()
        _ = runtime.requestPermission(permission: MacroPermissionId.accessibility, mode: MacroPermissionRequestMode.auto)
        _ = runtime.requestPermission(permission: MacroPermissionId.accessibility, mode: MacroPermissionRequestMode.prompt)
        adapter.accessibilityTrusted = true
        runtime.attemptArming()
        try runtime.drainPendingOutbound()
        runtime.onSessionReset()
        runtime.onAuthOnlineChanged(false)
        runtime.onAuthOnlineChanged(true)
        try runtime.drainPendingOutbound()
        adapter.accessibilityTrusted = false
        runtime.attemptArming()
        try runtime.drainPendingOutbound()
        adapter.accessibilityTrusted = true
        runtime.attemptArming()
        try runtime.drainPendingOutbound()

        XCTAssertEqual(adapter.accessibilityPromptCount, 1)
        XCTAssertFalse(arming.leakedTimerAfterArmed)
        XCTAssertEqual(sink.publishedSnapshots.last?.item(for: .accessibility)?.status, .granted)
        XCTAssertGreaterThanOrEqual(sink.authReports.count, 2)
    }

    func testRequestPermissionFuzzFailsClosedAndKeepsPromptLatchMonotonic() throws {
        let clock = ManualClock(initialMs: 3_000)
        let adapter = FakeSystemTCCAdapter(
            accessibilityTrusted: false,
            inputMonitoring: .denied,
            automation: .denied
        )
        let runtime = MacroPermissionRuntime(adapter: adapter, clock: clock, guiCapable: true)
        let host = ClosureMacroDispatcherHostPort()
        host.requestPermissionHandler = { perm, mode in
            runtime.requestPermission(permission: perm, mode: mode)
        }
        let dispatcher = MacroDispatcher(clock: clock, sink: StandaloneControlPlaneSink(), host: host)

        let invalid: [[String: JSONValue]] = [
            ["permission": .string("camera")],
            ["permission": .int(1)],
            ["permission": .string("accessibility"), "mode": .string("bogus")],
            ["permission": .string("accessibility"), "mode": .bool(true)],
            ["permission": .string("accessibility"), "mode": .int(3)],
            [:],
        ]
        for arguments in invalid {
            XCTAssertThrowsError(try dispatcher.handleServiceCall(action: "request_permission", arguments: arguments))
        }
        XCTAssertEqual(adapter.accessibilityPromptCount, 0)

        for _ in 0..<8 {
            _ = try dispatcher.handleServiceCall(
                action: "request_permission",
                arguments: ["permission": .string("accessibility"), "mode": .string("auto")]
            )
        }
        XCTAssertEqual(adapter.accessibilityPromptCount, 1)
        XCTAssertEqual(runtime.currentSnapshot().item(for: .accessibility)?.canPrompt, false)
    }

    func testHeadlessRuntimeNeverPromptsOrOpensSettings() {
        let adapter = FakeSystemTCCAdapter(
            accessibilityTrusted: false,
            inputMonitoring: .notDetermined,
            automation: .denied
        )
        let runtime = MacroPermissionRuntime(adapter: adapter, clock: ManualClock(), guiCapable: false)
        let ax = runtime.requestPermission(permission: .accessibility, mode: .auto)
        let hid = runtime.requestPermission(permission: .inputMonitoring, mode: .auto)
        XCTAssertEqual(ax.actionTaken, "settings_url_returned")
        XCTAssertEqual(hid.actionTaken, "settings_url_returned")
        XCTAssertEqual(adapter.accessibilityPromptCount, 0)
        XCTAssertEqual(adapter.inputMonitoringPromptCount, 0)
        XCTAssertEqual(adapter.openedSettingsURLs, [])
    }

    private func runnerContainsRearmAPI() -> Bool {
        let runtime = (try? String(
            contentsOf: Self.packageRoot.appendingPathComponent("Sources/OwoMacros/Core/MacroPermissionRuntime.swift"),
            encoding: .utf8
        )) ?? ""
        let engine = (try? String(
            contentsOf: Self.packageRoot.appendingPathComponent("Sources/OwoMacros/Core/PermissionEngine.swift"),
            encoding: .utf8
        )) ?? ""
        return runtime.contains("setRearmHandler") || engine.contains("setRearmHandler") || engine.contains("onRearmRequested")
    }

    private static var packageRoot: URL {
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
    }

    private static func daemonInputLoopSlice(_ runner: String) -> String {
        guard let start = runner.range(of: "final class DaemonInputLoop") else { return runner }
        let rest = runner[start.lowerBound...]
        if let end = rest.range(of: "\npublic enum MacroDaemonRunner") ?? rest.range(of: "\nenum MacroDaemonRunner") {
            return String(rest[..<end.lowerBound])
        }
        return String(rest.prefix(12_000))
    }
}
