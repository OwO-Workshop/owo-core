import Darwin
import Foundation
import OwoCtlSwift
import XCTest
@testable import OwoKit

final class SafeFileStoreTests: XCTestCase {
    private func makeTempRoot(prefix: String = "owokit-store") throws -> URL {
        let root = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        XCTAssertEqual(Darwin.chmod(root.path, 0o700), 0)
        return root
    }

    func testAtomicWriteCreatesPrivateRegularFileAndReadRoundTrip() throws {
        let root = try makeTempRoot()
        defer { try? FileManager.default.removeItem(at: root) }

        let parent = root.appendingPathComponent("vault", isDirectory: true)
        let file = parent.appendingPathComponent("macros.json", isDirectory: false)
        let payload = Data("{\"ok\":true}".utf8)

        try SafeFileStore.atomicWrite0600(data: payload, to: file, ensureSecureParent: true)

        var dirStat = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(parent.path, &dirStat), 0)
        XCTAssertEqual(UInt32(dirStat.st_mode) & 0o777, 0o700)

        var fileStat = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(file.path, &fileStat), 0)
        XCTAssertEqual(fileStat.st_mode & S_IFMT, S_IFREG)
        XCTAssertEqual(UInt32(fileStat.st_mode) & 0o777, 0o600)
        XCTAssertEqual(fileStat.st_uid, Darwin.geteuid())

        let loaded = try SafeFileStore.read0600NoFollow(at: file, maxBytes: 4096, requirePrivateOwnerOnly: true)
        XCTAssertEqual(loaded, payload)
    }

    func testMissingFileReturnsNil() throws {
        let root = try makeTempRoot()
        defer { try? FileManager.default.removeItem(at: root) }
        let missing = root.appendingPathComponent("absent.json", isDirectory: false)
        XCTAssertNil(try SafeFileStore.read0600NoFollow(at: missing, maxBytes: 1024, requirePrivateOwnerOnly: true))
    }

    func testRefusesSymlinkTargetAndUserAncestor() throws {
        let root = try makeTempRoot(prefix: "owokit-store-sym")
        defer { try? FileManager.default.removeItem(at: root) }

        let realDir = root.appendingPathComponent("real", isDirectory: true)
        try FileManager.default.createDirectory(at: realDir, withIntermediateDirectories: true)
        XCTAssertEqual(Darwin.chmod(realDir.path, 0o700), 0)

        let decoy = root.appendingPathComponent("decoy.json", isDirectory: false)
        try Data("{}".utf8).write(to: decoy)
        XCTAssertEqual(Darwin.chmod(decoy.path, 0o600), 0)

        let linked = realDir.appendingPathComponent("macros.json", isDirectory: false)
        try FileManager.default.createSymbolicLink(at: linked, withDestinationURL: decoy)
        XCTAssertThrowsError(
            try SafeFileStore.read0600NoFollow(at: linked, maxBytes: 1024, requirePrivateOwnerOnly: true)
        ) { error in
            guard case OwoCtlError.symlinkRefused = error else {
                return XCTFail("Expected symlinkRefused on read, got \(error)")
            }
        }
        XCTAssertThrowsError(
            try SafeFileStore.atomicWrite0600(data: Data("x".utf8), to: linked, ensureSecureParent: true)
        ) { error in
            guard case OwoCtlError.symlinkRefused = error else {
                return XCTFail("Expected symlinkRefused on write, got \(error)")
            }
        }

        let symlinkParent = root.appendingPathComponent("linked-parent", isDirectory: true)
        try FileManager.default.createSymbolicLink(at: symlinkParent, withDestinationURL: realDir)
        let nested = symlinkParent.appendingPathComponent("macros.json", isDirectory: false)
        XCTAssertThrowsError(
            try SafeFileStore.atomicWrite0600(data: Data("x".utf8), to: nested, ensureSecureParent: true)
        ) { error in
            guard case OwoCtlError.symlinkRefused = error else {
                return XCTFail("Expected symlinkRefused for ancestor write, got \(error)")
            }
        }
        XCTAssertThrowsError(
            try SafeFileStore.read0600NoFollow(at: nested, maxBytes: 1024, requirePrivateOwnerOnly: true)
        ) { error in
            guard case OwoCtlError.symlinkRefused = error else {
                return XCTFail("Expected symlinkRefused for ancestor read, got \(error)")
            }
        }
    }

    func testRefusesWorldReadableFile() throws {
        let root = try makeTempRoot(prefix: "owokit-store-mode")
        defer { try? FileManager.default.removeItem(at: root) }
        let file = root.appendingPathComponent("open.json", isDirectory: false)
        try SafeFileStore.atomicWrite0600(data: Data("secret".utf8), to: file, ensureSecureParent: true)
        XCTAssertEqual(Darwin.chmod(file.path, 0o644), 0)
        XCTAssertThrowsError(
            try SafeFileStore.read0600NoFollow(at: file, maxBytes: 1024, requirePrivateOwnerOnly: true)
        ) { error in
            guard case OwoCtlError.insecurePermissions = error else {
                return XCTFail("Expected insecurePermissions, got \(error)")
            }
        }
    }

    func testEtcAncestorPolicyMatchesInstanceLock() throws {
        XCTAssertEqual(SafePathPolicy.allowedDarwinRootAliases, ["/tmp", "/var"])
        XCTAssertFalse(SafePathPolicy.allowedDarwinRootAliases.contains("/etc"))

        var st = Darwin.stat()
        if Darwin.lstat("/etc", &st) == 0, (st.st_mode & S_IFMT) == S_IFLNK {
            XCTAssertThrowsError(try SafePathPolicy.refuseSymlinksOnAncestors("/etc/hosts")) { error in
                guard case OwoCtlError.symlinkRefused(let path) = error else {
                    return XCTFail("Expected symlinkRefused for /etc, got \(error)")
                }
                XCTAssertEqual(path, "/etc")
            }
            XCTAssertThrowsError(try InstanceLock.refuseSymlinksOnAncestors("/etc/hosts")) { error in
                guard case OwoCtlError.symlinkRefused(let path) = error else {
                    return XCTFail("InstanceLock must refuse /etc the same way, got \(error)")
                }
                XCTAssertEqual(path, "/etc")
            }
        }
    }

    func testRejectsDotDotAndControlBytes() throws {
        XCTAssertThrowsError(try SafePathPolicy.validateSafePath("/tmp/../etc/passwd")) { error in
            guard case OwoCtlError.invalidPath = error else {
                return XCTFail("Expected invalidPath for .., got \(error)")
            }
        }
        XCTAssertThrowsError(try SafePathPolicy.validateSafePath("/tmp/owo\u{0007}vault")) { error in
            guard case OwoCtlError.invalidPath = error else {
                return XCTFail("Expected invalidPath for control bytes, got \(error)")
            }
        }
        XCTAssertThrowsError(try SafePathPolicy.validateSafePath("/tmp/owo\u{007F}vault")) { error in
            guard case OwoCtlError.invalidPath = error else {
                return XCTFail("Expected invalidPath for DEL byte, got \(error)")
            }
        }
    }

    func testSafePathPolicyResolveOWOHomeAndSecureDirectories() throws {
        XCTAssertEqual(
            SafePathPolicy.resolveOWOHome(environment: ["OWO_HOME": "/tmp/custom-owo", "HOME": "/tmp/ignored"]).path,
            "/tmp/custom-owo"
        )
        XCTAssertEqual(
            SafePathPolicy.resolveOWOHome(environment: ["HOME": "/tmp/home-dir"]).path,
            "/tmp/home-dir/.owo"
        )

        let base = try makeTempRoot(prefix: "owokit-secdir")
        defer { try? FileManager.default.removeItem(at: base) }
        let nested = base.appendingPathComponent("nested", isDirectory: true)
        try SafePathPolicy.ensureSecureDirectory(nested.path)
        try SafePathPolicy.verifySecureDirectory(nested.path)

        var st = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(nested.path, &st), 0)
        XCTAssertEqual(UInt32(st.st_mode) & 0o777, 0o700)

        XCTAssertEqual(Darwin.chmod(nested.path, 0o755), 0)
        XCTAssertThrowsError(try SafePathPolicy.verifySecureDirectory(nested.path)) { err in
            guard case OwoCtlError.insecurePermissions = err else {
                return XCTFail("Expected insecurePermissions for 0755 dir, got \(err)")
            }
        }
        try SafePathPolicy.ensureSecureDirectory(nested.path)
        try SafePathPolicy.verifySecureDirectory(nested.path)

        let linkDir = base.appendingPathComponent("link-dir", isDirectory: true)
        try FileManager.default.createSymbolicLink(atPath: linkDir.path, withDestinationPath: nested.path)
        XCTAssertThrowsError(try SafePathPolicy.ensureSecureDirectory(linkDir.path)) { err in
            guard case OwoCtlError.symlinkRefused = err else {
                return XCTFail("Expected symlinkRefused for symlinked dir, got \(err)")
            }
        }
        // Trailing-slash symlink path must not bypass lstat/O_NOFOLLOW.
        XCTAssertThrowsError(try SafePathPolicy.ensureSecureDirectory(linkDir.path + "/")) { err in
            guard case OwoCtlError.symlinkRefused = err else {
                return XCTFail("Expected symlinkRefused for trailing-slash symlink dir, got \(err)")
            }
        }
        XCTAssertThrowsError(try SafePathPolicy.verifySecureDirectory(linkDir.path + "/")) { err in
            guard case OwoCtlError.symlinkRefused = err else {
                return XCTFail("Expected symlinkRefused verifying trailing-slash symlink dir, got \(err)")
            }
        }
        // URL schemes are rejected fail-closed.
        for urlScheme in ["https://evil.example/dir", "http://evil.example/dir", "FILE:///tmp/dir"] {
            XCTAssertThrowsError(try SafePathPolicy.validateSafePath(urlScheme)) { err in
                guard case OwoCtlError.invalidPath = err else {
                    return XCTFail("Expected invalidPath for URL scheme '\(urlScheme)', got \(err)")
                }
            }
            XCTAssertThrowsError(try SafePathPolicy.ensureSecureDirectory(urlScheme)) { err in
                guard case OwoCtlError.invalidPath = err else {
                    return XCTFail("Expected invalidPath in ensureSecureDirectory for '\(urlScheme)', got \(err)")
                }
            }
        }
    }
}
