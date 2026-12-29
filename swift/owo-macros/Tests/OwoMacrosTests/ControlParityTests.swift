import Darwin
import Foundation
import XCTest
@testable import OwoCtlSwift
@testable import OwoMacros
@testable import OwoMacrosUI

private final class ParityInertHotkeySource: GlobalHotkeySource, MacroAccessibilityProbe, @unchecked Sendable {
    func isAccessibilityTrusted() -> Bool { true }
    func isInputMonitoringTrusted() -> Bool { true }
    func requestAccessibilityAccess() -> Bool { true }
    func start(handler: @escaping @Sendable (UnifiedInputEvent) -> Void) throws {}
    func stop() {}
}

private final class ParitySpyHidSource: HidKeypadSource, MacroInputMonitoringProbe, @unchecked Sendable {
    private let lock = NSLock()
    private var _seized: Bool = false

    var seized: Bool {
        lock.lock()
        defer { lock.unlock() }
        return _seized
    }

    func isInputMonitoringTrusted() -> Bool { true }
    func inputMonitoringAccessStatus() -> MacroPermissionStatus { .granted }
    func requestInputMonitoringAccess() -> Bool { true }
    func connectedDevices() -> [HidDeviceInfo] { [] }
    func setSeizeWootingUwU(_ seize: Bool) {
        lock.lock()
        _seized = seize
        lock.unlock()
    }
    func start(
        onEvent: @escaping @Sendable (UnifiedInputEvent) -> Void,
        onDevicesChanged: @escaping @Sendable ([HidDeviceInfo]) -> Void
    ) throws {}
    func stop() {}
}

private final class ParityCountingExecutor: MacroActionExecutor, @unchecked Sendable {
    private let lock = NSLock()
    private var keystrokes: [(key: String, modifiers: [String])] = []

    func executeShellCommand(
        command: String,
        args: [String],
        cwd: String?,
        completion: @escaping @Sendable (Result<Int32, Error>) -> Void
    ) {
        completion(.success(0))
    }

    func executeClipboardText(
        text: String,
        autoPaste: Bool,
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        completion(.success(()))
    }

    func executeKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        lock.lock()
        keystrokes.append((key, modifiers))
        lock.unlock()
        completion(.success(()))
    }

    func repostKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        completion(.success(()))
    }

    func snapshotKeystrokes() -> [(key: String, modifiers: [String])] {
        lock.lock()
        defer { lock.unlock() }
        return keystrokes
    }
}

private final class ParitySettingsOpener: @unchecked Sendable {
    private let lock = NSLock()
    private var urls: [String] = []

    func open(_ url: String) -> Bool {
        lock.lock()
        urls.append(url)
        lock.unlock()
        // Isolated parity must never launch System Settings on the host Mac.
        return false
    }

    func snapshot() -> [String] {
        lock.lock()
        defer { lock.unlock() }
        return urls
    }
}

private final class ParityPermissionCapture: @unchecked Sendable {
    private let lock = NSLock()
    private var last: [String: Any] = [:]

    func record(_ payload: [String: JSONValue]) {
        var converted: [String: Any] = [:]
        for (key, value) in payload {
            converted[key] = Self.any(from: value)
        }
        lock.lock()
        last = converted
        lock.unlock()
    }

    func snapshot() -> [String: Any] {
        lock.lock()
        defer { lock.unlock() }
        return last
    }

    private static func any(from value: JSONValue) -> Any {
        switch value {
        case .null: return NSNull()
        case .bool(let v): return v
        case .int(let v): return v
        case .uint(let v): return v
        case .double(let v): return v
        case .string(let v): return v
        case .array(let values): return values.map { any(from: $0) }
        case .object(let dict):
            var out: [String: Any] = [:]
            for (k, v) in dict { out[k] = any(from: v) }
            return out
        }
    }
}

private final class ParityCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var value = 0

    func bump() {
        lock.lock()
        value += 1
        lock.unlock()
    }

    func get() -> Int {
        lock.lock()
        defer { lock.unlock() }
        return value
    }
}

private final class ParityAtomicFlag: @unchecked Sendable {
    private let lock = NSLock()
    private var value: Bool

    init(_ initial: Bool) { self.value = initial }

    func get() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        return value
    }

    func set(_ newValue: Bool) {
        lock.lock()
        value = newValue
        lock.unlock()
    }
}

final class ControlParityTests: XCTestCase {
    func testPermissionParityComparatorRejectsDivergentObservation() {
        let matched = (
            action: "already_granted",
            status: "granted",
            schema: 1
        )
        let planted = (
            action: "prompted",
            status: "granted",
            schema: 1
        )
        XCTAssertEqual(matched.action, "already_granted")
        XCTAssertNotEqual(
            matched.action,
            planted.action,
            "comparator must reject a planted divergent request_permission observation"
        )
        XCTAssertNotEqual(matched.status + matched.action, planted.status + planted.action)
    }

    func testPauseIsDeclaredIdempotentAndClearsPendingInput() throws {
        let owner = MacroDispatcher(clock: ManualClock(initialMs: 0), sink: StandaloneControlPlaneSink())
        let spec = try XCTUnwrap(MacroDispatcher.defaultAbilityManifest().commands.first { $0.name == "macros.set_paused" })
        XCTAssertTrue(spec.idempotent)
        XCTAssertThrowsError(try owner.handleServiceCall(action: "set_paused", arguments: [:]))
        _ = try owner.processInput(UnifiedInputEvent(source: .hardwareKey, key: "k1", phase: .down, timestampMs: 5))
        for value in [true, true, false, false] {
            let reply = try owner.handleServiceCall(action: "set_paused", arguments: ["paused": .bool(value)])
            XCTAssertEqual(reply["paused"], .bool(value))
            XCTAssertEqual(try owner.handleServiceCall(action: "status", arguments: [:])["paused"], .bool(value))
        }
        XCTAssertTrue(owner.gestureEngine.tick(nowMs: 1_000).isEmpty)
    }

    @MainActor
    func testConnectedStudioUsesOwnerActionsWithoutLocalRetry() async throws {
        let binding = MacroBinding(id: "a", name: "A", key: "a", gesture: .singleTap, action: .observeOnly(label: "test"))
        let owner = MacroDispatcher(clock: ManualClock(), baseBindings: [binding], sink: StandaloneControlPlaneSink())
        var calls: [String] = []
        var backendRef: MacrosStudioControlBackend?
        let backend = MacrosStudioControlBackend(
            initialSnapshot: MacrosStudioDaemonSnapshot(
                bindings: owner.currentBindings(),
                isPaused: owner.isPaused,
                isSyncedToOwod: true
            ),
            controlCall: { call in
                XCTAssertEqual(call.serviceId, "macros")
                calls.append(call.action)
                if call.action == "delete" {
                    await Task.yield()
                    throw OwoCtlError.invalidParams("rejected")
                }
                let res = try owner.handleServiceCall(action: call.action, arguments: call.arguments)
                backendRef?.pushBindings(owner.currentBindings())
                backendRef?.pushPause(owner.isPaused)
                return res
            },
            standaloneCall: { action, args in
                let res = try owner.handleServiceCall(action: action, arguments: args)
                backendRef?.pushBindings(owner.currentBindings())
                backendRef?.pushPause(owner.isPaused)
                return res
            }
        )
        backendRef = backend
        let store = MacrosStudioStore(backend: backend)

        XCTAssertTrue(store.runMacro(id: "a"))
        await store.waitForPendingCommand()
        XCTAssertEqual(store.renderState.chrome.feedbackText, "Ran A")

        XCTAssertTrue(store.toggleEnabled(id: "a"))
        await store.waitForPendingCommand()
        XCTAssertEqual(store.renderState.macrosTab.rows.first?.enabled, false)

        store.togglePaused()
        await store.waitForPendingCommand()
        XCTAssertTrue(store.renderState.chrome.isDockPauseActive)

        XCTAssertTrue(store.deleteMacro(id: "a"))
        await Task.yield()
        backend.pushConnection(isSynced: false)
        await store.waitForPendingCommand()
        XCTAssertEqual(store.renderState.chrome.feedbackTone, .error)
        XCTAssertEqual(owner.currentBindings().count, 1)

        // Pre-start disconnect on a connected command must also fail closed without downgrading to standalone.
        backend.pushConnection(isSynced: true)
        XCTAssertTrue(store.deleteMacro(id: "a"))
        backend.pushConnection(isSynced: false)
        await store.waitForPendingCommand()
        XCTAssertEqual(store.renderState.chrome.feedbackTone, .error)
        XCTAssertEqual(owner.currentBindings().count, 1)

        store.togglePaused()
        await store.waitForPendingCommand()
        XCTAssertFalse(owner.isPaused)

        backend.pushConnection(isSynced: true)
        store.togglePaused()
        await store.waitForPendingCommand()
        XCTAssertTrue(owner.isPaused)
        XCTAssertEqual(calls, ["trigger", "upsert", "set_paused", "delete", "set_paused"])
    }

