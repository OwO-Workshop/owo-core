import Darwin
import Foundation
import XCTest
@testable import OwoKit

private final class AtomicCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var value = 0

    func increment() {
        lock.withLock { value += 1 }
    }

    var count: Int {
        lock.withLock { value }
    }
}

final class SocketDirectoryWatcherTests: XCTestCase {
    private func makeTempRoot(prefix: String = "owokit-watch") throws -> URL {
        let root = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        return root
    }

    private func waitUntil(timeoutSec: TimeInterval = 2.0, condition: () -> Bool) -> Bool {
        let deadline = Date().addingTimeInterval(timeoutSec)
        while Date() < deadline {
            if condition() { return true }
            Thread.sleep(forTimeInterval: 0.01)
        }
        return condition()
    }

    func testNoFileExistsOrAccessToctouInWatcherSource() throws {
        let sourceURL = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent() // OwoKitTests
            .deletingLastPathComponent() // Tests
            .deletingLastPathComponent() // repo root
            .appendingPathComponent("Sources/OwoKit/SocketDirectoryWatcher.swift")
        let source = try String(contentsOf: sourceURL, encoding: .utf8)
        XCTAssertFalse(source.contains("fileExists("), "SocketDirectoryWatcher must never use fileExists TOCTOU")
        XCTAssertFalse(source.contains("Darwin.access("), "SocketDirectoryWatcher must never use access() TOCTOU")
        XCTAssertTrue(source.contains("O_EVTONLY | O_CLOEXEC"), "SocketDirectoryWatcher must open with O_EVTONLY | O_CLOEXEC")
    }

    func testCloexecFlagAndDescriptorCleanupOnStop() throws {
        let root = try makeTempRoot()
        defer { try? FileManager.default.removeItem(at: root) }

        let socketPath = root.appendingPathComponent("owod.sock").path
        let events = AtomicCounter()
        let watcher = SocketDirectoryWatcher(socketPath: socketPath) {
            events.increment()
        }
        watcher.start()

        let fd = try XCTUnwrap(watcher.currentWatchedFileDescriptor)
        XCTAssertEqual(watcher.currentWatchedPath, root.standardizedFileURL.path)

        let fdFlags = Darwin.fcntl(fd, F_GETFD)
        XCTAssertNotEqual(fdFlags, -1)
        XCTAssertNotEqual(fdFlags & FD_CLOEXEC, 0, "watched descriptor must have FD_CLOEXEC set")

        watcher.stop()
        XCTAssertNil(watcher.currentWatchedPath)
        XCTAssertNil(watcher.currentWatchedFileDescriptor)

        // Cancel handler runs asynchronously on watcher's DispatchQueue and must close `fd`.
        let closed = waitUntil(timeoutSec: 2.0) {
            Darwin.fcntl(fd, F_GETFD) == -1 && errno == EBADF
        }
        XCTAssertTrue(closed, "watched descriptor must be closed cleanly inside setCancelHandler on stop()")
    }

