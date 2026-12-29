import CryptoKit
import Darwin
import Foundation
import OwoCtlSwift

/// Validated PNG metadata produced by `CaptureStagingStore`.
public struct ValidatedCapturePNG: Sendable, Equatable {
    public let width: Int
    public let height: Int
    public let sha256: String

    public init(width: Int, height: Int, sha256: String) {
        self.width = width
        self.height = height
        self.sha256 = sha256
    }
}

/// Unified three-step capture staging, validation, and atomic `0600` promotion policy (`CHARTER.md` §9).
///
/// Shared across Swift visual surfaces (`OwO Speak`, `OwO Frame`) and aligned with Rust `owo_ctl::capture`
/// and RuneLite Java `ScreenshotCaptureHandler`:
/// 1. **Stage:** Write raw capture PNG strictly inside `~/.owo/global/captures/` (`0700` dir, `0600` atomic `O_NOFOLLOW`).
/// 2. **Validate:** Verify regular non-symlink `0600` file, `<= 16 MiB`, PNG magic, unique 13-byte `IHDR`,
///    chunk CRC-32, `IDAT`, zero-length `IEND`, and SHA-256.
/// 3. **Promote:** When a caller supplies an external `--out` path, validate it upfront (absolute `.png`,
///    no `.`/`..`, no target or ancestor symlinks outside Darwin `/tmp`/`/var`, non-world-writable parent),
///    atomically promote `0600` via pinned `O_NOFOLLOW` directory FDs (`renameat` + `EXDEV` temp+rename fallback),
///    and clean up the staging file on completion or error.
public enum CaptureStagingStore {
    /// Standard 8-byte PNG signature (`\x89PNG\r\n\x1a\n`).
    public static let pngMagic: [UInt8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]

    /// Maximum allowed capture PNG file size (`16 MiB`).
    public static let maxPngBytes: Int = 16 * 1024 * 1024

    /// Default maximum allowed capture PNG dimension (`1...16384`).
    public static let defaultMaxPngDimension: Int = 16_384

    private static let crc32Table: [UInt32] = {
        (0..<256).map { i -> UInt32 in
            var c = UInt32(i)
            for _ in 0..<8 {
                if (c & 1) != 0 {
                    c = 0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >>= 1
                }
            }
            return c
        }
    }()

    /// Resolves and validates `~/.owo/global/captures` via `$OWO_HOME/global/captures` ->
    /// `$HOME/.owo/global/captures`, failing closed on relative or unsafe env paths.
    public static func resolveDefaultCapturesRoot(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) throws -> URL {
        let owoHomePath: String
        if let raw = environment["OWO_HOME"], !raw.isEmpty {
            try validateAbsoluteDirSyntax(raw, label: "OWO_HOME")
            owoHomePath = SafePathPolicy.collapseRepeatedSlashes(raw)
        } else if let home = environment["HOME"], !home.isEmpty {
            try validateAbsoluteDirSyntax(home, label: "HOME")
            owoHomePath = SafePathPolicy.collapseRepeatedSlashes(home + "/.owo")
        } else {
            let fallback = FileManager.default.homeDirectoryForCurrentUser.path
            try validateAbsoluteDirSyntax(fallback, label: "HOME")
            owoHomePath = SafePathPolicy.collapseRepeatedSlashes(fallback + "/.owo")
        }
        return URL(fileURLWithPath: owoHomePath + "/global/captures", isDirectory: true)
    }

    /// Resolves `~/.owo/global/captures` via `$OWO_HOME/global/captures` -> `$HOME/.owo/global/captures`.
    public static func defaultCapturesRoot(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        if let resolved = try? resolveDefaultCapturesRoot(environment: environment) {
            return resolved
        }
        return FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent(".owo", isDirectory: true)
            .appendingPathComponent("global", isDirectory: true)
            .appendingPathComponent("captures", isDirectory: true)
    }

