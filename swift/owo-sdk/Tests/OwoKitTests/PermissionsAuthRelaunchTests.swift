import Foundation
import OwoCtlSwift
import XCTest
@testable import OwoKit

private enum TestReportError: Error {
    case transientFailure
}

final class PermissionsAuthRelaunchTests: XCTestCase {
    private func makeItem(
        id: String,
        required: Bool,
        status: PermissionStatusV1,
        requiresRestart: Bool = false,
        checkedAtUnixMs: UInt64 = 1_000,
        extensionStatus: String? = nil
    ) -> PermissionItemV1 {
        PermissionItemV1(
            id: id,
            label: id.capitalized,
            required: required,
            status: status,
            canPrompt: false,
            settingsUrl: "x-apple.systempreferences:com.apple.preference.security",
            requiresRestart: requiresRestart,
            watching: false,
            affects: ["test.ability"],
            checkedAtUnixMs: checkedAtUnixMs,
            extensionStatus: extensionStatus
        )
    }

    func testPermissionsSnapshotV1SchemaSummaryAndTimestampEquivalence() throws {
        let healthy1 = PermissionsSnapshotV1(
            serviceId: "macros",
            guiCapable: true,
            items: [
                makeItem(id: "accessibility", required: true, status: .granted, checkedAtUnixMs: 100),
                makeItem(id: "automation", required: false, status: .notDetermined, checkedAtUnixMs: 100),
            ]
        )
        let healthy2 = PermissionsSnapshotV1(
            serviceId: "macros",
            guiCapable: true,
            items: [
                makeItem(id: "accessibility", required: true, status: .granted, checkedAtUnixMs: 999),
                makeItem(id: "automation", required: false, status: .notDetermined, checkedAtUnixMs: 999),
            ]
        )

        XCTAssertEqual(healthy1.summaryState, .idle)
        XCTAssertTrue(healthy1.missingItems.isEmpty)
        XCTAssertTrue(healthy1.isEquivalentIgnoringTimestamps(to: healthy2))
        XCTAssertEqual(healthy1.item(id: "accessibility")?.status, .granted)

        let payload = try healthy1.toStatePayload()
        XCTAssertEqual(payload["schema_version"], .int(1))
        XCTAssertEqual(payload["service_id"], .string("macros"))
        XCTAssertEqual(payload["gui_capable"], .bool(true))
        let items = try XCTUnwrap(payload["items"]?.arrayValue)
        XCTAssertEqual(items.count, 2)
        // Optional extension_status must be omitted when nil.
        XCTAssertNil(items[0].objectValue?["extension_status"])

        // When required permission is denied or any item requires restart, summaryState becomes .alert.
        let restartNeeded = PermissionsSnapshotV1(
            serviceId: "macros",
            guiCapable: true,
            items: [
                makeItem(id: "accessibility", required: true, status: .granted),
                makeItem(id: "input_monitoring", required: false, status: .granted, requiresRestart: true),
            ]
        )
        XCTAssertEqual(restartNeeded.summaryState, .alert)
        XCTAssertEqual(restartNeeded.missingItems.map(\.id), ["input_monitoring"])
        XCTAssertFalse(healthy1.isEquivalentIgnoringTimestamps(to: restartNeeded))

        // Optional extension_status round-trips when populated (Speak camera_extension parity).
        let withExt = PermissionsSnapshotV1(
            serviceId: "speak",
            guiCapable: true,
            items: [
                makeItem(id: "camera_extension", required: false, status: .granted, extensionStatus: "active")
            ]
        )
        let extPayload = try withExt.toStatePayload()
        let extItems = try XCTUnwrap(extPayload["items"]?.arrayValue)
        XCTAssertEqual(extItems[0].objectValue?["extension_status"], .string("active"))
    }

