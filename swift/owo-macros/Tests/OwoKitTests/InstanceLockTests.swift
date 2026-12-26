import Darwin
import Foundation
import OwoCtlSwift
import XCTest
@testable import OwoKit

final class InstanceLockTests: XCTestCase {
    private func makeTempRoot(prefix: String = "owokit-lock") throws -> URL {
        let root = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        return root
    }

    func testFlockExclusivityPidRecordingCloexecAndRelease() throws {
        let root = try makeTempRoot()
        defer { try? FileManager.default.removeItem(at: root) }

        let lockURL = root
            .appendingPathComponent("secure-parent", isDirectory: true)
            .appendingPathComponent("daemon.lock", isDirectory: false)

        let first = try InstanceLock.acquire(at: lockURL, pid: 42424)
        XCTAssertTrue(first.isHeld)

        // Verify FD_CLOEXEC is set on the open lockfile descriptor.
        let fd = first.rawFileDescriptor
        XCTAssertGreaterThanOrEqual(fd, 0)
        let fdFlags = Darwin.fcntl(fd, F_GETFD)
        XCTAssertNotEqual(fdFlags, -1)
        XCTAssertNotEqual(fdFlags & FD_CLOEXEC, 0, "InstanceLock descriptor must have FD_CLOEXEC set")

        // Second acquisition must fail with alreadyRunning carrying the holder's PID.
        XCTAssertThrowsError(try InstanceLock.acquire(at: lockURL, pid: 55555)) { error in
            guard case InstanceLockError.alreadyRunning(let pid, let path) = error else {
                XCTFail("Expected InstanceLockError.alreadyRunning, got \(error)")
                return
            }
            XCTAssertEqual(pid, 42424)
            XCTAssertEqual(path, lockURL.path)
        }

        // Release frees the lock and allows re-acquisition.
        first.release()
        XCTAssertFalse(first.isHeld)
        first.release() // Idempotent.

        let second = try InstanceLock.acquire(at: lockURL, pid: 55555)
        defer { second.release() }
        XCTAssertTrue(second.isHeld)
        let recorded = try String(contentsOf: lockURL, encoding: .utf8)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        XCTAssertEqual(recorded, "55555")
    }

    func testDeinitReleasesLockAutomatically() throws {
        let root = try makeTempRoot()
        defer { try? FileManager.default.removeItem(at: root) }

        let lockURL = root
            .appendingPathComponent("deinit-parent", isDirectory: true)
            .appendingPathComponent("daemon.lock", isDirectory: false)

        do {
            let scoped = try InstanceLock.acquire(at: lockURL, pid: 1111)
            XCTAssertTrue(scoped.isHeld)
        }

        let reacquired = try InstanceLock.acquire(at: lockURL, pid: 2222)
        defer { reacquired.release() }
        XCTAssertTrue(reacquired.isHeld)
    }

    func testEnforces0700ParentDirectoryAnd0600LockfileMode() throws {
        let root = try makeTempRoot()
        defer { try? FileManager.default.removeItem(at: root) }

        // Pre-create permissive 0755 parent and permissive 0644 lockfile.
        let parentDir = root.appendingPathComponent("permissive-dir", isDirectory: true)
        try FileManager.default.createDirectory(at: parentDir, withIntermediateDirectories: true)
        XCTAssertEqual(Darwin.chmod(parentDir.path, mode_t(0o755)), 0)

        let lockURL = parentDir.appendingPathComponent("daemon.lock", isDirectory: false)
        XCTAssertTrue(FileManager.default.createFile(atPath: lockURL.path, contents: Data("99\n".utf8)))
        XCTAssertEqual(Darwin.chmod(lockURL.path, mode_t(0o644)), 0)

        let acquired = try InstanceLock.acquire(at: lockURL, pid: 7777)
        defer { acquired.release() }

        var parentStat = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(parentDir.path, &parentStat), 0)
        XCTAssertEqual(UInt32(parentStat.st_mode) & 0o777, 0o700, "parent directory must be tightened to 0700")