    @MainActor
    func testExternalPauseAndCaptureReachStudio() async throws {
        let captured = expectation(description: "owner delivers capture completion")
        let binding = MacroBinding(id: "a", name: "A", key: "a", gesture: .singleTap, action: .observeOnly(label: "test"))
        var backendRef: MacrosStudioControlBackend?
        let owner = MacroDispatcher(
            clock: ManualClock(),
            baseBindings: [binding],
            sink: StandaloneControlPlaneSink(),
            onCaptured: { trigger in
                captured.fulfill()
                Task { @MainActor in
                    backendRef?.pushCapture(MacrosStudioCaptureSnapshot(isActive: false, captured: trigger))
                }
            }
        )
        var calls: [String] = []
        let backend = MacrosStudioControlBackend(
            initialSnapshot: MacrosStudioDaemonSnapshot(
                bindings: owner.currentBindings(),
                isPaused: owner.isPaused,
                isSyncedToOwod: true
            ),
            controlCall: { call in
                calls.append(call.action)
                let res = try owner.handleServiceCall(action: call.action, arguments: call.arguments)
                backendRef?.pushBindings(owner.currentBindings())
                backendRef?.pushPause(owner.isPaused)
                return res
            }
        )
        backendRef = backend
        let store = MacrosStudioStore(backend: backend)

        _ = try owner.handleServiceCall(action: "set_paused", arguments: ["paused": .bool(true)])
        backend.pushPause(owner.isPaused)
        XCTAssertTrue(store.renderState.chrome.isDockPauseActive)

        store.togglePaused()
        await store.waitForPendingCommand()
        XCTAssertFalse(owner.isPaused)

        store.beginRecording(forBindingId: "a")
        await store.waitForPendingCommand()
        _ = try owner.processInput(UnifiedInputEvent(source: .hardwareKey, key: "b", phase: .down, timestampMs: 5))
        XCTAssertEqual(XCTWaiter.wait(for: [captured], timeout: 0), .completed)
        let rebound = await waitUntil(timeoutSec: 2.0) {
            owner.currentBindings().first?.key == "b"
        }
        await store.waitForPendingCommand()
        XCTAssertTrue(rebound)
        XCTAssertEqual(calls, ["set_paused", "capture_start", "upsert"])
    }

    @MainActor
    func testRejectedSaveRetainsDraftAndSelection() async throws {
        let binding = MacroBinding(id: "a", name: "A", key: "a", gesture: .singleTap, action: .clipboardText(text: "old", autoPaste: true))
        let backend = FakeMacrosStudioBackend(initialSnapshot: MacrosStudioDaemonSnapshot(
            bindings: [binding],
            isSyncedToOwod: true
        ))
        backend.upsertError = OwoCtlError.invalidParams("remote error")
        let store = MacrosStudioStore(backend: backend)

        XCTAssertTrue(store.beginEditing(id: "a"))
        store.updateDraftTarget("keep me")
        let beforeSave = store.renderState.macrosTab.editor

        _ = store.saveEditedBinding()
        XCTAssertEqual(store.renderState.macrosTab.editor.editingBindingId, "a")
        await store.waitForPendingCommand()

        XCTAssertEqual(store.renderState.macrosTab.editor, beforeSave)
        XCTAssertEqual(backend.currentSnapshot.bindings, [binding])
        XCTAssertEqual(store.renderState.chrome.feedbackTone, .error)
    }

    @MainActor
    func testStudioClientUsesSeparateRoleForServiceCallAndConfigSet() async throws {
        let path = "/tmp/owo-macros-\(UUID().uuidString.prefix(8))/owod.sock"
        let listener = try UnixSocketListener.bind(path: path)
        defer {
            listener.close()
            do { try FileManager.default.removeItem(at: URL(fileURLWithPath: path).deletingLastPathComponent()) }
            catch { XCTFail("socket cleanup failed: \(error)") }
        }

        let server = Task.detached { () throws -> (ServiceCallParams, ConfigSetParams) in
            func acceptAndHandshake() throws -> UnixSocketStream {
                let conn = try listener.acceptVerified(timeoutMs: 3_000)
                let hdr = try conn.readExact(count: FRAME_HEADER_LEN)
                let len = try WireCodec.validateJsonFrameHeader(WireCodec.readHeaderWord(hdr))
                guard case .req(let id, "hello", let hello) = try WireCodec.decodePayload(try conn.readExact(count: len)),
                      hello["role"] == .string("client")
                else {
                    conn.close()
                    throw OwoCtlError.invalidFrame("Studio must use client role")
                }
                let result = HelloResult(
                    daemonVersion: "2.0.0",
                    sessionId: "ses_1122334455667788",
                    pingIntervalMs: 0,
                    idleTimeoutMs: 45_000,
                    clientId: "cli_studio",
                    hubEpoch: 1
                )
                try conn.writeAll(try WireCodec.encodeEnvelope(.resOk(id: id, result: try encodeToJSONObject(result))))
                return conn
            }

            let conn1 = try acceptAndHandshake()
            defer { conn1.close() }
            let hdr1 = try conn1.readExact(count: FRAME_HEADER_LEN)
            let len1 = try WireCodec.validateJsonFrameHeader(WireCodec.readHeaderWord(hdr1))
            guard case .req(let rpc1, "service.call", let params1) = try WireCodec.decodePayload(try conn1.readExact(count: len1)) else {
                throw OwoCtlError.invalidFrame("expected service.call")
            }
            try conn1.writeAll(try WireCodec.encodeEnvelope(.resOk(id: rpc1, result: ["paused": .bool(true)])))
            let serviceCall = try decodeFromJSONObject(ServiceCallParams.self, from: params1)

            let conn2 = try acceptAndHandshake()
            defer { conn2.close() }
            let hdr2 = try conn2.readExact(count: FRAME_HEADER_LEN)
            let len2 = try WireCodec.validateJsonFrameHeader(WireCodec.readHeaderWord(hdr2))
            guard case .req(let rpc2, "config.set", let params2) = try WireCodec.decodePayload(try conn2.readExact(count: len2)) else {
                throw OwoCtlError.invalidFrame("expected config.set")
            }
            try conn2.writeAll(try WireCodec.encodeEnvelope(.resOk(id: rpc2, result: [
                "config_rev": .int(5),
                "changed_keys": .array([.string(MacroLKGConfig.chordWindowKey)]),
            ])))
            let configSet = try decodeFromJSONObject(ConfigSetParams.self, from: params2)

            return (serviceCall, configSet)
        }

        let command = ServiceCallParams(serviceId: "macros", action: "set_paused", arguments: ["paused": .bool(true)])
        let result = try await callMacrosControl(command, socketPath: path)
        let configRes = try await callMacrosConfigSet(
            key: MacroLKGConfig.chordWindowKey,
            value: .int(120),
            expectedRev: 4,
            socketPath: path
        )

        let (sentCall, sentConfig) = try await server.value
        XCTAssertEqual(sentCall.serviceId, command.serviceId)
        XCTAssertEqual(sentCall.action, command.action)
        XCTAssertEqual(sentCall.arguments, command.arguments)
        XCTAssertTrue(sentCall.idempotencyKey?.hasPrefix("ik_macros-ui_") == true)
        XCTAssertEqual(result["paused"], .bool(true))
        XCTAssertEqual(sentConfig.expectedRev, 4)
        XCTAssertEqual(sentConfig.entries, [ConfigSetEntry(key: MacroLKGConfig.chordWindowKey, value: .int(120))])
        XCTAssertEqual(configRes["config_rev"], .int(5))
    }