    func testAuthPermReportOmitsCodeSigningAndOptionalNotDetermined() throws {
        let snapshot = PermissionsSnapshotV1(
            serviceId: "macros",
            guiCapable: true,
            items: [
                makeItem(id: "code_signing", required: true, status: .denied),
                makeItem(id: "accessibility", required: true, status: .granted),
                makeItem(id: "input_monitoring", required: true, status: .notDetermined),
                makeItem(id: "automation", required: false, status: .notDetermined),
                makeItem(id: "camera", required: false, status: .denied),
                makeItem(id: "camera_extension", required: false, status: .granted),
            ]
        )

        let args = AuthPermReport.arguments(
            bundleId: "dev.owo.macrosd",
            snapshot: snapshot,
            permissionId: { item in
                item.id == "camera_extension" ? nil : item.id
            }
        )

        // Exact owo-authd PermReportRequest keys only (deny_unknown_fields).
        XCTAssertEqual(Set(args.keys), Set(["bundle_id", "permissions"]))
        XCTAssertEqual(args["bundle_id"], .string("dev.owo.macrosd"))

        let entries = try XCTUnwrap(args["permissions"]?.arrayValue)
        let pairs: [(String, String)] = try entries.map { entry in
            let obj = try XCTUnwrap(entry.objectValue)
            XCTAssertEqual(Set(obj.keys), Set(["permission", "status"]))
            return (try XCTUnwrap(obj["permission"]?.stringValue), try XCTUnwrap(obj["status"]?.stringValue))
        }
        XCTAssertEqual(pairs.count, 3)
        XCTAssertEqual(pairs[0].0, "accessibility")
        XCTAssertEqual(pairs[0].1, "granted")
        XCTAssertEqual(pairs[1].0, "input_monitoring")
        XCTAssertEqual(pairs[1].1, "not_determined", "required .notDetermined must be preserved")
        XCTAssertEqual(pairs[2].0, "camera")
        XCTAssertEqual(pairs[2].1, "denied", "optional .denied must be preserved")
        XCTAssertFalse(pairs.contains(where: { $0.0 == "code_signing" }), "code_signing must be omitted")
        XCTAssertFalse(pairs.contains(where: { $0.0 == "automation" }), "optional .notDetermined must be omitted")
        XCTAssertFalse(pairs.contains(where: { $0.0 == "camera_extension" }), "nil-mapped non-TCC items must be omitted")
    }

    func testAuthPermReportLatchDeduplicationFailureRetryAndResetGeneration() throws {
        let latch = AuthPermReportLatch()
        var sentPayloads: [[String: JSONValue]] = []

        let snap1 = PermissionsSnapshotV1(
            serviceId: "macros",
            guiCapable: true,
            items: [
                makeItem(id: "accessibility", required: true, status: .granted, checkedAtUnixMs: 100),
                makeItem(id: "automation", required: false, status: .notDetermined, checkedAtUnixMs: 100),
            ]
        )

        // 1. First report sends and commits.
        let didSend1 = latch.reportIfChanged(bundleId: "dev.owo.macrosd", snapshot: snap1) { payload in
            sentPayloads.append(payload)
        }
        XCTAssertTrue(didSend1)
        XCTAssertEqual(sentPayloads.count, 1)

        // 2. Equivalent snapshot (different timestamp + added code_signing) is deduplicated.
        let snap1Same = PermissionsSnapshotV1(
            serviceId: "macros",
            guiCapable: true,
            items: [
                makeItem(id: "code_signing", required: true, status: .denied, checkedAtUnixMs: 200),
                makeItem(id: "accessibility", required: true, status: .granted, checkedAtUnixMs: 200),
                makeItem(id: "automation", required: false, status: .notDetermined, checkedAtUnixMs: 200),
            ]
        )
        let didSendDup = latch.reportIfChanged(bundleId: "dev.owo.macrosd", snapshot: snap1Same) { payload in
            sentPayloads.append(payload)
        }
        XCTAssertFalse(didSendDup)
        XCTAssertEqual(sentPayloads.count, 1)

        // 2b. Different bundleId with identical pairs is NOT suppressed.
        let otherBundle = try XCTUnwrap(latch.prepareIfChanged(bundleId: "dev.owo-workshop.owo-speak", snapshot: snap1Same))
        XCTAssertEqual(otherBundle.arguments["bundle_id"], .string("dev.owo-workshop.owo-speak"))

        // 3. Status change triggers send; if send throws, latch stays uncommitted so retry succeeds.
        let snap2 = PermissionsSnapshotV1(
            serviceId: "macros",
            guiCapable: true,
            items: [
                makeItem(id: "accessibility", required: true, status: .denied, checkedAtUnixMs: 300),
            ]
        )
        XCTAssertThrowsError(
            try latch.reportIfChanged(bundleId: "dev.owo.macrosd", snapshot: snap2) { _ in
                throw TestReportError.transientFailure
            }
        )
        let didRetrySend = latch.reportIfChanged(bundleId: "dev.owo.macrosd", snapshot: snap2) { payload in
            sentPayloads.append(payload)
        }
        XCTAssertTrue(didRetrySend)
        XCTAssertEqual(sentPayloads.count, 2)

        // 4. Out-of-order concurrent commit within same generation cannot overwrite newer committed state.
        let snap3 = PermissionsSnapshotV1(
            serviceId: "macros",
            guiCapable: true,
            items: [
                makeItem(id: "accessibility", required: true, status: .granted, checkedAtUnixMs: 400),
            ]
        )
        let snap4 = PermissionsSnapshotV1(
            serviceId: "macros",
            guiCapable: true,
            items: [
                makeItem(id: "accessibility", required: true, status: .restricted, checkedAtUnixMs: 500),
            ]
        )
        let olderPrepared = try XCTUnwrap(latch.prepareIfChanged(bundleId: "dev.owo.macrosd", snapshot: snap3))
        let newerPrepared = try XCTUnwrap(latch.prepareIfChanged(bundleId: "dev.owo.macrosd", snapshot: snap4))
        XCTAssertTrue(latch.markReported(newerPrepared.token))
        XCTAssertFalse(latch.markReported(olderPrepared.token), "older concurrent token must not regress newer committed state")
        XCTAssertEqual(latch.lastReportedPairs, [AuthPermReportPair(permission: "accessibility", status: .restricted)])

        // 5. Stale in-flight token prepared before reset() must be rejected by markReported(_:).
        let preparedBeforeReset = try XCTUnwrap(latch.prepareIfChanged(bundleId: "dev.owo.macrosd", snapshot: snap3))
        let genBefore = latch.currentGeneration
        latch.reset()
        XCTAssertEqual(latch.currentGeneration, genBefore &+ 1)
        XCTAssertFalse(latch.markReported(preparedBeforeReset.token), "stale token from before reset() must not commit")
        XCTAssertNil(latch.lastReportedPairs)

        // After reset(), even snap2 must be sent fresh.
        let didResendAfterReset = latch.reportIfChanged(bundleId: "dev.owo.macrosd", snapshot: snap2) { payload in
            sentPayloads.append(payload)
        }
        XCTAssertTrue(didResendAfterReset)
        XCTAssertEqual(sentPayloads.count, 3)
    }

