import Foundation
import OwoSpeakCore
import SpeakSkin

/// Test double for `SpeakControlPlanePort`. Held strongly so the dispatcher's weak port stays alive.
final class SpeakFakeControlPlane: SpeakControlPlanePort, @unchecked Sendable {
    var standalone: Bool {
        get { standaloneProvider() }
        set { standaloneProvider = { newValue } }
    }

    var standaloneProvider: () -> Bool
    var onFetch: () throws -> SpeakRuntimeConfig
    var onWriteSpeak: ([SpeakConfigEntry]) throws -> Void
    var onWriteGlobal: ([SpeakConfigEntry]) throws -> Void
    var onReport: ([String: JSONValue]) throws -> Void

    init(
        standalone: Bool = false,
        standaloneProvider: (() -> Bool)? = nil,
        onFetch: @escaping () throws -> SpeakRuntimeConfig = { .defaultConfig },
        onWriteSpeak: @escaping ([SpeakConfigEntry]) throws -> Void = { _ in },
        onWriteGlobal: @escaping ([SpeakConfigEntry]) throws -> Void = { _ in },
        onReport: @escaping ([String: JSONValue]) throws -> Void = { _ in }
    ) {
        self.standaloneProvider = standaloneProvider ?? { standalone }
        self.onFetch = onFetch
        self.onWriteSpeak = onWriteSpeak
        self.onWriteGlobal = onWriteGlobal
        self.onReport = onReport
    }

    var isStandalone: Bool { standaloneProvider() }

    func fetchRuntimeConfig() throws -> SpeakRuntimeConfig {
        try onFetch()
    }

    func writeSpeakConfig(_ entries: [SpeakConfigEntry]) throws {
        try onWriteSpeak(entries)
    }

    func writeGlobalConfig(_ entries: [SpeakConfigEntry]) throws {
        try onWriteGlobal(entries)
    }

    func reportAuthPermissions(_ arguments: [String: JSONValue]) throws {
        try onReport(arguments)
    }
}

final class SpeakTestPlanes: @unchecked Sendable {
    private static let shared = SpeakTestPlanes()
    private let lock = NSLock()
    private var held: [ObjectIdentifier: SpeakFakeControlPlane] = [:]

    static func bind(_ dispatcher: SpeakServiceDispatcher, _ plane: SpeakFakeControlPlane) {
        shared.lock.lock()
        shared.held[ObjectIdentifier(dispatcher)] = plane
        shared.lock.unlock()
        dispatcher.bindControlPlane(plane)
    }
}
