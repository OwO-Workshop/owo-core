import XCTest
@testable import OwoCtlSwift
@testable import OwoMacros
@testable import OwoMacrosUI

final class ControlParityTests: XCTestCase {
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
}

extension ControlParityTests {
    @MainActor
    func testConnectedStudioUsesOwnerActionsWithoutLocalRetry() async throws {
        let binding = MacroBinding(id: "a", name: "A", key: "a", gesture: .singleTap, action: .observeOnly(label: "test"))
        let owner = MacroDispatcher(clock: ManualClock(), baseBindings: [binding], sink: StandaloneControlPlaneSink())
        var calls: [String] = []
        let vm = MacrosStudioViewModel(dispatcher: owner, isSyncedToOwod: true, controlCall: { call in
            XCTAssertEqual(call.serviceId, "macros")
            calls.append(call.action)
            if call.action == "delete" { throw OwoCtlError.invalidParams("rejected") }
            return try owner.handleServiceCall(action: call.action, arguments: call.arguments)
        })
        XCTAssertTrue(vm.runMacro(id: "a"))
        await vm.pendingCommand?.value
        XCTAssertEqual(vm.lastFeedbackMessage, "Ran A")
        XCTAssertTrue(vm.toggleEnabled(id: "a"))
        await vm.pendingCommand?.value
        XCTAssertEqual(vm.bindings.first?.enabled, false)
        vm.togglePaused()
        await vm.pendingCommand?.value
        XCTAssertTrue(vm.isPaused)
        XCTAssertTrue(vm.deleteMacro(id: "a"))
        vm.applyConnection(isSynced: false)
        await vm.pendingCommand?.value
        XCTAssertNotNil(vm.lastErrorMessage)
        XCTAssertEqual(owner.currentBindings().count, 1)
        vm.togglePaused()
        XCTAssertFalse(owner.isPaused)
        vm.applyConnection(isSynced: true)
        vm.togglePaused()
        await vm.pendingCommand?.value
        XCTAssertTrue(owner.isPaused)
        XCTAssertEqual(calls, ["trigger", "upsert", "set_paused", "delete", "set_paused"])
    }

    @MainActor
    func testExternalPauseAndCaptureReachStudio() async throws {
        let captured = expectation(description: "owner delivers capture completion")
        let binding = MacroBinding(id: "a", name: "A", key: "a", gesture: .singleTap, action: .observeOnly(label: "test"))
        let owner = MacroDispatcher(clock: ManualClock(), baseBindings: [binding],
                                    sink: StandaloneControlPlaneSink(), onCaptured: { _ in captured.fulfill() })
        var calls: [String] = []
        let vm = MacrosStudioViewModel(dispatcher: owner, isSyncedToOwod: true, controlCall: { call in
            calls.append(call.action)
            return try owner.handleServiceCall(action: call.action, arguments: call.arguments)
        })
        _ = try owner.handleServiceCall(action: "set_paused", arguments: ["paused": .bool(true)])
        vm.applyPause(owner.isPaused)
        XCTAssertTrue(vm.isPaused)
        vm.togglePaused()
        await vm.pendingCommand?.value
        XCTAssertFalse(owner.isPaused)
        vm.beginRecording(forBindingId: "a")
        await vm.pendingCommand?.value
        _ = try owner.processInput(UnifiedInputEvent(source: .hardwareKey, key: "b", phase: .down, timestampMs: 5))
        XCTAssertEqual(XCTWaiter.wait(for: [captured], timeout: 0), .completed)
        vm.syncCaptureCompletionIfNeeded()
        await vm.pendingCommand?.value
        XCTAssertEqual(owner.currentBindings().first?.key, "b")
        XCTAssertEqual(calls, ["set_paused", "capture_start", "upsert"])
    }

    @MainActor
    func testRejectedSaveRetainsDraftAndSelection() async throws {
        let binding = MacroBinding(id: "a", name: "A", key: "a", gesture: .singleTap, action: .clipboardText(text: "old", autoPaste: true))
        let owner = MacroDispatcher(clock: ManualClock(), baseBindings: [binding], sink: StandaloneControlPlaneSink())
        let vm = MacrosStudioViewModel(dispatcher: owner, isSyncedToOwod: true, controlCall: { call in
            XCTAssertEqual(call.action, "upsert")
            throw OwoCtlError.invalidParams("remote error")
        })
        XCTAssertTrue(vm.beginEditing(id: "a"))
        vm.draftActionTarget = "keep me"
        let revision = vm.editorRevision
        _ = vm.saveEditedBinding()
        XCTAssertEqual(vm.editingBindingId, "a")
        await vm.pendingCommand?.value
        XCTAssertEqual(vm.editingBindingId, "a")
        XCTAssertEqual(vm.editorRevision, revision)
        XCTAssertEqual(vm.draftActionTarget, "keep me")
        XCTAssertEqual(owner.currentBindings(), [binding])
        XCTAssertNotNil(vm.lastErrorMessage)
    }

    @MainActor
    func testStudioClientUsesSeparateRoleAndServiceCall() async throws {
        let path = "/tmp/owo-macros-\(UUID().uuidString.prefix(8))/owod.sock"
        let listener = try UnixSocketListener.bind(path: path)
        defer {
            listener.close()
            do { try FileManager.default.removeItem(at: URL(fileURLWithPath: path).deletingLastPathComponent()) }
            catch { XCTFail("socket cleanup failed: \(error)") }
        }
        let server = Task.detached {
            let conn = try listener.acceptVerified(timeoutMs: 3_000)
            defer { conn.close() }
            func recv() throws -> WireEnvelope {
                let hdr = try conn.readExact(count: FRAME_HEADER_LEN)
                let len = try WireCodec.validateJsonFrameHeader(WireCodec.readHeaderWord(hdr))
                return try WireCodec.decodePayload(try conn.readExact(count: len))
            }
            guard case .req(let id, "hello", let hello) = try recv(), hello["role"] == .string("client") else {
                throw OwoCtlError.invalidFrame("Studio must be a client")
            }
            let result = HelloResult(daemonVersion: "2.0.0", sessionId: "ses_1122334455667788",
                                     pingIntervalMs: 0, idleTimeoutMs: 45_000, clientId: "cli_studio", hubEpoch: 1)
            try conn.writeAll(try WireCodec.encodeEnvelope(.resOk(id: id, result: try encodeToJSONObject(result))))
            guard case .req(let rpc, "service.call", let params) = try recv() else {
                throw OwoCtlError.invalidFrame("expected service.call")
            }
            try conn.writeAll(try WireCodec.encodeEnvelope(.resOk(id: rpc, result: ["paused": .bool(true)])))
            return try decodeFromJSONObject(ServiceCallParams.self, from: params)
        }
        let command = ServiceCallParams(serviceId: "macros", action: "set_paused", arguments: ["paused": .bool(true)])
        let result = try await callMacrosControl(command, socketPath: path)
        let sent = try await server.value
        XCTAssertEqual(sent, command)
        XCTAssertEqual(result["paused"], .bool(true))
    }
}