        var fileStat = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(lockURL.path, &fileStat), 0)
        XCTAssertEqual(UInt32(fileStat.st_mode) & 0o777, 0o600, "lockfile must be tightened to 0600")
    }

    func testCreatesMissingParentDirectoryWith0700Permissions() throws {
        let root = try makeTempRoot()
        defer { try? FileManager.default.removeItem(at: root) }

        let parentDir = root
            .appendingPathComponent("nested", isDirectory: true)
            .appendingPathComponent("product", isDirectory: true)
        let lockURL = parentDir.appendingPathComponent("product.lock", isDirectory: false)

        let acquired = try InstanceLock.acquire(at: lockURL, pid: 8888)
        defer { acquired.release() }

        var parentStat = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(parentDir.path, &parentStat), 0)
        XCTAssertEqual(UInt32(parentStat.st_mode) & 0o777, 0o700)
    }

    func testRefusesTargetSymlinkAndAncestorSymlink() throws {
        let root = try makeTempRoot()
        defer { try? FileManager.default.removeItem(at: root) }

        // 1. Target symlink (existing target)
        let dir = root.appendingPathComponent("dir", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        XCTAssertEqual(Darwin.chmod(dir.path, mode_t(0o700)), 0)

        let realFile = dir.appendingPathComponent("real.lock", isDirectory: false)
        XCTAssertTrue(FileManager.default.createFile(atPath: realFile.path, contents: Data()))
        let targetLink = dir.appendingPathComponent("target.lock", isDirectory: false)
        try FileManager.default.createSymbolicLink(at: targetLink, withDestinationURL: realFile)

        XCTAssertThrowsError(try InstanceLock.acquire(at: targetLink, pid: 100)) { error in
            guard case OwoCtlError.symlinkRefused = error else {
                XCTFail("Expected OwoCtlError.symlinkRefused for target symlink, got \(error)")
                return
            }
        }

        // 2. Dangling target symlink
        let danglingLink = dir.appendingPathComponent("dangling.lock", isDirectory: false)
        try FileManager.default.createSymbolicLink(
            atPath: danglingLink.path,
            withDestinationPath: dir.appendingPathComponent("missing.lock").path
        )
        XCTAssertThrowsError(try InstanceLock.acquire(at: danglingLink, pid: 100)) { error in
            guard case OwoCtlError.symlinkRefused = error else {
                XCTFail("Expected OwoCtlError.symlinkRefused for dangling symlink, got \(error)")
                return
            }
        }

        // 3. Ancestor symlink
        let realAncestor = root.appendingPathComponent("real-ancestor", isDirectory: true)
        try FileManager.default.createDirectory(at: realAncestor, withIntermediateDirectories: true)
        let linkAncestor = root.appendingPathComponent("link-ancestor", isDirectory: true)
        try FileManager.default.createSymbolicLink(at: linkAncestor, withDestinationURL: realAncestor)

        let nestedLock = linkAncestor
            .appendingPathComponent("sub", isDirectory: true)
            .appendingPathComponent("daemon.lock", isDirectory: false)

        XCTAssertThrowsError(try InstanceLock.acquire(at: nestedLock, pid: 100)) { error in
            guard case OwoCtlError.symlinkRefused(let refused) = error else {
                XCTFail("Expected OwoCtlError.symlinkRefused for ancestor symlink, got \(error)")
                return
            }
            XCTAssertEqual(refused, linkAncestor.path)
        }
    }

    func testRefusesNonRegularFileAndUidMismatchAndTraversal() throws {
        let root = try makeTempRoot()
        defer { try? FileManager.default.removeItem(at: root) }

        let parentDir = root.appendingPathComponent("secure", isDirectory: true)
        try FileManager.default.createDirectory(at: parentDir, withIntermediateDirectories: true)
        XCTAssertEqual(Darwin.chmod(parentDir.path, mode_t(0o700)), 0)

        // 1. FIFO at lockfile path must fail fstat(S_IFREG)
        let fifoURL = parentDir.appendingPathComponent("not-regular.lock", isDirectory: false)
        XCTAssertEqual(Darwin.mkfifo(fifoURL.path, mode_t(0o600)), 0)
        XCTAssertThrowsError(try InstanceLock.acquire(at: fifoURL, pid: 100)) { error in
            guard case InstanceLockError.ioError(let context, let code, _) = error else {
                XCTFail("Expected InstanceLockError.ioError for FIFO, got \(error)")
                return
            }
            XCTAssertEqual(context, "fstat(non-regular)")
            XCTAssertEqual(code, EINVAL)
        }

        // 2. UID mismatch (via internal expectedUid seam matching geteuid() check)
        let uidLockURL = parentDir.appendingPathComponent("uid.lock", isDirectory: false)
        let wrongUid: uid_t = Darwin.geteuid() &+ 1
        XCTAssertThrowsError(try InstanceLock.acquire(at: uidLockURL, pid: 100, expectedUid: wrongUid)) { error in
            guard case OwoCtlError.insecurePermissions(_, _, let uid, let expectedUid, _) = error else {
                XCTFail("Expected OwoCtlError.insecurePermissions on UID mismatch, got \(error)")
                return
            }
            XCTAssertEqual(uid, Darwin.geteuid())
            XCTAssertEqual(expectedUid, wrongUid)
        }

        // 3. Existing directory at lockfile path refused (EISDIR).
        let dirAtLock = parentDir.appendingPathComponent("dir-as-lock", isDirectory: true)
        try FileManager.default.createDirectory(at: dirAtLock, withIntermediateDirectories: true)
        XCTAssertThrowsError(try InstanceLock.acquire(at: dirAtLock, pid: 100)) { error in
            guard case InstanceLockError.ioError(_, let code, _) = error else {
                XCTFail("Expected InstanceLockError.ioError(EISDIR) for directory at lockPath, got \(error)")
                return
            }
            XCTAssertEqual(code, EISDIR)
        }

        // 4. Path traversal '..' refused
        let traversalURL = URL(fileURLWithPath: "\(parentDir.path)/../evil.lock")
        XCTAssertThrowsError(try InstanceLock.acquire(at: traversalURL, pid: 100)) { error in
            guard case OwoCtlError.invalidPath = error else {
                XCTFail("Expected OwoCtlError.invalidPath on '..' traversal, got \(error)")
                return
            }
        }
    }

    func testDefaultLockURLRespectsOwoHomeAndHomeFallback() {
        let explicit = InstanceLock.defaultLockURL(
            serviceId: "macros",
            environment: ["OWO_HOME": "/var/tmp/custom-owo", "HOME": "/var/tmp/ignored-home"]
        )
        XCTAssertEqual(explicit.path, "/var/tmp/custom-owo/products/macros/macros.lock")

        let homeFallback = InstanceLock.defaultLockURL(
            serviceId: "speak",
            environment: ["HOME": "/var/tmp/test-home"]
        )
        XCTAssertEqual(homeFallback.path, "/var/tmp/test-home/.owo/products/speak/speak.lock")
    }
}
