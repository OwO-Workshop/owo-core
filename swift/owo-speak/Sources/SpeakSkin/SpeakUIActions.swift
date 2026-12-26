import Foundation
import OwoCtlSwift
import OwoSpeakCore

/// UI requests use a client connection independent of the registration and hardware
/// channels. A hardware call inside an owner action must never wait on its own caller.
public struct SpeakUIActions: Sendable {
    private let dispatcher: SpeakServiceDispatcher
    private let send: @Sendable (ServiceCallParams) throws -> [String: JSONValue]

    public init(
        dispatcher: SpeakServiceDispatcher,
        send: @escaping @Sendable (ServiceCallParams) throws -> [String: JSONValue]
    ) {
        self.dispatcher = dispatcher
        self.send = send
    }

    public init(stack: SpeakDaemonStack) {
        let socketPath = stack.resolvedSocketPath
        self.init(dispatcher: stack.dispatcher) { request in
            let session = try OwoSpeakCtlSession<UnixSocketStream>.connect(
                path: socketPath, timeoutMs: request.timeoutMs ?? 5_000
            )
            defer { session.close() }
            let identity = ClientIdentity(
                serviceId: nil, version: OwoCtlConstants.runtimeVersion,
                pid: UInt32(ProcessInfo.processInfo.processIdentifier),
                instanceId: "speak-ui-\(UUID().uuidString.prefix(8).lowercased())"
            )
            _ = try session.handshake(HelloParams(role: .client, client: identity))
            return try session.callService(request)
        }
    }

    public var isListening: Bool { dispatcher.controller.currentState.isListening }
    public var hasMeeting: Bool { dispatcher.controller.currentMeeting != nil }
    var vaultDirectory: URL { dispatcher.controller.vault.rootDirectory }

    /// Choose once, before sending. A disconnect or timeout may follow an owner commit.
    public func call(_ action: String, _ arguments: [String: JSONValue] = [:]) throws -> [String: JSONValue] {
        let request = ServiceCallParams(
            serviceId: OwoCtlConstants.speakServiceID, action: action, arguments: arguments,
            timeoutMs: 30_000
        )
        if dispatcher.isStandalone {
            return try dispatcher.dispatchRequest(method: "service.call", params: JSONValue.fromEncodable(request))
        }
        return try send(request)
    }

    @discardableResult
    public func requestPermission(
        _ target: SpeakSetupTarget,
        mode: SpeakPermissionMode = .auto
    ) async throws -> [String: JSONValue] {
        try call("request_permission", [
            "permission": .string(target.rawValue),
            "mode": .string(mode.rawValue),
        ])
    }

    func setOverlay(_ enabled: Bool) async throws {
        _ = try call("camera_overlay_set", ["enabled": .bool(enabled)])
    }

    func list<Item: Decodable & Sendable>(_ action: String, key: String) async -> Result<[Item], Error> {
        Result {
            var items: [Item] = []
            while true {
                let reply = try call(action, ["offset": .int(Int64(items.count))])
                let page = try (reply[key] ?? .null).decode([Item].self)
                items.append(contentsOf: page)
                guard let next = reply["next_offset"] else { return items }
                guard !page.isEmpty, next.intValue == Int64(items.count) else {
                    throw OwoCtlError.invalidParams("unexpected vault page offset")
                }
            }
        }
    }

    func delete(_ action: String, id: String) async throws -> Bool {
        let reply = try call(action, ["id": .string(id)])
        guard let deleted = reply["deleted"]?.boolValue else {
            throw OwoCtlError.invalidParams("missing deletion result")
        }
        return deleted
    }

    func addSnippet(trigger: String, expansion: String) async throws -> SpeakSnippetRecord {
        let result = try call("snippet_upsert", ["trigger": .string(trigger), "expansion": .string(expansion)])
        return try JSONValue.object(result).decode(SpeakSnippetRecord.self)
    }
}
