import Darwin
import Foundation
import XCTest
@testable import OwoCtlSwift
@testable import OwoKit

final class CaptureStagingStoreTests: XCTestCase {
    private func makeTempDir(_ label: String) throws -> URL {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("owo-kit-cap-\(label)-\(UUID().uuidString.lowercased())", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: dir.path)
        addTeardownBlock {
            try? FileManager.default.removeItem(at: dir)
        }
        return dir
    }

    private func syntheticPNG(width: UInt32 = 64, height: UInt32 = 48) -> Data {
        func appendBE32(_ out: inout [UInt8], _ v: UInt32) {
            out.append(UInt8((v >> 24) & 0xFF))
            out.append(UInt8((v >> 16) & 0xFF))
            out.append(UInt8((v >> 8) & 0xFF))
            out.append(UInt8(v & 0xFF))
        }
        func pushChunk(_ out: inout [UInt8], _ type: [UInt8], _ data: [UInt8]) {
            appendBE32(&out, UInt32(data.count))
            out.append(contentsOf: type)
            out.append(contentsOf: data)
            var crcInput = type
            crcInput.append(contentsOf: data)
            let crc = crcInput.withUnsafeBufferPointer { CaptureStagingStore.crc32($0) }
            appendBE32(&out, crc)
        }
        var bytes = CaptureStagingStore.pngMagic
        var ihdr: [UInt8] = []
        appendBE32(&ihdr, width)
        appendBE32(&ihdr, height)
        ihdr.append(contentsOf: [8, 6, 0, 0, 0])
        pushChunk(&bytes, Array("IHDR".utf8), ihdr)
        pushChunk(&bytes, Array("IDAT".utf8), [0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01])
        pushChunk(&bytes, Array("IEND".utf8), [])
        return Data(bytes)
    }

    func testStageValidateAndPromoteDefaultAndExternalOut() throws {
        let root = try makeTempDir("promote")
        let capturesRoot = root.appendingPathComponent("owo/global/captures", isDirectory: true)
        let approvedDir = root.appendingPathComponent("approved", isDirectory: true)
        try FileManager.default.createDirectory(at: approvedDir, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: approvedDir.path)

        let png = syntheticPNG(width: 120, height: 80)

        // 1. Default capture stays inside capturesRoot with mode 0600.
        let defaultRes = try CaptureStagingStore.stageValidateAndPromote(
            pngData: png,
            capturesRoot: capturesRoot,
            prefix: "speak"
        )
        XCTAssertEqual(defaultRes.url.deletingLastPathComponent().standardizedFileURL, capturesRoot.standardizedFileURL)
        XCTAssertEqual(defaultRes.validated.width, 120)
        XCTAssertEqual(defaultRes.validated.height, 80)
        XCTAssertEqual(defaultRes.validated.sha256.count, 64)
        var st = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(defaultRes.url.path, &st), 0)
        XCTAssertEqual(st.st_mode & 0o777, 0o600)

        let beforeCount = try FileManager.default.contentsOfDirectory(atPath: capturesRoot.path).count

        // 2. External --out promotes atomically 0600 and leaves zero staging files in capturesRoot.
        let externalURL = approvedDir.appendingPathComponent("shot.png", isDirectory: false)
        let extRes = try CaptureStagingStore.stageValidateAndPromote(
            pngData: png,
            capturesRoot: capturesRoot,
            prefix: "speak",
            requestedOutPath: externalURL.path
        )
        XCTAssertEqual(extRes.url.standardizedFileURL, externalURL.standardizedFileURL)
        XCTAssertEqual(extRes.validated.sha256, defaultRes.validated.sha256)
        XCTAssertEqual(try Data(contentsOf: externalURL), png)
        XCTAssertEqual(Darwin.lstat(externalURL.path, &st), 0)
        XCTAssertEqual(st.st_mode & 0o777, 0o600)

