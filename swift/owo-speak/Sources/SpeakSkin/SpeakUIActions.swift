import Foundation
import OwoCtlSwift
import OwoSpeakCore

/// UI requests use one persistent `role=client` connection through `owod`.
/// A hardware call inside an owner action must never wait on its own caller.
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

    public init(stack: OwodProductLink) {
        self.init(dispatcher: stack.dispatcher) { request in
            try stack.callAsUIClient(request)
        }
    }

    var vaultDirectory: URL { dispatcher.controller.vault.rootDirectory }

    /// Choose once, before sending. A disconnect or timeout may follow an owner commit.
    public func call(
        _ action: String,
        _ arguments: [String: JSONValue] = [:],
        idempotencyKey: String? = nil
    ) throws -> [String: JSONValue] {
        let request = ServiceCallParams(
            serviceId: SpeakConstants.serviceID, action: action, arguments: arguments,
            timeoutMs: 30_000,
            idempotencyKey: idempotencyKey ?? UUID().uuidString.lowercased()
        )
        if dispatcher.isStandalone {
            return try dispatcher.dispatchRequest(method: "service.call", params: encodeToJSONObject(request))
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
                let page = try JSONDecoder().decode([Item].self, from: try (reply[key] ?? .null).encodeUTF8())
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
        return try decodeFromJSONObject(SpeakSnippetRecord.self, from: result)
    }
}