    /// Pure syntax validation for `--out` paths (zero filesystem syscalls; safe for DTO validation).
    /// Returns the collapsed absolute path string.
    @discardableResult
    public static func validateOutPathSyntax(_ rawPath: String) throws -> String {
        let utf8 = Array(rawPath.utf8)
        guard utf8.count >= 2 && utf8.count <= 1024 else {
            throw OwoCtlError.invalidPath(path: rawPath, reason: "out_path length must be 2..=1024 bytes")
        }
        guard rawPath.hasPrefix("/"), !rawPath.hasSuffix("/") else {
            throw OwoCtlError.invalidPath(path: rawPath, reason: "out_path must be an absolute file path")
        }
        if utf8.contains(where: { $0 < 0x20 || $0 == 0x7F }) {
            throw OwoCtlError.invalidPath(path: rawPath, reason: "out_path must not contain NUL or control bytes")
        }
        for segment in rawPath.split(separator: "/") where segment == "." || segment == ".." {
            throw OwoCtlError.invalidPath(path: rawPath, reason: "out_path must not contain '.' or '..' segments")
        }

        let collapsed = SafePathPolicy.collapseRepeatedSlashes(rawPath)
        let leafName = (collapsed as NSString).lastPathComponent
        guard leafName.count > 4, leafName != "/", leafName.lowercased().hasSuffix(".png") else {
            throw OwoCtlError.invalidPath(path: rawPath, reason: "out_path must end with a non-empty .png filename")
        }
        if leafName.utf8.count > 255 {
            throw OwoCtlError.invalidPath(path: rawPath, reason: "out_path filename exceeds NAME_MAX")
        }
        return collapsed
    }

    /// Validates a caller-supplied `--out` path without creating, modifying, or truncating any file.
    ///
    /// Rejects relative paths, `.`/`..`, NUL/control bytes, non-`.png` extensions, target or ancestor
    /// symlinks (permitting only Darwin `/tmp` and `/var` as non-terminal root aliases), missing or
    /// world-writable parent directories, and existing symlink or non-regular target entries.
    public static func validateOutPath(_ rawPath: String) throws -> URL {
        let collapsed = try validateOutPathSyntax(rawPath)
        let leafName = (collapsed as NSString).lastPathComponent

        try SafePathPolicy.refuseSymlinksOnAncestors(collapsed, allowRootAliasesOnTerminal: false)

        let parentPath = SafePathPolicy.parentDirectory(of: collapsed)
        let parentFD = try openDirNoFollow(parentPath)
        defer { _ = Darwin.close(parentFD) }

        try verifyNotWorldWritableDirectory(fd: parentFD, path: parentPath)
        try verifyTargetSlotNoFollow(dirFD: parentFD, leafName: leafName, fullPath: collapsed)

        return URL(fileURLWithPath: collapsed, isDirectory: false)
    }

    /// Computes standard IEEE 802.3 CRC-32 over a byte slice.
    public static func crc32(_ bytes: UnsafeBufferPointer<UInt8>) -> UInt32 {
        var crc: UInt32 = 0xFFFF_FFFF
        for b in bytes {
            let idx = Int((crc ^ UInt32(b)) & 0xFF)
            crc = crc32Table[idx] ^ (crc >> 8)
        }
        return crc ^ 0xFFFF_FFFF
    }