        let afterCount = try FileManager.default.contentsOfDirectory(atPath: capturesRoot.path).count
        XCTAssertEqual(afterCount, beforeCount, "external promotion must leave zero staging files in capturesRoot")
    }

    func testUnsafeOutPathsAndCorruptPNGFailClosedBeforeStaging() throws {
        let root = try makeTempDir("reject")
        let capturesRoot = root.appendingPathComponent("owo/global/captures", isDirectory: true)
        let approvedDir = root.appendingPathComponent("approved", isDirectory: true)
        try FileManager.default.createDirectory(at: approvedDir, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: approvedDir.path)

        let keepURL = approvedDir.appendingPathComponent("keep.png", isDirectory: false)
        let original = syntheticPNG(width: 16, height: 16)
        try original.write(to: keepURL)

        // Target symlink
        let symTarget = approvedDir.appendingPathComponent("sym.png", isDirectory: false)
        try FileManager.default.createSymbolicLink(at: symTarget, withDestinationURL: keepURL)
        XCTAssertThrowsError(try CaptureStagingStore.stageValidateAndPromote(
            pngData: syntheticPNG(),
            capturesRoot: capturesRoot,
            prefix: "frame",
            requestedOutPath: symTarget.path
        )) { err in
            guard case OwoCtlError.symlinkRefused = err else {
                return XCTFail("expected symlinkRefused, got \(err)")
            }
        }
        XCTAssertEqual(try Data(contentsOf: keepURL), original)

        // Intermediate ancestor symlink
        let realSub = root.appendingPathComponent("real-anc/sub", isDirectory: true)
        try FileManager.default.createDirectory(at: realSub, withIntermediateDirectories: true)
        let linkAnc = root.appendingPathComponent("link-anc", isDirectory: true)
        try FileManager.default.createSymbolicLink(at: linkAnc, withDestinationURL: root.appendingPathComponent("real-anc"))
        let ancTarget = linkAnc.appendingPathComponent("sub/shot.png", isDirectory: false)
        XCTAssertThrowsError(try CaptureStagingStore.stageValidateAndPromote(
            pngData: syntheticPNG(),
            capturesRoot: capturesRoot,
            prefix: "frame",
            requestedOutPath: ancTarget.path
        ))
        XCTAssertFalse(FileManager.default.fileExists(atPath: realSub.appendingPathComponent("shot.png").path))

        // World-writable parent
        let worldDir = root.appendingPathComponent("world", isDirectory: true)
        try FileManager.default.createDirectory(at: worldDir, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o777], ofItemAtPath: worldDir.path)
        let worldTarget = worldDir.appendingPathComponent("shot.png", isDirectory: false)
        XCTAssertThrowsError(try CaptureStagingStore.stageValidateAndPromote(
            pngData: syntheticPNG(),
            capturesRoot: capturesRoot,
            prefix: "frame",
            requestedOutPath: worldTarget.path
        ))
        XCTAssertFalse(FileManager.default.fileExists(atPath: worldTarget.path))

        // Traversal, dot segment, relative, non-.png, /tmp direct
        for bad in [
            "\(approvedDir.path)/../escape.png",
            "\(approvedDir.path)/./dot.png",
            "relative.png",
            approvedDir.appendingPathComponent("shot.jpg").path,
            "/tmp/world-writable-direct.png",
        ] {
            XCTAssertThrowsError(try CaptureStagingStore.stageValidateAndPromote(
                pngData: syntheticPNG(),
                capturesRoot: capturesRoot,
                prefix: "frame",
                requestedOutPath: bad
            ), "must fail closed for \(bad)")
        }

        // Unsafe --out must fail before creating capturesRoot.
        XCTAssertFalse(FileManager.default.fileExists(atPath: capturesRoot.path))

        // Corrupt PNG must fail without modifying existing target.
        XCTAssertThrowsError(try CaptureStagingStore.stageValidateAndPromote(
            pngData: Data("corrupt".utf8),
            capturesRoot: capturesRoot,
            prefix: "frame",
            requestedOutPath: keepURL.path
        ))
        XCTAssertEqual(try Data(contentsOf: keepURL), original)
    }

    func testValidatePNGBytesRejectsBadMagicCrcTrailingAndDimensions() throws {
        let valid = syntheticPNG(width: 32, height: 24)
        let parsed = try CaptureStagingStore.validatePNGBytes(valid)
        XCTAssertEqual(parsed.width, 32)
        XCTAssertEqual(parsed.height, 24)

        var badMagic = valid
        badMagic[0] = 0x00
        XCTAssertThrowsError(try CaptureStagingStore.validatePNGBytes(badMagic))

        var badCrc = valid
        badCrc[badCrc.count - 1] ^= 0xFF
        XCTAssertThrowsError(try CaptureStagingStore.validatePNGBytes(badCrc))

        var trailing = valid
        trailing.append(0x42)
        XCTAssertThrowsError(try CaptureStagingStore.validatePNGBytes(trailing))

        XCTAssertThrowsError(try CaptureStagingStore.validatePNGBytes(syntheticPNG(width: 0, height: 10)))
        XCTAssertThrowsError(try CaptureStagingStore.validatePNGBytes(syntheticPNG(width: 16_385, height: 10)))
    }

    func testCapturesRootWorldWritableTraversalPrefixDotfileAndPreExistingPreserved() throws {
        let root = try makeTempDir("hardening")
        let approvedDir = root.appendingPathComponent("approved", isDirectory: true)
        try FileManager.default.createDirectory(at: approvedDir, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: approvedDir.path)

        // 1. Existing 0777 capturesRoot MUST fail closed without silently chmodding it to 0700.
        let worldCaptures = root.appendingPathComponent("world-owo/global/captures", isDirectory: true)
        try FileManager.default.createDirectory(at: worldCaptures, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o777], ofItemAtPath: worldCaptures.path)
        XCTAssertThrowsError(try CaptureStagingStore.stageValidateAndPromote(
            pngData: syntheticPNG(),
            capturesRoot: worldCaptures,
            prefix: "speak"
        ))
        var st = Darwin.stat()
        XCTAssertEqual(Darwin.lstat(worldCaptures.path, &st), 0)
        XCTAssertEqual(st.st_mode & 0o777, 0o777, "world-writable capturesRoot must not be silently chmodded")

        // 2. Traversal `..` in capturesRoot must fail closed (must not be collapsed by standardizedFileURL).
        let traversalCaptures = URL(fileURLWithPath: "\(root.path)/sub/../captures", isDirectory: true)
        XCTAssertThrowsError(try CaptureStagingStore.stageValidateAndPromote(
            pngData: syntheticPNG(),
            capturesRoot: traversalCaptures,
            prefix: "speak"
        ))

        // 3. Relative OWO_HOME must fail closed instead of anchoring to CWD.
        XCTAssertThrowsError(try CaptureStagingStore.stageValidateAndPromote(
            pngData: syntheticPNG(),
            capturesRoot: nil,
            prefix: "speak",
            environment: ["OWO_HOME": "relative/owo"]
        ))

        // 4. Empty-stem dotfile `/.png` and invalid prefixes must fail closed.
        XCTAssertThrowsError(try CaptureStagingStore.validateOutPath("\(approvedDir.path)/.png"))
        for badPrefix in ["", "../escape", "a/b", "bad.prefix"] {
            XCTAssertThrowsError(try CaptureStagingStore.stageValidateAndPromote(
                pngData: syntheticPNG(),
                capturesRoot: root.appendingPathComponent("ok-owo/global/captures", isDirectory: true),
                prefix: badPrefix
            ), "invalid prefix '\(badPrefix)' must fail closed")
        }
    }
}
