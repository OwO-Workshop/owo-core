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
}
