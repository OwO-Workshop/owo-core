import Foundation
@testable import OwoMacros

/// Captures the live `MacroDaemonSession` published by `MacroDaemonRunner.run`.
final class MacroDaemonSessionBox: @unchecked Sendable {
    private let lock = NSLock()
    private var session: MacroDaemonSession?

    func attach(_ session: MacroDaemonSession) {
        lock.lock()
        self.session = session
        lock.unlock()
    }

    func requestWake() {
        lock.lock()
        let current = session
        lock.unlock()
        current?.requestWake()
    }
}