    func testProcessRelauncherNonFocusStealingPositionalArgsAndLaunchdSupervision() {
        // 1. .app bundle default command: non-focus-stealing (-g), bounded wait, positional args, -psn_ filtered.
        let appCmd = ProcessRelauncher.planCommand(
            currentPid: 4242,
            bundlePath: "/Applications/OwO Macros's \"Test\".app",
            executablePath: "/Applications/OwO Macros.app/Contents/MacOS/owo-macrosd",
            processArguments: ["-psn_0_123", "--socket", "/tmp/custom.sock"]
        )
        XCTAssertEqual(appCmd.executablePath, "/bin/sh")
        XCTAssertEqual(Array(appCmd.arguments.prefix(3)), ["-c", appCmd.arguments[1], "_"])
        XCTAssertEqual(appCmd.arguments[3], "4242")
        XCTAssertEqual(appCmd.arguments[4], "/Applications/OwO Macros's \"Test\".app")
        XCTAssertEqual(Array(appCmd.arguments.dropFirst(5)), ["--socket", "/tmp/custom.sock"])
        XCTAssertTrue(appCmd.arguments[1].contains("-lt 100"), "wait loop must be bounded")
        XCTAssertTrue(appCmd.arguments[1].contains("kill -0 -- \"$pid\""), "kill must use -- separator")
        XCTAssertTrue(appCmd.arguments[1].contains("/usr/bin/open -g"), "relaunch must pass -g (non-focus-stealing)")
        XCTAssertFalse(appCmd.arguments[1].contains("4242"), "pid must be passed positionally")
        XCTAssertFalse(appCmd.arguments[1].contains("Test"), "bundle path must be passed positionally")

        // 2. .app bundle with empty args uses `-- "$app"` and `-g`.
        let noArgsCmd = ProcessRelauncher.planCommand(
            currentPid: 99,
            bundlePath: "/Applications/OwO Speak.app",
            executablePath: "/Applications/OwO Speak.app/Contents/MacOS/owo-speak",
            processArguments: ["-psn_0_999"]
        )
        XCTAssertTrue(noArgsCmd.arguments[1].contains("/usr/bin/open -g -- \"$app\""))
        XCTAssertEqual(noArgsCmd.arguments.count, 5)

        // 3. Relative or `-`-prefixed bundlePath is normalized with `./` to prevent option/URL injection.
        let dashBundleCmd = ProcessRelauncher.planCommand(
            currentPid: 99,
            bundlePath: "-evil.app",
            executablePath: "",
            processArguments: ["--flag"]
        )
        XCTAssertEqual(dashBundleCmd.arguments[4], "./-evil.app")

        // 4. Raw CLI binary uses `exec -- "$@"` with positional args (blocks `-l` option injection).
        let cliCmd = ProcessRelauncher.planCommand(
            currentPid: 123,
            bundlePath: nil,
            executablePath: "/usr/local/bin/owo-macrosd",
            processArguments: ["--standalone"]
        )
        XCTAssertTrue(cliCmd.arguments[1].contains("exec -- \"$@\""))
        XCTAssertEqual(Array(cliCmd.arguments.dropFirst(3)), ["123", "/usr/local/bin/owo-macrosd", "--standalone"])

        // 5. launchd supervision matches exact LAUNCH_JOB_LABEL or XPC_SERVICE_NAME, rejecting LaunchServices prefixes.
        XCTAssertTrue(ProcessRelauncher.isLaunchdSupervised(
            serviceLabel: "dev.owo.macrosd",
            environment: ["XPC_SERVICE_NAME": "dev.owo.macrosd"]
        ))
        XCTAssertFalse(ProcessRelauncher.isLaunchdSupervised(
            serviceLabel: "dev.owo.macrosd",
            environment: ["XPC_SERVICE_NAME": "application.dev.owo.macrosd.12345"]
        ))

        var launchdSpawned = false
        var launchdShutdown = false
        let launchdOk = ProcessRelauncher.relaunchCurrentProcess(
            serviceLabel: "dev.owo.macrosd",
            currentPid: 99,
            bundlePath: "/Applications/OwO Macros.app",
            executablePath: "/Applications/OwO Macros.app/Contents/MacOS/owo-macrosd",
            processArguments: [],
            environment: ["LAUNCH_JOB_LABEL": "dev.owo.macrosd"],
            spawn: { _ in launchdSpawned = true },
            initiateShutdown: { launchdShutdown = true }
        )
        XCTAssertTrue(launchdOk)
        XCTAssertFalse(launchdSpawned)
        XCTAssertTrue(launchdShutdown)

        // 6. Spawn failure returns false without invoking initiateShutdown.
        var failedShutdown = false
        let spawnFailed = ProcessRelauncher.relaunchCurrentProcess(
            serviceLabel: "dev.owo.macrosd",
            currentPid: 99,
            bundlePath: "/Applications/OwO Macros.app",
            executablePath: "/Applications/OwO Macros.app/Contents/MacOS/owo-macrosd",
            processArguments: [],
            environment: [:],
            spawn: { _ in throw TestReportError.transientFailure },
            initiateShutdown: { failedShutdown = true }
        )
        XCTAssertFalse(spawnFailed)
        XCTAssertFalse(failedShutdown)

        // 7. Invalid PID (<= 0) returns false without spawning or shutting down.
        var badPidShutdown = false
        XCTAssertFalse(
            ProcessRelauncher.relaunchCurrentProcess(
                serviceLabel: nil,
                currentPid: 0,
                bundlePath: "/Applications/OwO Macros.app",
                executablePath: "",
                processArguments: [],
                environment: [:],
                spawn: { _ in XCTFail("should not spawn for invalid pid") },
                initiateShutdown: { badPidShutdown = true }
            )
        )
        XCTAssertFalse(badPidShutdown)
    }