    func testAncestorWalkUpAndUpgradeToTargetDirectory() throws {
        let root = try makeTempRoot()
        defer { try? FileManager.default.removeItem(at: root) }

        let targetDir = root
            .appendingPathComponent("global", isDirectory: true)
            .appendingPathComponent("run", isDirectory: true)
        let socketPath = targetDir.appendingPathComponent("owod.sock").path

        let events = AtomicCounter()
        let watcher = SocketDirectoryWatcher(socketPath: socketPath) {
            events.increment()
        }
        defer { watcher.stop() }
        watcher.start()

        // Target dir does not exist yet: must walk up to `root`.
        XCTAssertEqual(watcher.currentWatchedPath, root.standardizedFileURL.path)
        let ancestorFD = try XCTUnwrap(watcher.currentWatchedFileDescriptor)
        XCTAssertNotEqual(Darwin.fcntl(ancestorFD, F_GETFD) & FD_CLOEXEC, 0)

        // Create intermediate + target directories: watcher must upgrade to `targetDir` and close old ancestor FD.
        try FileManager.default.createDirectory(at: targetDir, withIntermediateDirectories: true)

        let upgraded = waitUntil(timeoutSec: 2.0) {
            watcher.currentWatchedPath == targetDir.standardizedFileURL.path
        }
        XCTAssertTrue(upgraded, "watcher should upgrade from ancestor to target directory once created")
        XCTAssertGreaterThanOrEqual(events.count, 1)

        let upgradedFD = try XCTUnwrap(watcher.currentWatchedFileDescriptor)
        XCTAssertNotEqual(Darwin.fcntl(upgradedFD, F_GETFD) & FD_CLOEXEC, 0)

        // Old ancestor FD must be closed via its cancel handler (unless kernel reused exact fd number on upgrade).
        if upgradedFD != ancestorFD {
            let oldClosed = waitUntil(timeoutSec: 2.0) {
                Darwin.fcntl(ancestorFD, F_GETFD) == -1 && errno == EBADF
            }
            XCTAssertTrue(oldClosed, "ancestor descriptor must be closed when upgrading to target directory")
        }

        // Creating a file inside `targetDir` must fire an event.
        let beforeCount = events.count
        XCTAssertTrue(FileManager.default.createFile(atPath: socketPath, contents: Data()))
        let sawCreate = waitUntil(timeoutSec: 2.0) { events.count > beforeCount }
        XCTAssertTrue(sawCreate, "watcher must report events inside upgraded target directory")
    }

    func testNonDirectoryTargetFallsBackToParentDirectoryViaFstat() throws {
        let root = try makeTempRoot()
        defer { try? FileManager.default.removeItem(at: root) }

        let notADir = root.appendingPathComponent("not-a-dir", isDirectory: false)
        XCTAssertTrue(FileManager.default.createFile(atPath: notADir.path, contents: Data("x".utf8)))

        let watcher = SocketDirectoryWatcher(directoryPath: notADir.path) {}
        defer { watcher.stop() }
        watcher.start()

        XCTAssertEqual(
            watcher.currentWatchedPath,
            root.standardizedFileURL.path,
            "fstat(S_IFDIR) check must reject regular files and fall back to parent directory"
        )
    }

    func testDeleteAndRecreateReopensAncestorThenUpgradesBackToTarget() throws {
        let root = try makeTempRoot()
        defer { try? FileManager.default.removeItem(at: root) }

        let targetDir = root.appendingPathComponent("run", isDirectory: true)
        try FileManager.default.createDirectory(at: targetDir, withIntermediateDirectories: true)
        let socketPath = targetDir.appendingPathComponent("owod.sock").path

        let events = AtomicCounter()
        let watcher = SocketDirectoryWatcher(socketPath: socketPath) {
            events.increment()
        }
        defer { watcher.stop() }
        watcher.start()
        XCTAssertEqual(watcher.currentWatchedPath, targetDir.standardizedFileURL.path)

        // Delete targetDir: watcher must receive .delete and walk up to `root`.
        try FileManager.default.removeItem(at: targetDir)
        let fellBack = waitUntil(timeoutSec: 2.0) {
            watcher.currentWatchedPath == root.standardizedFileURL.path
        }
        XCTAssertTrue(fellBack, "watcher must reopen surviving ancestor on .delete")

        // Recreate targetDir: watcher must upgrade back to `targetDir`.
        try FileManager.default.createDirectory(at: targetDir, withIntermediateDirectories: true)
        let reupgraded = waitUntil(timeoutSec: 2.0) {
            watcher.currentWatchedPath == targetDir.standardizedFileURL.path
        }
        XCTAssertTrue(reupgraded, "watcher must upgrade back to recreated target directory")

        // Verify live event delivery in recreated directory.
        let before = events.count
        XCTAssertTrue(FileManager.default.createFile(atPath: socketPath, contents: Data()))
        XCTAssertTrue(waitUntil(timeoutSec: 2.0) { events.count > before })
    }

