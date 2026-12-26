import Darwin
import Foundation
import XCTest
@testable import OwoMacros

private final class RecordedPids: @unchecked Sendable {
    private let lock = NSLock()
    private var values: [Int32] = []

    func append(_ pid: Int32) {
        lock.lock()
        values.append(pid)
        lock.unlock()
    }

    func snapshot() -> [Int32] {
        lock.lock()
        defer { lock.unlock() }
        return values
    }
}

final class ProcessWatcherPidVersionTests: XCTestCase {
    func testNoteExitIgnoresMismatchedPidVersionAndFiresOnMatchingPidVersion() throws {
        let watcher = try KqueueProcessWatcher()
        defer { watcher.stop() }

        let recorded = RecordedPids()
        let syntheticPid: Int32 = 42_001
        let registeredPidVersion: UInt64 = 0xDEAD_BEEF_0001
        let stalePidVersion: UInt64 = 0xDEAD_BEEF_0002

        watcher.registerWatchedEntryForTesting(pid: syntheticPid, pidVersion: registeredPidVersion) { pid in
            recorded.append(pid)
        }

        // Stale NOTE_EXIT with mismatched udata pidVersion must be ignored and keep callback registered.
        let staleMatched = watcher.handleNoteExitForTesting(pid: syntheticPid, eventPidVersion: stalePidVersion)
        XCTAssertFalse(staleMatched, "mismatched udata pidVersion must be ignored")
        XCTAssertTrue(recorded.snapshot().isEmpty, "callback must not fire for mismatched pidVersion")

        // Matching (pid, pidVersion) NOTE_EXIT must fire once and remove the registration.
        let matched = watcher.handleNoteExitForTesting(pid: syntheticPid, eventPidVersion: registeredPidVersion)
        XCTAssertTrue(matched, "matching (pid, pidVersion) must fire callback")
        XCTAssertEqual(recorded.snapshot(), [syntheticPid])

        // Duplicate matching NOTE_EXIT after removal must be a no-op.
        let duplicate = watcher.handleNoteExitForTesting(pid: syntheticPid, eventPidVersion: registeredPidVersion)
        XCTAssertFalse(duplicate)
        XCTAssertEqual(recorded.snapshot(), [syntheticPid])
    }

    func testRealSubprocessExitFiresWhenKernelUdataMatchesPidVersion() throws {
        let watcher = try KqueueProcessWatcher()
        defer { watcher.stop() }

        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/sleep")
        proc.arguments = ["5"]
        try proc.run()
        let childPid = proc.processIdentifier
        defer {
            if proc.isRunning {
                proc.terminate()
                proc.waitUntilExit()
            }
        }

        let fired = expectation(description: "real EVFILT_PROC NOTE_EXIT fired with matching pidVersion")
        try watcher.watch(pid: childPid) { exitedPid in
            XCTAssertEqual(exitedPid, childPid)
            fired.fulfill()
        }

        proc.terminate()
        proc.waitUntilExit()
        wait(for: [fired], timeout: 3.0)
    }
}