    /// Validates PNG bytes strictly (`<= 16 MiB`, magic, unique 13-byte `IHDR` in `1...maxDimension`,
    /// per-chunk CRC-32, >= 1 `IDAT`, zero-length `IEND`, zero trailing bytes, lowercase hex SHA-256).
    public static func validatePNGBytes(
        _ data: Data,
        maxDimension: Int = defaultMaxPngDimension
    ) throws -> ValidatedCapturePNG {
        guard data.count <= maxPngBytes else {
            throw OwoCtlError.invalidParams("PNG size \(data.count) exceeds \(maxPngBytes) byte cap")
        }
        guard data.count >= pngMagic.count + 25 else {
            throw OwoCtlError.invalidParams("PNG payload is truncated or too small")
        }

        return try data.withUnsafeBytes { rawBuf -> ValidatedCapturePNG in
            let bytes = rawBuf.bindMemory(to: UInt8.self)
            for i in 0..<pngMagic.count where bytes[i] != pngMagic[i] {
                throw OwoCtlError.invalidParams("invalid PNG magic header")
            }

            var offset = pngMagic.count
            var ihdrDims: (width: Int, height: Int)?
            var sawIdat = false
            var sawIend = false

            while offset < bytes.count {
                let (headerEnd, headerOverflow) = offset.addingReportingOverflow(8)
                guard !headerOverflow, headerEnd <= bytes.count else {
                    throw OwoCtlError.invalidParams("truncated PNG chunk header")
                }

                let chunkLenU32 = readBEU32(bytes, at: offset)
                let chunkLen = Int(chunkLenU32)
                let (dataEnd, dataOverflow) = headerEnd.addingReportingOverflow(chunkLen)
                let (crcEnd, crcOverflow) = dataEnd.addingReportingOverflow(4)
                guard !dataOverflow, !crcOverflow, crcEnd <= bytes.count else {
                    throw OwoCtlError.invalidParams("truncated PNG chunk data or CRC")
                }

                let expectedCrc = readBEU32(bytes, at: dataEnd)
                let crcSlice = UnsafeBufferPointer(
                    start: bytes.baseAddress?.advanced(by: offset + 4),
                    count: dataEnd - (offset + 4)
                )
                let computedCrc = crc32(crcSlice)
                guard computedCrc == expectedCrc else {
                    throw OwoCtlError.invalidParams("PNG chunk CRC-32 mismatch")
                }

                let t0 = bytes[offset + 4]
                let t1 = bytes[offset + 5]
                let t2 = bytes[offset + 6]
                let t3 = bytes[offset + 7]
                let isIhdr = (t0 == 0x49 && t1 == 0x48 && t2 == 0x44 && t3 == 0x52) // IHDR
                let isIdat = (t0 == 0x49 && t1 == 0x44 && t2 == 0x41 && t3 == 0x54) // IDAT
                let isIend = (t0 == 0x49 && t1 == 0x45 && t2 == 0x4E && t3 == 0x44) // IEND

                if ihdrDims == nil {
                    guard isIhdr, chunkLen == 13 else {
                        throw OwoCtlError.invalidParams("first PNG chunk must be a 13-byte IHDR")
                    }
                    let width = Int(readBEU32(bytes, at: headerEnd))
                    let height = Int(readBEU32(bytes, at: headerEnd + 4))
                    guard width >= 1, width <= maxDimension, height >= 1, height <= maxDimension else {
                        throw OwoCtlError.invalidParams(
                            "PNG IHDR dimensions \(width)x\(height) outside 1..=\(maxDimension)"
                        )
                    }
                    ihdrDims = (width, height)
                } else if isIhdr {
                    throw OwoCtlError.invalidParams("duplicate PNG IHDR chunk")
                } else if isIdat {
                    sawIdat = true
                } else if isIend {
                    guard chunkLen == 0 else {
                        throw OwoCtlError.invalidParams("PNG IEND chunk must have zero length")
                    }
                    sawIend = true
                    offset = crcEnd
                    break
                }

                offset = crcEnd
            }

            guard let dims = ihdrDims else {
                throw OwoCtlError.invalidParams("PNG missing IHDR chunk")
            }
            guard sawIdat else {
                throw OwoCtlError.invalidParams("PNG missing IDAT image data chunk")
            }
            guard sawIend else {
                throw OwoCtlError.invalidParams("PNG missing IEND terminator chunk")
            }
            guard offset == bytes.count else {
                throw OwoCtlError.invalidParams("unexpected trailing bytes after PNG IEND chunk")
            }

            let digest = SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
            return ValidatedCapturePNG(width: dims.width, height: dims.height, sha256: digest)
        }
    }