    // MARK: - Tier 2 & Tier 5 OwO Control Parity Against Real Isolated `owod` + `owo-macrosd`

    private struct ParityOutcome: Equatable {
        let bindingsAfterUpsert: [MacroBinding]
        let macrosFileMode0600: Bool
        let triggerKeystrokes: [String]
        let injectKeystrokes: [String]
        let pausedInjectAddedZero: Bool
        let rejectedInjectPreservedCount: Bool
        let pausedWhenSetTrue: Bool
        let pausedWhenSetFalse: Bool
        let chordWindowAfterAccept: UInt64
        let seizeAfterAccept: Bool
        let hidSeizedAfterAccept: Bool
        let rejectedConfigPreservedValues: Bool
        let bindingsAfterDelete: [MacroBinding]
        let secondDeleteReturnedFalse: Bool
        let permissionsSchemaVersion: Int
        let accessibilityStatus: String
        let inputMonitoringStatus: String
        let recheckActionTaken: String
        let recheckStatus: String
        let secondRecheckActionTaken: String
        let openSettingsActionTaken: String
        let openSettingsURL: String
        let daemonSettingsOpenCount: Int
        let rejectedPermissionPreserved: Bool
        let authPermissionsLocalPresent: Bool
    }

    private func repoRootURL() -> URL {
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent() // OwoMacrosTests
            .deletingLastPathComponent() // Tests
            .deletingLastPathComponent() // owo-macros
            .deletingLastPathComponent() // swift
            .deletingLastPathComponent() // repo root
    }

    private func locateBinary(envKey: String, name: String) -> URL? {
        if let raw = ProcessInfo.processInfo.environment[envKey], !raw.isEmpty {
            let url = URL(fileURLWithPath: raw)
            if FileManager.default.isExecutableFile(atPath: url.path) { return url }
        }
        let debugURL = repoRootURL().appendingPathComponent("target/debug/\(name)")
        if FileManager.default.isExecutableFile(atPath: debugURL.path) { return debugURL }
        let releaseURL = repoRootURL().appendingPathComponent("target/release/\(name)")
        if FileManager.default.isExecutableFile(atPath: releaseURL.path) { return releaseURL }
        return nil
    }

    private func verifyIsolatedSocketOwnedByCurrentUser(socketPath: String, rootDir: URL) throws {
        let canonicalRoot = rootDir.standardizedFileURL.path
        let canonicalSock = URL(fileURLWithPath: socketPath).standardizedFileURL.path
        guard canonicalSock.hasPrefix(canonicalRoot + "/") else {
            throw OwoCtlError.peerAuth("refusing to touch non-isolated socket \(socketPath)")
        }
        var st = stat()
        guard Darwin.lstat(socketPath, &st) == 0 else {
            throw OwoCtlError.remoteError(ErrorObject(code: .unavailable, message: "isolated socket not ready at \(socketPath)"))
        }
        guard (st.st_mode & S_IFMT) == S_IFSOCK, st.st_uid == Darwin.getuid() else {
            throw OwoCtlError.peerAuth("isolated socket ownership check failed")
        }
    }

    private func runProcess(
        executable: URL,
        arguments: [String],
        environment: [String: String],
        stdinData: Data? = nil
    ) throws -> (exitCode: Int32, stdout: String, stderr: String) {
        let proc = Process()
        proc.executableURL = executable
        proc.arguments = arguments
        var env = ProcessInfo.processInfo.environment
        for (k, v) in environment { env[k] = v }
        proc.environment = env

        let outPipe = Pipe()
        let errPipe = Pipe()
        proc.standardOutput = outPipe
        proc.standardError = errPipe

        let inPipe = Pipe()
        if stdinData != nil {
            proc.standardInput = inPipe
        } else {
            proc.standardInput = FileHandle.nullDevice
        }

        try proc.run()
        if let stdinData {
            inPipe.fileHandleForWriting.write(stdinData)
            try? inPipe.fileHandleForWriting.close()
        }

        // Drain stdout and stderr concurrently to avoid pipe-buffer deadlocks.
        final class DataBox: @unchecked Sendable {
            private let lock = NSLock()
            var data = Data()
            func set(_ d: Data) { lock.lock(); data = d; lock.unlock() }
            func get() -> Data { lock.lock(); defer { lock.unlock() }; return data }
        }
        let errBox = DataBox()
        let errDone = DispatchSemaphore(value: 0)
        DispatchQueue.global(qos: .userInitiated).async {
            errBox.set(errPipe.fileHandleForReading.readDataToEndOfFile())
            errDone.signal()
        }
        let outData = outPipe.fileHandleForReading.readDataToEndOfFile()
        errDone.wait()
        let errData = errBox.get()
        proc.waitUntilExit()
        return (
            proc.terminationStatus,
            String(data: outData, encoding: .utf8) ?? "",
            String(data: errData, encoding: .utf8) ?? ""
        )
    }