    func testOwoKitRemainsStrictlyNonFocusStealingAndZeroNetwork() throws {
        let owoKitDir = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent() // OwoKitTests
            .deletingLastPathComponent() // Tests
            .deletingLastPathComponent() // repo root
            .appendingPathComponent("Sources/OwoKit", isDirectory: true)
        let files = try FileManager.default.contentsOfDirectory(at: owoKitDir, includingPropertiesForKeys: nil)
            .filter { $0.pathExtension == "swift" }
        XCTAssertFalse(files.isEmpty)

        let forbiddenTokens = [
            "import AppKit",
            "NSApplication",
            "NSWorkspace",
            "AXIsProcessTrustedWithOptions",
            "IOHIDRequestAccess",
            "URLSession",
            "NWConnection",
            "import Network",
            "CFStreamCreatePairWithSocketToHost",
        ]
        // Ticket #586 puts TCC probing in OwoKit. The live adapter may prompt;
        // every OwoKit file still stays free of AppKit focus APIs and network.
        let tccPromptTokens: Set<String> = ["AXIsProcessTrustedWithOptions"]
        for file in files {
            let text = try String(contentsOf: file, encoding: .utf8)
            for token in forbiddenTokens {
                if file.lastPathComponent == "TccPermissionCoordinator.swift",
                   tccPromptTokens.contains(token) {
                    continue
                }
                XCTAssertFalse(
                    text.contains(token),
                    "\(file.lastPathComponent) must not contain forbidden focus/TCC/network token '\(token)'"
                )
            }
        }
    }
}