    /// Executes the full three-step capture policy:
    /// 1. Upfront validation of `prefix`, `requestedOutPath`, and PNG payload (zero disk writes on invalid inputs).
    /// 2. Atomic `0600` staging inside `capturesRoot` (`0700` dir, `O_NOFOLLOW`, fail-closed on world-writable dirs).
    /// 3. On-disk `O_NOFOLLOW` `0600` owner-UID and byte-equality verification.
    /// 4. Atomic `0600` dirfd promotion to `requestedOutPath` when supplied (cleaning up staging on success/error).
    public static func stageValidateAndPromote(
        pngData: Data,
        capturesRoot: URL? = nil,
        prefix: String,
        requestedOutPath: String? = nil,
        defaultFilename: String? = nil,
        maxDimension: Int = defaultMaxPngDimension,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) throws -> (url: URL, validated: ValidatedCapturePNG) {
        try validatePrefix(prefix)
        let externalTarget: URL?
        if let requestedOutPath {
            externalTarget = try validateOutPath(requestedOutPath)
        } else {
            externalTarget = nil
        }

        // Reject malformed PNG bytes once before touching disk.
        let validated = try validatePNGBytes(pngData, maxDimension: maxDimension)

        let rawRootPath: String
        if let capturesRoot {
            rawRootPath = capturesRoot.path
            try validateAbsoluteDirSyntax(rawRootPath, label: "capturesRoot")
        } else {
            rawRootPath = try resolveDefaultCapturesRoot(environment: environment).path
        }
        let rootPath = SafePathPolicy.collapseRepeatedSlashes(rawRootPath)
        try ensurePrivateCapturesRoot(rootPath)

        let stageName: String
        let isFreshUniqueName: Bool
        if externalTarget != nil {
            stageName = "\(prefix)-stage-\(UUID().uuidString.lowercased()).png"
            isFreshUniqueName = true
        } else if let defaultFilename {
            guard defaultFilename.count > 4,
                  !defaultFilename.contains("/"),
                  defaultFilename != ".",
                  defaultFilename != "..",
                  defaultFilename.lowercased().hasSuffix(".png")
            else {
                throw OwoCtlError.invalidPath(path: defaultFilename, reason: "invalid default capture filename")
            }
            stageName = defaultFilename
            isFreshUniqueName = false
        } else {
            stageName = "\(prefix)-\(UUID().uuidString.lowercased()).png"
            isFreshUniqueName = true
        }

        let stagedURL = URL(fileURLWithPath: rootPath, isDirectory: true)
            .appendingPathComponent(stageName, isDirectory: false)
        var existedBeforeWrite = false
        if !isFreshUniqueName {
            var st = Darwin.stat()
            existedBeforeWrite = (Darwin.lstat(stagedURL.path, &st) == 0)
        }
        var shouldCleanupStaged = false
        defer {
            if shouldCleanupStaged {
                unlinkRegularFileBestEffort(parentPath: rootPath, leafName: stageName)
            }
        }

        try SafeFileStore.atomicWrite0600(data: pngData, to: stagedURL, ensureSecureParent: false)
        shouldCleanupStaged = isFreshUniqueName || !existedBeforeWrite

        guard let verifiedBytes = try SafeFileStore.read0600NoFollow(
            at: stagedURL,
            maxBytes: maxPngBytes,
            requirePrivateOwnerOnly: true
        ) else {
            throw OwoCtlError.invalidPath(path: stagedURL.path, reason: "staged capture file disappeared")
        }
        guard verifiedBytes == pngData else {
            throw OwoCtlError.invalidParams("staged capture diverged on disk during verification")
        }

        if let target = externalTarget {
            try promoteStagedPNG(
                stagedParentPath: rootPath,
                stagedLeafName: stageName,
                targetURL: target,
                pngBytes: verifiedBytes
            )
            shouldCleanupStaged = false
            return (target, validated)
        }

        shouldCleanupStaged = false
        return (stagedURL, validated)
    }

    // MARK: - Private Helpers

    private static func validatePrefix(_ prefix: String) throws {
        let bytes = Array(prefix.utf8)
        guard !bytes.isEmpty, bytes.count <= 64 else {
            throw OwoCtlError.invalidPath(path: prefix, reason: "capture prefix must be 1..=64 ASCII characters")
        }
        for b in bytes {
            let ok = (b >= 0x30 && b <= 0x39)
                || (b >= 0x41 && b <= 0x5A)
                || (b >= 0x61 && b <= 0x7A)
                || b == 0x2D
                || b == 0x5F
            if !ok {
                throw OwoCtlError.invalidPath(path: prefix, reason: "capture prefix must contain only [A-Za-z0-9_-]")
            }
        }
    }