    func testRenameAndRecreateReopensAncestorThenUpgradesBackToTarget() throws {
        let root = try makeTempRoot()
        defer { try? FileManager.default.removeItem(at: root) }

        let targetDir = root.appendingPathComponent("run", isDirectory: true)
        let movedDir = root.appendingPathComponent("run-old", isDirectory: true)
        try FileManager.default.createDirectory(at: targetDir, withIntermediateDirectories: true)
        let socketPath = targetDir.appendingPathComponent("owod.sock").path

        let events = AtomicCounter()
        let watcher = SocketDirectoryWatcher(socketPath: socketPath) {
            events.increment()
        }
        defer { watcher.stop() }
        watcher.start()
        XCTAssertEqual(watcher.currentWatchedPath, targetDir.standardizedFileURL.path)

        // Rename targetDir away: watcher must receive .rename and fall back to `root`.
        try FileManager.default.moveItem(at: targetDir, to: movedDir)
        let fellBack = waitUntil(timeoutSec: 2.0) {
            watcher.currentWatchedPath == root.standardizedFileURL.path
        }
        XCTAssertTrue(fellBack, "watcher must reopen surviving ancestor on .rename")

        // Recreate targetDir: watcher must upgrade back to `targetDir`.
        try FileManager.default.createDirectory(at: targetDir, withIntermediateDirectories: true)
        let reupgraded = waitUntil(timeoutSec: 2.0) {
            watcher.currentWatchedPath == targetDir.standardizedFileURL.path
        }
        XCTAssertTrue(reupgraded, "watcher must upgrade back to recreated target directory after .rename")

        let before = events.count
        XCTAssertTrue(FileManager.default.createFile(atPath: socketPath, contents: Data()))
        XCTAssertTrue(waitUntil(timeoutSec: 2.0) { events.count > before })
    }

    func testMultiLevelIncrementalCreationUpgradesAtEveryLevelAndBeforeCallback() throws {
        final class ObservationBox: @unchecked Sendable {
            private let lock = NSLock()
            private var watcher: SocketDirectoryWatcher?
            private var paths: [String?] = []

            func bind(_ w: SocketDirectoryWatcher) {
                lock.withLock { watcher = w }
            }

            func record() {
                let w = lock.withLock { watcher }
                let path = w?.currentWatchedPath
                lock.withLock { paths.append(path) }
            }

            var seenPaths: [String?] {
                lock.withLock { paths }
            }
        }

        let root = try makeTempRoot()
        defer { try? FileManager.default.removeItem(at: root) }

        let levelA = root.appendingPathComponent("a", isDirectory: true)
        let levelB = levelA.appendingPathComponent("b", isDirectory: true)
        let targetDir = levelB.appendingPathComponent("run", isDirectory: true)
        let socketPath = targetDir.appendingPathComponent("owod.sock").path

        let box = ObservationBox()
        let watcher = SocketDirectoryWatcher(socketPath: socketPath) {
            box.record()
        }
        box.bind(watcher)
        defer { watcher.stop() }
        watcher.start()

        XCTAssertEqual(watcher.currentWatchedPath, root.standardizedFileURL.path)

        // Step-by-step creation: root -> a -> a/b -> a/b/run
        try FileManager.default.createDirectory(at: levelA, withIntermediateDirectories: false)
        XCTAssertTrue(waitUntil(timeoutSec: 2.0) { watcher.currentWatchedPath == levelA.standardizedFileURL.path })

        try FileManager.default.createDirectory(at: levelB, withIntermediateDirectories: false)
        XCTAssertTrue(waitUntil(timeoutSec: 2.0) { watcher.currentWatchedPath == levelB.standardizedFileURL.path })

        try FileManager.default.createDirectory(at: targetDir, withIntermediateDirectories: false)
        XCTAssertTrue(waitUntil(timeoutSec: 2.0) { watcher.currentWatchedPath == targetDir.standardizedFileURL.path })

        // Verify currentWatchedPath was already upgraded when onDirEvent fired.
        XCTAssertTrue(box.seenPaths.contains(targetDir.standardizedFileURL.path))
    }
}