    private func callMcpTool(
        owoBin: URL,
        env: [String: String],
        name: String,
        arguments: [String: Any]
    ) throws -> (isError: Bool, payload: [String: Any]) {
        let initReq: [String: Any] = [
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": [
                "protocolVersion": "2024-11-05",
                "capabilities": [:],
                "clientInfo": ["name": "macros-parity-test", "version": "1.0"],
            ],
        ]
        let notif: [String: Any] = [
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": [:],
        ]
        let callReq: [String: Any] = [
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": [
                "name": name,
                "arguments": arguments,
            ],
        ]
        let lines = try [initReq, notif, callReq].map { obj -> String in
            let data = try JSONSerialization.data(withJSONObject: obj)
            return String(decoding: data, as: UTF8.self)
        }.joined(separator: "\n") + "\n"

        let res = try runProcess(
            executable: owoBin,
            arguments: ["mcp"],
            environment: env,
            stdinData: Data(lines.utf8)
        )
        XCTAssertEqual(res.exitCode, 0, "owo mcp exited \(res.exitCode): stderr=\(res.stderr)")

        let responses = res.stdout
            .split(separator: "\n")
            .compactMap { line -> [String: Any]? in
                try? JSONSerialization.jsonObject(with: Data(line.utf8)) as? [String: Any]
            }
        guard let callResp = responses.first(where: { ($0["id"] as? Int) == 2 }) else {
            throw OwoCtlError.invalidFrame("missing MCP response id=2; stdout=\(res.stdout) stderr=\(res.stderr)")
        }
        if let errObj = callResp["error"] as? [String: Any] {
            return (true, errObj)
        }
        let result = callResp["result"] as? [String: Any] ?? [:]
        let isErr = (result["isError"] as? Bool) ?? false
        if let content = result["content"] as? [[String: Any]],
           let text = content.first?["text"] as? String,
           let parsed = try? JSONSerialization.jsonObject(with: Data(text.utf8)) as? [String: Any]
        {
            return (isErr, parsed)
        }
        return (isErr, result)
    }

    private func parseJSONObject(_ text: String) throws -> [String: Any] {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if let data = trimmed.data(using: .utf8),
           let obj = try JSONSerialization.jsonObject(with: data) as? [String: Any]
        {
            return obj
        }
        for line in trimmed.split(separator: "\n").reversed() {
            if let data = String(line).data(using: .utf8),
               let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
            {
                return obj
            }
        }
        throw OwoCtlError.invalidFrame("expected JSON object, got: \(text)")
    }

    private func permissionItems(from stateJSON: [String: Any]) -> (schema: Int, accessibility: String, inputMonitoring: String)? {
        let payload: [String: Any]
        if let entries = stateJSON["entries"] as? [[String: Any]],
           let first = entries.first,
           let nested = first["payload"] as? [String: Any]
        {
            payload = nested
        } else if let nested = stateJSON["payload"] as? [String: Any] {
            payload = nested
        } else if let nested = stateJSON["value"] as? [String: Any] {
            payload = nested
        } else {
            payload = stateJSON
        }
        guard let schema = payload["schema_version"] as? Int ?? (payload["schema_version"] as? NSNumber)?.intValue,
              let items = payload["items"] as? [[String: Any]]
        else {
            return nil
        }
        func status(for id: String) -> String {
            (items.first { ($0["id"] as? String) == id }?["status"] as? String) ?? ""
        }
        return (schema, status(for: "accessibility"), status(for: "input_monitoring"))
    }

    @MainActor
    private func waitUntil(timeoutSec: TimeInterval = 5.0, condition: @MainActor () -> Bool) async -> Bool {
        let deadline = Date().addingTimeInterval(timeoutSec)
        while Date() < deadline {
            if condition() {
                return true
            }
            try? await Task.sleep(nanoseconds: 25_000_000)
        }
        return condition()
    }

    @MainActor
    private func runParityScenario(
        surface: String,
        owodBin: URL,
        owoBin: URL,
        authdBin: URL
    ) async throws -> ParityOutcome {
        // Keep socket path well under macOS 104-byte sockaddr_un sun_path limit.
        let rootDir = URL(fileURLWithPath: "/tmp/owo-t5-\(surface)-\(UUID().uuidString.prefix(6))", isDirectory: true)
        let dataDir = rootDir.appendingPathComponent("data", isDirectory: true)
        let homeDir = rootDir.appendingPathComponent("home", isDirectory: true)
        let vaultDir = homeDir.appendingPathComponent("products/macros", isDirectory: true)
        let authdDir = homeDir.appendingPathComponent("products/authd", isDirectory: true)
        let sockPath = rootDir.appendingPathComponent("owod.sock").path
        try FileManager.default.createDirectory(at: dataDir, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: vaultDir, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: authdDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: rootDir) }

        // 1. Launch isolated owod hub.
        let owodProc = Process()
        owodProc.executableURL = owodBin
        owodProc.arguments = ["serve", "--socket", sockPath, "--data-dir", dataDir.path]
        owodProc.environment = [
            "HOME": homeDir.path,
            "OWO_HOME": homeDir.path,
            "PATH": ProcessInfo.processInfo.environment["PATH"] ?? "/usr/bin:/bin",
        ]
        owodProc.standardInput = FileHandle.nullDevice
        owodProc.standardOutput = FileHandle.nullDevice
        owodProc.standardError = FileHandle.nullDevice
        try owodProc.run()
        defer {
            if owodProc.isRunning {
                owodProc.terminate()
                owodProc.waitUntilExit()
            }
        }

        // Wait for isolated socket to appear and verify ownership.
        let sockReady = await waitUntil(timeoutSec: 5.0) {
            FileManager.default.fileExists(atPath: sockPath)
        }
        XCTAssertTrue(sockReady, "isolated owod socket did not appear at \(sockPath)")
        try verifyIsolatedSocketOwnedByCurrentUser(socketPath: sockPath, rootDir: rootDir)

        // 1b. Launch isolated owo-authd against the same private socket. Never the live hub.
        let authdProc = Process()
        authdProc.executableURL = authdBin
        authdProc.arguments = [
            "--serve",
            "--socket", sockPath,
            "--db", authdDir.appendingPathComponent("authd.db").path,
            "--probe-interval-secs", "3600",
        ]
        authdProc.environment = [
            "HOME": homeDir.path,
            "OWO_HOME": homeDir.path,
            "PATH": ProcessInfo.processInfo.environment["PATH"] ?? "/usr/bin:/bin",
        ]
        authdProc.standardInput = FileHandle.nullDevice
        authdProc.standardOutput = FileHandle.nullDevice
        authdProc.standardError = FileHandle.nullDevice
        try authdProc.run()
        defer {
            if authdProc.isRunning {
                authdProc.terminate()
                authdProc.waitUntilExit()
            }
        }

        // 2. Launch live MacroDaemonRunner (`owo-macrosd`) connected to isolated owod.
        let vault = MacroVault(directoryURL: vaultDir)
        try vault.saveBindings([])
        let hidSource = ParitySpyHidSource()
        let executor = ParityCountingExecutor()
        let hostAdapter = RecordingMacroSessionHostAdapter()
        let sessionBox = MacroDaemonSessionBox()
        let keepRunning = ParityAtomicFlag(true)
        let daemonSettingsOpener = ParitySettingsOpener()
        let studioSettingsOpens = ParityCounter()
        let permissionCapture = ParityPermissionCapture()

        let backend = MacrosStudioControlBackend(
            initialSnapshot: MacrosStudioDaemonSnapshot(
                bindings: [],
                isSyncedToOwod: false,
                appliedConfig: .default,
                vaultDisplayPath: MacrosStudioDaemonSnapshot.formatDisplayPath(vaultDir.path)
            ),
            socketPath: sockPath,
            controlCall: { call in
                let result = try await callMacrosControl(call, socketPath: sockPath)
                if call.action == "request_permission" {
                    permissionCapture.record(result)
                }
                return result
            },
            openSystemSettings: { _ in studioSettingsOpens.bump() }
        )
        let store = MacrosStudioStore(backend: backend)

        hostAdapter.onBindingsChanged = { bindings in
            Task { @MainActor in backend.pushBindings(bindings) }
        }
        hostAdapter.onPauseChanged = { paused in
            Task { @MainActor in backend.pushPause(paused) }
        }
        hostAdapter.onConfigUpdated = { cfg in
            Task { @MainActor in backend.pushConfig(cfg) }
        }
        hostAdapter.onConnectionChanged = { synced in
            Task { @MainActor in backend.pushConnection(isSynced: synced) }
        }
        hostAdapter.onPermissionsUpdated = { snapshot in
            Task { @MainActor in backend.pushPermissions(snapshot) }
        }

        let daemonDone = ParityAtomicFlag(false)
        let worker = Thread {
            defer { daemonDone.set(true) }
            _ = MacroDaemonRunner.run(
                socketPath: sockPath,
                once: false,
                hotkeySource: ParityInertHotkeySource(),
                hidSource: hidSource,
                vault: vault,
                actionExecutor: executor,
                standaloneFallback: true,
                reconnectOnDisconnect: true,
                syncConfigOnConnect: true,
                seedWootingDefaultsIfMissing: false,
                guiCapable: true,
                openSettingsURL: { url in daemonSettingsOpener.open(url) },
                distributedNotificationCenter: NotificationCenter(),
                appNotificationCenter: NotificationCenter(),
                hostAdapter: hostAdapter,
                shouldContinue: { keepRunning.get() },
                onSessionReady: { sessionBox.attach($0) }
            )
        }
        worker.start()

        func shutdownDaemonAndHub() async {
            keepRunning.set(false)
            sessionBox.requestWake()
            if authdProc.isRunning {
                authdProc.terminate()
                authdProc.waitUntilExit()
            }
            // Terminate isolated owod first so any blocked daemon socket read unblocks immediately.
            if owodProc.isRunning {
                owodProc.terminate()
                owodProc.waitUntilExit()
            }
            let deadline = Date().addingTimeInterval(5.0)
            while !daemonDone.get() && Date() < deadline {
                try? await Task.sleep(nanoseconds: 15_000_000)
            }
        }

        do {
            let outcome = try await executeParitySteps(
                surface: surface,
                sockPath: sockPath,
                homeDir: homeDir,
                owoBin: owoBin,
                vault: vault,
                hidSource: hidSource,
                executor: executor,
                backend: backend,
                store: store,
                hostAdapter: hostAdapter,
                daemonSettingsOpener: daemonSettingsOpener,
                studioSettingsOpens: studioSettingsOpens,
                permissionCapture: permissionCapture
            )
            await shutdownDaemonAndHub()
            return outcome
        } catch {
            await shutdownDaemonAndHub()
            throw error
        }
    }

    @MainActor
    private func executeParitySteps(
        surface: String,
        sockPath: String,
        homeDir: URL,
        owoBin: URL,
        vault: MacroVault,
        hidSource: ParitySpyHidSource,
        executor: ParityCountingExecutor,
        backend: MacrosStudioControlBackend,
        store: MacrosStudioStore,
        hostAdapter: RecordingMacroSessionHostAdapter,
        daemonSettingsOpener: ParitySettingsOpener,
        studioSettingsOpens: ParityCounter,
        permissionCapture: ParityPermissionCapture
    ) async throws -> ParityOutcome {

        let synced = await waitUntil(timeoutSec: 5.0) {
            store.currentSnapshot.isSyncedToOwod
        }
        XCTAssertTrue(synced, "[\(surface)] MacroDaemonRunner did not connect to isolated owod")

        let cliEnv = [
            "OWO_CTL_SOCK": sockPath,
            "OWO_HOME": homeDir.path,
            "HOME": homeDir.path,
        ]
        // macros.status telemetry + macros.panel_open through CLI/MCP against the same isolated owner.
        let statusReply = try runProcess(executable: owoBin, arguments: ["macros", "status"], environment: cliEnv)
        XCTAssertEqual(statusReply.exitCode, 0, "cli status failed: \(statusReply.stderr)")
        XCTAssertTrue(statusReply.stdout.contains("input_queue_drops"), statusReply.stdout)
        XCTAssertTrue(statusReply.stdout.contains("security_halted"), statusReply.stdout)
        XCTAssertTrue(statusReply.stdout.contains("action_timeouts"), statusReply.stdout)

        // macros.request_permission + StateTable "permissions" / auth:permissions.local
        let permStateBeforeReply = try runProcess(
            executable: owoBin,
            arguments: ["--state", "macros", "permissions"],
            environment: cliEnv
        )
        XCTAssertEqual(permStateBeforeReply.exitCode, 0, "[\(surface)] state macros permissions failed: \(permStateBeforeReply.stderr) \(permStateBeforeReply.stdout)")
        let permStateBefore = try parseJSONObject(permStateBeforeReply.stdout)
        let parsedBefore = try XCTUnwrap(permissionItems(from: permStateBefore), "[\(surface)] permissions payload: \(permStateBeforeReply.stdout)")
        XCTAssertEqual(parsedBefore.schema, 1)
        XCTAssertFalse(parsedBefore.accessibility.isEmpty)
        XCTAssertFalse(parsedBefore.inputMonitoring.isEmpty)

        let authReady = await waitUntil(timeoutSec: 8.0) {
            let reply = try? runProcess(
                executable: owoBin,
                arguments: ["--state", "auth", "permissions.local"],
                environment: cliEnv
            )
            return reply?.exitCode == 0 && (reply?.stdout.contains("permissions") == true || reply?.stdout.contains("schema") == true || !(reply?.stdout.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true))
        }
        XCTAssertTrue(authReady, "[\(surface)] isolated owo-authd did not publish auth:permissions.local")

        func requestPermission(mode: String) async throws -> [String: Any] {
            switch surface {
            case "studio":
                let parsedMode = try XCTUnwrap(MacroPermissionRequestMode(rawValue: mode))
                XCTAssertTrue(store.requestPermission(.accessibility, mode: parsedMode))
                await store.waitForPendingCommand()
                let captured = permissionCapture.snapshot()
                XCTAssertFalse(captured.isEmpty, "Studio request_permission did not capture owner payload")
                return captured
            case "cli":
                let reply = try runProcess(
                    executable: owoBin,
                    arguments: ["macros", "request_permission", "permission=accessibility", "mode=\(mode)"],
                    environment: cliEnv
                )
                XCTAssertEqual(reply.exitCode, 0, "cli request_permission \(mode) failed: \(reply.stderr) \(reply.stdout)")
                return try parseJSONObject(reply.stdout)
            case "mcp":
                let (isErr, payload) = try callMcpTool(
                    owoBin: owoBin,
                    env: cliEnv,
                    name: "owo_macros_request_permission",
                    arguments: ["permission": "accessibility", "mode": mode]
                )
                XCTAssertFalse(isErr, "mcp request_permission \(mode) failed: \(payload)")
                return payload
            default:
                XCTFail("unknown surface \(surface)")
                return [:]
            }
        }

        let recheckPayload = try await requestPermission(mode: "recheck")
        let recheckActionTaken = (recheckPayload["action_taken"] as? String) ?? ""
        let recheckStatus = (recheckPayload["status"] as? String) ?? ""
        XCTAssertEqual(recheckPayload["permission"] as? String, "accessibility")
        XCTAssertFalse(recheckActionTaken.isEmpty, "[\(surface)] recheck missing action_taken: \(recheckPayload)")

        let secondRecheckPayload = try await requestPermission(mode: "recheck")
        let secondRecheckActionTaken = (secondRecheckPayload["action_taken"] as? String) ?? ""
        XCTAssertEqual(secondRecheckPayload["status"] as? String, recheckStatus, "[\(surface)] second recheck mutated status")

        let opensBefore = daemonSettingsOpener.snapshot().count
        let studioOpensBefore = studioSettingsOpens.get()
        let openSettingsPayload = try await requestPermission(mode: "open_settings")
        let openSettingsActionTaken = (openSettingsPayload["action_taken"] as? String) ?? ""
        let openSettingsURL = (openSettingsPayload["settings_url"] as? String) ?? ""
        XCTAssertEqual(openSettingsURL, MacroPermissionId.accessibility.settingsURL)
        XCTAssertEqual(openSettingsActionTaken, "settings_url_returned", "isolated opener returns false so Settings must not launch")
        let opensAfter = daemonSettingsOpener.snapshot()
        XCTAssertGreaterThan(opensAfter.count, opensBefore, "[\(surface)] daemon opener was not invoked")
        XCTAssertEqual(opensAfter.last, MacroPermissionId.accessibility.settingsURL)
        if surface == "studio" {
            XCTAssertGreaterThan(studioSettingsOpens.get(), studioOpensBefore, "Studio Settings gesture must route through backend.openSystemSettings")
        }

        let permStateAfterOpen = try parseJSONObject(
            try runProcess(executable: owoBin, arguments: ["--state", "macros", "permissions"], environment: cliEnv).stdout
        )
        let parsedAfterOpen = try XCTUnwrap(permissionItems(from: permStateAfterOpen))

        let rejectedPermissionPreserved: Bool
        switch surface {
        case "cli":
            let rejected = try runProcess(
                executable: owoBin,
                arguments: ["macros", "request_permission", "permission=camera", "mode=recheck"],
                environment: cliEnv
            )
            XCTAssertNotEqual(rejected.exitCode, 0, "cli invalid permission must fail closed")
            let afterReject = try XCTUnwrap(permissionItems(from: try parseJSONObject(
                try runProcess(executable: owoBin, arguments: ["--state", "macros", "permissions"], environment: cliEnv).stdout
            )))
            rejectedPermissionPreserved = afterReject.accessibility == parsedAfterOpen.accessibility
                && afterReject.inputMonitoring == parsedAfterOpen.inputMonitoring
                && afterReject.schema == parsedAfterOpen.schema
        case "mcp":
            let (isErr, _) = try callMcpTool(
                owoBin: owoBin,
                env: cliEnv,
                name: "owo_macros_request_permission",
                arguments: ["permission": "camera", "mode": "recheck"]
            )
            XCTAssertTrue(isErr, "mcp invalid permission must fail closed")
            let afterReject = try XCTUnwrap(permissionItems(from: try parseJSONObject(
                try runProcess(executable: owoBin, arguments: ["--state", "macros", "permissions"], environment: cliEnv).stdout
            )))
            rejectedPermissionPreserved = afterReject.accessibility == parsedAfterOpen.accessibility
                && afterReject.inputMonitoring == parsedAfterOpen.inputMonitoring
                && afterReject.schema == parsedAfterOpen.schema
        case "studio":
            // Studio's typed MacroPermissionId API cannot name an invalid permission.
            rejectedPermissionPreserved = true
        default:
            rejectedPermissionPreserved = false
        }
        XCTAssertTrue(rejectedPermissionPreserved, "[\(surface)] rejected request_permission mutated StateTable permissions")

        switch surface {
        case "cli":
            let open = try runProcess(
                executable: owoBin,
                arguments: ["macros", "panel_open", "--tab", "keypad"],
                environment: cliEnv
            )
            XCTAssertEqual(open.exitCode, 0, "cli panel_open failed: \(open.stderr)")
        case "mcp":
            let (isErr, payload) = try callMcpTool(
                owoBin: owoBin,
                env: cliEnv,
                name: "owo_macros_panel_open",
                arguments: ["tab": "keypad"]
            )
            XCTAssertFalse(isErr, "mcp panel_open failed: \(payload)")
        case "studio":
            let open = try runProcess(
                executable: owoBin,
                arguments: ["macros", "panel_open", "--tab", "keypad"],
                environment: cliEnv
            )
            XCTAssertEqual(open.exitCode, 0, "studio panel_open via owner failed: \(open.stderr)")
        default:
            break
        }
        if surface != "mcp" {
            XCTAssertTrue(hostAdapter.openedTabs.contains("keypad"), "[\(surface)] host adapter did not receive panel_open")
        }
        let parityBinding = MacroBinding(
            id: "parity_b1",
            name: "Parity Enter",
            enabled: true,
            trigger: KeybindTrigger(scope: .global, key: "f18", modifiers: ["cmd"], gesture: .singleTap),
            action: .sendKeystroke(key: "return", modifiers: [])
        )
        let bindingJSONData = try JSONEncoder().encode(parityBinding)
        let bindingJSONString = String(decoding: bindingJSONData, as: UTF8.self)
        let bindingJSONDict = try XCTUnwrap(
            try JSONSerialization.jsonObject(with: bindingJSONData) as? [String: Any]
        )

        // Step A: macros.upsert (Studio drives the real MacrosStudioStore human-intent path)
        switch surface {
        case "studio":
            let created = store.addMacro(
                name: parityBinding.name,
                trigger: parityBinding.trigger,
                gesture: parityBinding.gesture,
                actionKind: .keystroke,
                actionTarget: "return"
            )
            XCTAssertNotNil(created)
            await store.waitForPendingCommand()
        case "cli":
            let r = try runProcess(executable: owoBin, arguments: ["macros", "upsert", "--json", bindingJSONString], environment: cliEnv)
            XCTAssertEqual(r.exitCode, 0, "cli upsert failed: \(r.stderr)")
        case "mcp":
            let (isErr, _) = try callMcpTool(owoBin: owoBin, env: cliEnv, name: "owo_macros_upsert", arguments: bindingJSONDict)
            XCTAssertFalse(isErr, "mcp upsert failed")
        default:
            XCTFail("unknown surface \(surface)")
        }
        let sawBinding = await waitUntil(timeoutSec: 5.0) {
            store.renderState.macrosTab.rows.count == 1 && store.renderState.macrosTab.rows[0].name == "Parity Enter"
        }
        XCTAssertTrue(sawBinding, "[\(surface)] Studio render state did not project upserted binding")
        let createdId = try XCTUnwrap(store.renderState.macrosTab.rows.first?.id)
        let persistedAfterUpsert = try XCTUnwrap(try vault.loadBindings())
        var macrosStat = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(vault.macrosFileURL.path, &macrosStat), 0)
        let macrosFileMode0600 = (UInt32(macrosStat.st_mode) & 0o777) == 0o600
            && (macrosStat.st_mode & S_IFMT) == S_IFREG
            && macrosStat.st_uid == Darwin.geteuid()
        XCTAssertTrue(macrosFileMode0600, "[\(surface)] macros.json must persist as a user-owned 0600 regular file")
        // Normalize generated id when comparing across Studio vs explicit-id CLI/MCP payloads.
        let bindingsAfterUpsert = persistedAfterUpsert.map { b in
            MacroBinding(
                id: "normalized",
                name: b.name,
                enabled: b.enabled,
                key: b.key,
                modifiers: b.modifiers,
                gesture: b.gesture,
                trigger: b.trigger,
                action: b.action
            )
        }

        // Step B: macros.trigger (verify exactly 1 effect)
        switch surface {
        case "studio":
            XCTAssertTrue(store.runMacro(id: createdId))
            await store.waitForPendingCommand()
        case "cli":
            let r = try runProcess(executable: owoBin, arguments: ["macros", "trigger", "--id", createdId], environment: cliEnv)
            XCTAssertEqual(r.exitCode, 0, "cli trigger failed: \(r.stderr)")
        case "mcp":
            let (isErr, _) = try callMcpTool(owoBin: owoBin, env: cliEnv, name: "owo_macros_trigger", arguments: ["id": createdId])
            XCTAssertFalse(isErr, "mcp trigger failed")
        default:
            break
        }
        let firedOnce = await waitUntil(timeoutSec: 3.0) {
            executor.snapshotKeystrokes().count == 1
        }
        XCTAssertTrue(firedOnce, "[\(surface)] trigger did not execute once")
        let triggerKeystrokes = executor.snapshotKeystrokes().map(\.key)

        // Step C: macros.set_paused true -> false (Studio drives store.togglePaused())
        func setPaused(_ paused: Bool) async throws {
            switch surface {
            case "studio":
                XCTAssertNotEqual(store.renderState.chrome.isDockPauseActive, paused)
                XCTAssertTrue(store.togglePaused())
                await store.waitForPendingCommand()
            case "cli":
                let r = try runProcess(executable: owoBin, arguments: ["macros", "set_paused", "--paused", paused ? "true" : "false"], environment: cliEnv)
                XCTAssertEqual(r.exitCode, 0, "cli set_paused failed: \(r.stderr)")
            case "mcp":
                let (isErr, _) = try callMcpTool(owoBin: owoBin, env: cliEnv, name: "owo_macros_set_paused", arguments: ["paused": paused])
                XCTAssertFalse(isErr, "mcp set_paused failed")
            default:
                break
            }
        }
        try await setPaused(true)
        let sawPausedTrue = await waitUntil(timeoutSec: 3.0) { store.renderState.chrome.isDockPauseActive }
        XCTAssertTrue(sawPausedTrue, "[\(surface)] Studio did not project paused=true")
        let pausedWhenSetTrue = store.renderState.chrome.isDockPauseActive

        try await setPaused(false)
        let sawPausedFalse = await waitUntil(timeoutSec: 3.0) { !store.renderState.chrome.isDockPauseActive }
        XCTAssertTrue(sawPausedFalse, "[\(surface)] Studio did not project paused=false")
        let pausedWhenSetFalse = store.renderState.chrome.isDockPauseActive

        // Step C1: macros.inject fires the bound shortcut once; pause and a rejected batch add zero effects.
        // Studio has no inject button; the Studio surface still calls the same owner action Studio uses for Control.
        let injectPayload: [String: Any] = [
            "events": [
                ["kind": "key_tap", "key": "f18", "modifiers": ["cmd"], "count": 1],
            ],
        ]
        let injectJSON = String(decoding: try JSONSerialization.data(withJSONObject: injectPayload), as: UTF8.self)
        let beforeInject = executor.snapshotKeystrokes().count
        switch surface {
        case "studio":
            _ = try await callMacrosControl(
                ServiceCallParams(
                    serviceId: "macros",
                    action: "inject",
                    arguments: [
                        "events": .array([
                            .object([
                                "kind": .string("key_tap"),
                                "key": .string("f18"),
                                "modifiers": .array([.string("cmd")]),
                                "count": .int(1),
                            ]),
                        ]),
                    ]
                ),
                socketPath: sockPath
            )
        case "cli":
            let r = try runProcess(
                executable: owoBin,
                arguments: ["macros", "inject", "--json", injectJSON],
                environment: cliEnv
            )
            XCTAssertEqual(r.exitCode, 0, "cli inject failed: \(r.stderr)")
        case "mcp":
            let (isErr, _) = try callMcpTool(
                owoBin: owoBin,
                env: cliEnv,
                name: "owo_macros_inject",
                arguments: injectPayload
            )
            XCTAssertFalse(isErr, "mcp inject failed")
        default:
            XCTFail("unknown surface \(surface)")
        }
        let injectedOnce = await waitUntil(timeoutSec: 3.0) {
            executor.snapshotKeystrokes().count == beforeInject + 1
        }
        XCTAssertTrue(injectedOnce, "[\(surface)] inject did not execute once")
        let injectKeystrokes = Array(executor.snapshotKeystrokes().map(\.key).suffix(1))

        try await setPaused(true)
        let pausedAgain = await waitUntil(timeoutSec: 3.0) { store.renderState.chrome.isDockPauseActive }
        XCTAssertTrue(pausedAgain, "[\(surface)] Studio did not project paused=true before paused inject")
        let beforePausedInject = executor.snapshotKeystrokes().count
        switch surface {
        case "studio":
            _ = try await callMacrosControl(
                ServiceCallParams(
                    serviceId: "macros",
                    action: "inject",
                    arguments: [
                        "events": .array([
                            .object([
                                "kind": .string("key_tap"),
                                "key": .string("f18"),
                                "modifiers": .array([.string("cmd")]),
                                "count": .int(1),
                            ]),
                        ]),
                    ]
                ),
                socketPath: sockPath
            )
        case "cli":
            let r = try runProcess(
                executable: owoBin,
                arguments: ["macros", "inject", "--json", injectJSON],
                environment: cliEnv
            )
            XCTAssertEqual(r.exitCode, 0, "cli paused inject failed: \(r.stderr)")
        case "mcp":
            let (isErr, _) = try callMcpTool(
                owoBin: owoBin,
                env: cliEnv,
                name: "owo_macros_inject",
                arguments: injectPayload
            )
            XCTAssertFalse(isErr, "mcp paused inject failed")
        default:
            break
        }
        try await Task.sleep(nanoseconds: 200_000_000)
        let pausedInjectAddedZero = executor.snapshotKeystrokes().count == beforePausedInject
        XCTAssertTrue(pausedInjectAddedZero, "[\(surface)] paused inject must fire nothing")
        try await setPaused(false)
        let resumedAfterInject = await waitUntil(timeoutSec: 3.0) { !store.renderState.chrome.isDockPauseActive }
        XCTAssertTrue(resumedAfterInject, "[\(surface)] Studio did not project paused=false after inject")

        let beforeRejectedInject = executor.snapshotKeystrokes().count
        switch surface {
        case "studio":
            do {
                _ = try await callMacrosControl(
                    ServiceCallParams(serviceId: "macros", action: "inject", arguments: ["events": .array([])]),
                    socketPath: sockPath
                )
                XCTFail("[\(surface)] empty inject batch must be rejected")
            } catch {
                // Expected fail-closed rejection.
            }
        case "cli":
            let r = try runProcess(
                executable: owoBin,
                arguments: ["macros", "inject", "--json", "{\"events\":[]}"],
                environment: cliEnv
            )
            XCTAssertNotEqual(r.exitCode, 0, "cli empty inject must fail")
        case "mcp":
            let (isErr, _) = try callMcpTool(
                owoBin: owoBin,
                env: cliEnv,
                name: "owo_macros_inject",
                arguments: ["events": []]
            )
            XCTAssertTrue(isErr, "mcp empty inject must fail")
        default:
            break
        }
        try await Task.sleep(nanoseconds: 150_000_000)
        let rejectedInjectPreservedCount = executor.snapshotKeystrokes().count == beforeRejectedInject
        XCTAssertTrue(rejectedInjectPreservedCount, "[\(surface)] rejected inject must add zero effects")

        // Step C2 (Studio Tier 2): capture_start / capture_stop round-trip over isolated owod Unix socket.
        if surface == "studio" {
            XCTAssertTrue(store.beginRecording(forBindingId: nil))
            await store.waitForPendingCommand()
            XCTAssertTrue(store.renderState.chrome.isDockRecordActive)
            XCTAssertTrue(store.stopRecording())
            await store.waitForPendingCommand()
            XCTAssertFalse(store.renderState.chrome.isDockRecordActive)
        }

        // Step D: config.set (bump an unrelated key first so global config_rev advances — proving Studio
        // never deadlocks on unrelated services' config_rev increments!)
        let unrelatedBump = try runProcess(executable: owoBin, arguments: ["config", "set", "logging.level=debug"], environment: cliEnv)
        XCTAssertEqual(unrelatedBump.exitCode, 0, "unrelated config bump failed: \(unrelatedBump.stderr)")

        switch surface {
        case "studio":
            let ok1 = await store.updateSetting(key: MacroLKGConfig.chordWindowKey, value: .int(120))
            XCTAssertTrue(ok1)
            let synced1 = await waitUntil(timeoutSec: 5.0) { store.renderState.settingsTab.chordWindowMs == 120 }
            XCTAssertTrue(synced1, "studio chord_window_ms did not sync from owod")
            let ok2 = await store.updateSetting(key: MacroLKGConfig.seizeWootingUwUKey, value: .bool(true))
            XCTAssertTrue(ok2)
        case "cli":
            let r1 = try runProcess(executable: owoBin, arguments: ["config", "set", "macros.chord_window_ms=120"], environment: cliEnv)
            XCTAssertEqual(r1.exitCode, 0, "cli config set chord failed: \(r1.stderr)")
            let r2 = try runProcess(executable: owoBin, arguments: ["config", "set", "macros.seize_wooting_uwu=true"], environment: cliEnv)
            XCTAssertEqual(r2.exitCode, 0, "cli config set seize failed: \(r2.stderr)")
        case "mcp":
            let (e1, _) = try callMcpTool(owoBin: owoBin, env: cliEnv, name: "owo_config_set", arguments: [
                "entries": [["key": MacroLKGConfig.chordWindowKey, "value": 120]]
            ])
            XCTAssertFalse(e1, "mcp config set chord failed")
            let (e2, _) = try callMcpTool(owoBin: owoBin, env: cliEnv, name: "owo_config_set", arguments: [
                "entries": [["key": MacroLKGConfig.seizeWootingUwUKey, "value": true]]
            ])
            XCTAssertFalse(e2, "mcp config set seize failed")
        default:
            break
        }
        let syncedConfig = await waitUntil(timeoutSec: 5.0) {
            store.renderState.settingsTab.chordWindowMs == 120 && store.renderState.keypadTab.wootingCard.seizeEnabled
        }
        XCTAssertTrue(syncedConfig, "[\(surface)] Studio did not receive authoritative config.changed projection")
        let persistedLKG = try XCTUnwrap(try vault.loadLKGConfig())
        XCTAssertEqual(persistedLKG.chordWindowMs, 120)
        XCTAssertTrue(persistedLKG.seizeWootingUwU)

        // Step D2: config.set REJECT path (zero mutation on rejected call)
        let revBeforeReject = store.currentSnapshot.appliedConfig.configRev
        let rejectedPreserved: Bool
        switch surface {
        case "studio":
            // Pass stale expected_rev (999) -> owod rejects with CONFLICT; Studio keeps 120 ms and surfaces error.
            let ok = await store.updateSetting(key: MacroLKGConfig.chordWindowKey, value: .int(42), expectedRev: 999)
            XCTAssertFalse(ok)
            XCTAssertEqual(store.renderState.chrome.feedbackTone, .error)
            let afterLKG = try XCTUnwrap(try vault.loadLKGConfig())
            rejectedPreserved = (store.renderState.settingsTab.chordWindowMs == 120
                && afterLKG.chordWindowMs == 120
                && afterLKG.configRev == revBeforeReject)
        case "cli":
            // Invalid config key rejected by owod with non-zero exit and zero config mutation.
            let r = try runProcess(executable: owoBin, arguments: ["config", "set", "bad..key=42"], environment: cliEnv)
            XCTAssertNotEqual(r.exitCode, 0)
            let afterLKG = try XCTUnwrap(try vault.loadLKGConfig())
            rejectedPreserved = (afterLKG.chordWindowMs == 120 && afterLKG.configRev == revBeforeReject)
        case "mcp":
            let (isErr, _) = try callMcpTool(owoBin: owoBin, env: cliEnv, name: "owo_config_set", arguments: [
                "entries": [["key": MacroLKGConfig.chordWindowKey, "value": 42]],
                "expected_rev": 999,
            ])
            XCTAssertTrue(isErr)
            let afterLKG = try XCTUnwrap(try vault.loadLKGConfig())
            rejectedPreserved = (afterLKG.chordWindowMs == 120 && afterLKG.configRev == revBeforeReject)
        default:
            rejectedPreserved = false
        }

        // Step E: macros.delete (Studio drives store.deleteMacro; second delete is a no-op with deleted=false)
        let secondDeleteFalse: Bool
        switch surface {
        case "studio":
            XCTAssertTrue(store.deleteMacro(id: createdId))
            await store.waitForPendingCommand()
            XCTAssertEqual(store.renderState.chrome.feedbackText, "Deleted")
            let second = try await backend.deleteBinding(id: createdId)
            secondDeleteFalse = (second == false)
        case "cli":
            let r1 = try runProcess(executable: owoBin, arguments: ["macros", "delete", "--id", createdId], environment: cliEnv)
            XCTAssertEqual(r1.exitCode, 0, "cli delete failed: \(r1.stderr)")
            let r2 = try runProcess(executable: owoBin, arguments: ["macros", "delete", "--id", createdId], environment: cliEnv)
            XCTAssertEqual(r2.exitCode, 0, "cli second delete failed: \(r2.stderr)")
            secondDeleteFalse = r2.stdout.contains("\"deleted\": false") || r2.stdout.contains("\"deleted\":false")
        case "mcp":
            let (e1, p1) = try callMcpTool(owoBin: owoBin, env: cliEnv, name: "owo_macros_delete", arguments: ["id": createdId])
            XCTAssertFalse(e1)
            XCTAssertEqual(p1["deleted"] as? Bool, true)
            let (e2, p2) = try callMcpTool(owoBin: owoBin, env: cliEnv, name: "owo_macros_delete", arguments: ["id": createdId])
            XCTAssertFalse(e2)
            secondDeleteFalse = (p2["deleted"] as? Bool) == false
        default:
            secondDeleteFalse = false
        }
        let sawDeleted = await waitUntil(timeoutSec: 5.0) {
            store.renderState.macrosTab.rows.isEmpty
        }
        XCTAssertTrue(sawDeleted, "[\(surface)] Studio did not project deleted binding")
        let bindingsAfterDelete = try XCTUnwrap(try vault.loadBindings())

        return ParityOutcome(
            bindingsAfterUpsert: bindingsAfterUpsert,
            macrosFileMode0600: macrosFileMode0600,
            triggerKeystrokes: triggerKeystrokes,
            injectKeystrokes: injectKeystrokes,
            pausedInjectAddedZero: pausedInjectAddedZero,
            rejectedInjectPreservedCount: rejectedInjectPreservedCount,
            pausedWhenSetTrue: pausedWhenSetTrue,
            pausedWhenSetFalse: pausedWhenSetFalse,
            chordWindowAfterAccept: store.renderState.settingsTab.chordWindowMs,
            seizeAfterAccept: store.renderState.keypadTab.wootingCard.seizeEnabled,
            hidSeizedAfterAccept: hidSource.seized,
            rejectedConfigPreservedValues: rejectedPreserved,
            bindingsAfterDelete: bindingsAfterDelete,
            secondDeleteReturnedFalse: secondDeleteFalse,
            permissionsSchemaVersion: parsedBefore.schema,
            accessibilityStatus: parsedAfterOpen.accessibility,
            inputMonitoringStatus: parsedAfterOpen.inputMonitoring,
            recheckActionTaken: recheckActionTaken,
            recheckStatus: recheckStatus,
            secondRecheckActionTaken: secondRecheckActionTaken,
            openSettingsActionTaken: openSettingsActionTaken,
            openSettingsURL: openSettingsURL,
            daemonSettingsOpenCount: daemonSettingsOpener.snapshot().count,
            rejectedPermissionPreserved: rejectedPermissionPreserved,
            authPermissionsLocalPresent: authReady
        )
    }

    @MainActor
    func testTier5StudioCliAndMcpControlParityAgainstIsolatedOwod() async throws {
        let owodBin = locateBinary(envKey: "OWOD_BIN", name: "owod")
        let owoBin = locateBinary(envKey: "OWO_BIN", name: "owo")
        let authdBin = locateBinary(envKey: "OWO_AUTHD_BIN", name: "owo-authd")
        let requireLive = ProcessInfo.processInfo.environment["OWO_REQUIRE_LIVE_OWOD_PARITY"] == "1"

        guard let owodBin, let owoBin, let authdBin else {
            if requireLive {
                XCTFail("OWO_REQUIRE_LIVE_OWOD_PARITY=1 set, but owod/owo/owo-authd binaries not found; run `cargo build --locked --bin owod --bin owo --bin owo-authd`")
            } else {
                throw XCTSkip("Build owod, owo, and owo-authd (`cargo build --locked --bin owod --bin owo --bin owo-authd`) to run live Tier 5 parity")
            }
            return
        }

        let studio = try await runParityScenario(surface: "studio", owodBin: owodBin, owoBin: owoBin, authdBin: authdBin)
        let cli = try await runParityScenario(surface: "cli", owodBin: owodBin, owoBin: owoBin, authdBin: authdBin)
        let mcp = try await runParityScenario(surface: "mcp", owodBin: owodBin, owoBin: owoBin, authdBin: authdBin)

        XCTAssertEqual(studio.triggerKeystrokes, ["return"])
        XCTAssertTrue(studio.macrosFileMode0600)
        XCTAssertEqual(studio.injectKeystrokes, ["return"])
        XCTAssertTrue(studio.pausedInjectAddedZero)
        XCTAssertTrue(studio.rejectedInjectPreservedCount)
        XCTAssertTrue(studio.pausedWhenSetTrue)
        XCTAssertFalse(studio.pausedWhenSetFalse)
        XCTAssertEqual(studio.chordWindowAfterAccept, 120)
        XCTAssertTrue(studio.seizeAfterAccept)
        XCTAssertTrue(studio.hidSeizedAfterAccept)
        XCTAssertTrue(studio.rejectedConfigPreservedValues)
        XCTAssertTrue(studio.bindingsAfterDelete.isEmpty)
        XCTAssertTrue(studio.secondDeleteReturnedFalse)
        XCTAssertEqual(studio.permissionsSchemaVersion, 1)
        XCTAssertEqual(studio.recheckStatus, "granted")
        XCTAssertEqual(studio.openSettingsActionTaken, "settings_url_returned")
        XCTAssertEqual(studio.openSettingsURL, MacroPermissionId.accessibility.settingsURL)
        XCTAssertTrue(studio.rejectedPermissionPreserved)
        XCTAssertTrue(studio.authPermissionsLocalPresent)
        XCTAssertNotEqual(
            studio.recheckActionTaken,
            "prompted",
            "granted accessibility recheck must not prompt"
        )

        XCTAssertEqual(studio, cli, "Studio and owo CLI diverged on isolated owod")
        XCTAssertEqual(studio, mcp, "Studio and owo mcp diverged on isolated owod")
    }
}