    private static func validateAbsoluteDirSyntax(_ rawPath: String, label: String) throws {
        let utf8 = Array(rawPath.utf8)
        guard !utf8.isEmpty, rawPath.hasPrefix("/") else {
            throw OwoCtlError.invalidPath(path: rawPath, reason: "\(label) must be an absolute path")
        }
        if utf8.contains(where: { $0 == 0 || $0 < 0x20 || $0 == 0x7F }) {
            throw OwoCtlError.invalidPath(path: rawPath, reason: "\(label) must not contain NUL or control bytes")
        }
        for segment in rawPath.split(separator: "/") where segment == "." || segment == ".." {
            throw OwoCtlError.invalidPath(path: rawPath, reason: "\(label) must not contain '.' or '..' segments")
        }
    }

    /// Mirrors Rust `owo_ctl::capture::ensure_captures_dir`: validates raw path + ancestors,
    /// fails closed on existing world-writable (`0o002`), special-bit (`0o7000`), or foreign-owned
    /// directories instead of silently `fchmod`ing them, and creates missing directories with `0700`.
    private static func ensurePrivateCapturesRoot(_ rootPath: String) throws {
        try SafePathPolicy.refuseSymlinksOnAncestors(rootPath, allowRootAliasesOnTerminal: false)

        // When laid out as `<owo_home>/global/captures`, enforce the same private-dir policy on
        // `<owo_home>` and `<owo_home>/global` before creating/verifying `captures`.
        let leaf = (rootPath as NSString).lastPathComponent
        let parent = SafePathPolicy.parentDirectory(of: rootPath)
        let parentLeaf = (parent as NSString).lastPathComponent
        if leaf == "captures", parentLeaf == "global" {
            let owoHome = SafePathPolicy.parentDirectory(of: parent)
            if !owoHome.isEmpty, owoHome != "/" {
                try ensureSinglePrivateDir(owoHome)
            }
            try ensureSinglePrivateDir(parent)
        }
        try ensureSinglePrivateDir(rootPath)
    }

    private static func ensureSinglePrivateDir(_ dirPath: String) throws {
        try SafePathPolicy.refuseSymlinksOnAncestors(dirPath, allowRootAliasesOnTerminal: false)
        var st = Darwin.stat()
        let euid = Darwin.geteuid()
        if Darwin.lstat(dirPath, &st) == 0 {
            let ftype = st.st_mode & S_IFMT
            if ftype == S_IFLNK {
                throw OwoCtlError.symlinkRefused(dirPath)
            }
            if ftype != S_IFDIR {
                throw OwoCtlError.invalidPath(path: dirPath, reason: "capture directory path is not a directory")
            }
            let mode = UInt32(st.st_mode) & 0o7777
            if st.st_uid != euid {
                throw OwoCtlError.insecurePermissions(
                    path: dirPath,
                    mode: mode,
                    uid: st.st_uid,
                    expectedUid: euid,
                    reason: "capture directory is not owned by the current effective user"
                )
            }
            if (mode & 0o7000) != 0 {
                throw OwoCtlError.insecurePermissions(
                    path: dirPath,
                    mode: mode,
                    uid: st.st_uid,
                    expectedUid: euid,
                    reason: "capture directory has disallowed special mode bits"
                )
            }
            if (mode & 0o002) != 0 {
                throw OwoCtlError.insecurePermissions(
                    path: dirPath,
                    mode: mode,
                    uid: st.st_uid,
                    expectedUid: euid,
                    reason: "capture directory is world-writable"
                )
            }
        } else if errno == ENOENT {
            try createDirChain0700(dirPath)
        } else {
            throw SafeFileStore.ioError(context: "lstat(dir)", code: errno, path: dirPath)
        }

        let dirFD = try openDirNoFollow(dirPath)
        defer { _ = Darwin.close(dirFD) }
        var fdStat = Darwin.stat()
        guard Darwin.fstat(dirFD, &fdStat) == 0 else {
            throw SafeFileStore.ioError(context: "fstat(dir)", code: errno, path: dirPath)
        }
        guard (fdStat.st_mode & S_IFMT) == S_IFDIR else {
            throw OwoCtlError.invalidPath(path: dirPath, reason: "capture directory is not a directory")
        }
        let fullMode = UInt32(fdStat.st_mode) & 0o7777
        if fdStat.st_uid != euid {
            throw OwoCtlError.insecurePermissions(
                path: dirPath,
                mode: fullMode,
                uid: fdStat.st_uid,
                expectedUid: euid,
                reason: "capture directory is not owned by the current effective user"
            )
        }
        if (fullMode & 0o7000) != 0 || (fullMode & 0o002) != 0 {
            throw OwoCtlError.insecurePermissions(
                path: dirPath,
                mode: fullMode,
                uid: fdStat.st_uid,
                expectedUid: euid,
                reason: "capture directory has world-writable or special mode bits"
            )
        }
        if fullMode != 0o700 {
            guard Darwin.fchmod(dirFD, mode_t(0o700)) == 0 else {
                throw SafeFileStore.ioError(context: "fchmod 0700", code: errno, path: dirPath)
            }
        }
    }

    private static func createDirChain0700(_ dirPath: String) throws {
        var missing: [String] = []
        var cursor = dirPath
        while cursor != "/" && !cursor.isEmpty {
            var st = Darwin.stat()
            if Darwin.lstat(cursor, &st) == 0 {
                if (st.st_mode & S_IFMT) == S_IFLNK {
                    if !SafePathPolicy.allowedDarwinRootAliases.contains(cursor) {
                        throw OwoCtlError.symlinkRefused(cursor)
                    }
                }
                break
            }
            if errno != ENOENT {
                throw SafeFileStore.ioError(context: "lstat(mkdir)", code: errno, path: cursor)
            }
            missing.append(cursor)
            let parent = SafePathPolicy.parentDirectory(of: cursor)
            if parent == cursor { break }
            cursor = parent
        }
        for path in missing.reversed() {
            if Darwin.mkdir(path, mode_t(0o700)) != 0 {
                let code = errno
                if code != EEXIST {
                    throw SafeFileStore.ioError(context: "mkdir", code: code, path: path)
                }
            }
        }
    }

    private static func readBEU32(_ bytes: UnsafeBufferPointer<UInt8>, at index: Int) -> UInt32 {
        (UInt32(bytes[index]) << 24)
            | (UInt32(bytes[index + 1]) << 16)
            | (UInt32(bytes[index + 2]) << 8)
            | UInt32(bytes[index + 3])
    }

    private static func openDirNoFollow(_ path: String) throws -> Int32 {
        let fd = Darwin.open(path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        guard fd >= 0 else {
            let code = errno
            if code == ELOOP {
                throw OwoCtlError.symlinkRefused(path)
            }
            throw SafeFileStore.ioError(context: "open(dir)", code: code, path: path)
        }
        return fd
    }

    private static func verifyNotWorldWritableDirectory(fd: Int32, path: String) throws {
        var st = Darwin.stat()
        guard Darwin.fstat(fd, &st) == 0 else {
            throw SafeFileStore.ioError(context: "fstat(dir)", code: errno, path: path)
        }
        guard (st.st_mode & S_IFMT) == S_IFDIR else {
            throw OwoCtlError.invalidPath(path: path, reason: "out_path parent must be a directory")
        }
        let mode = UInt32(st.st_mode) & 0o7777
        if (mode & 0o002) != 0 {
            throw OwoCtlError.insecurePermissions(
                path: path,
                mode: mode,
                uid: st.st_uid,
                expectedUid: Darwin.geteuid(),
                reason: "out_path parent directory is world-writable"
            )
        }
    }

    private static func verifyTargetSlotNoFollow(dirFD: Int32, leafName: String, fullPath: String) throws {
        var st = Darwin.stat()
        if Darwin.fstatat(dirFD, leafName, &st, AT_SYMLINK_NOFOLLOW) == 0 {
            let ftype = st.st_mode & S_IFMT
            if ftype == S_IFLNK {
                throw OwoCtlError.symlinkRefused(fullPath)
            }
            if ftype != S_IFREG {
                throw OwoCtlError.invalidPath(path: fullPath, reason: "out_path refuses non-regular target")
            }
            return
        }
        let code = errno
        if code == ENOENT {
            return
        }
        throw SafeFileStore.ioError(context: "fstatat(target)", code: code, path: fullPath)
    }

    private static func promoteStagedPNG(
        stagedParentPath: String,
        stagedLeafName: String,
        targetURL: URL,
        pngBytes: Data
    ) throws {
        let targetPath = SafePathPolicy.collapseRepeatedSlashes(targetURL.path)
        try SafePathPolicy.refuseSymlinksOnAncestors(targetPath, allowRootAliasesOnTerminal: false)
        let targetParentPath = SafePathPolicy.parentDirectory(of: targetPath)
        let targetLeafName = (targetPath as NSString).lastPathComponent

        let stagedDirFD = try openDirNoFollow(stagedParentPath)
        defer { _ = Darwin.close(stagedDirFD) }
        let targetDirFD = try openDirNoFollow(targetParentPath)
        defer { _ = Darwin.close(targetDirFD) }

        try verifyNotWorldWritableDirectory(fd: targetDirFD, path: targetParentPath)
        try verifyTargetSlotNoFollow(dirFD: targetDirFD, leafName: targetLeafName, fullPath: targetPath)

        if Darwin.renameat(stagedDirFD, stagedLeafName, targetDirFD, targetLeafName) == 0 {
            _ = Darwin.fsync(targetDirFD)
            return
        }

        let code = errno
        if code == EXDEV {
            try promoteViaDirFDTempRename(
                targetDirFD: targetDirFD,
                targetLeafName: targetLeafName,
                targetPath: targetPath,
                pngBytes: pngBytes
            )
            _ = Darwin.unlinkat(stagedDirFD, stagedLeafName, 0)
            return
        }
        throw SafeFileStore.ioError(context: "renameat(promote)", code: code, path: targetPath)
    }

    private static func promoteViaDirFDTempRename(
        targetDirFD: Int32,
        targetLeafName: String,
        targetPath: String,
        pngBytes: Data
    ) throws {
        let tmpName = ".owo-cap-promote-\(UUID().uuidString.lowercased()).tmp"
        let tmpFD = Darwin.openat(
            targetDirFD,
            tmpName,
            O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
            mode_t(0o600)
        )
        guard tmpFD >= 0 else {
            let code = errno
            if code == ELOOP {
                throw OwoCtlError.symlinkRefused(targetPath)
            }
            throw SafeFileStore.ioError(context: "openat(promote-tmp)", code: code, path: targetPath)
        }

        var renamed = false
        var tmpOpen = true
        defer {
            if tmpOpen { _ = Darwin.close(tmpFD) }
            if !renamed { _ = Darwin.unlinkat(targetDirFD, tmpName, 0) }
        }

        guard Darwin.fchmod(tmpFD, mode_t(0o600)) == 0 else {
            throw SafeFileStore.ioError(context: "fchmod(promote-tmp)", code: errno, path: targetPath)
        }
        try SafeFileStore.writeAll(fd: tmpFD, data: pngBytes, path: targetPath)
        guard Darwin.fsync(tmpFD) == 0 else {
            throw SafeFileStore.ioError(context: "fsync(promote-tmp)", code: errno, path: targetPath)
        }
        guard Darwin.close(tmpFD) == 0 else {
            tmpOpen = false
            throw SafeFileStore.ioError(context: "close(promote-tmp)", code: errno, path: targetPath)
        }
        tmpOpen = false

        try verifyTargetSlotNoFollow(dirFD: targetDirFD, leafName: targetLeafName, fullPath: targetPath)
        guard Darwin.renameat(targetDirFD, tmpName, targetDirFD, targetLeafName) == 0 else {
            throw SafeFileStore.ioError(context: "renameat(promote-exdev)", code: errno, path: targetPath)
        }
        renamed = true
        _ = Darwin.fsync(targetDirFD)
    }

    private static func unlinkRegularFileBestEffort(parentPath: String, leafName: String) {
        let dirFD = Darwin.open(parentPath, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        guard dirFD >= 0 else { return }
        defer { _ = Darwin.close(dirFD) }
        var st = Darwin.stat()
        if Darwin.fstatat(dirFD, leafName, &st, AT_SYMLINK_NOFOLLOW) == 0,
           (st.st_mode & S_IFMT) == S_IFREG
        {
            _ = Darwin.unlinkat(dirFD, leafName, 0)
        }
    }
}
