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

    /// Resolves `~/.owo/global/captures` via `$OWO_HOME/global/captures` -> `$HOME/.owo/global/captures`.
    public static func defaultCapturesRoot(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        let owoHome: URL
        if let raw = environment["OWO_HOME"], !raw.isEmpty {
            owoHome = URL(fileURLWithPath: raw, isDirectory: true)
        } else if let home = environment["HOME"], !home.isEmpty {
            owoHome = URL(fileURLWithPath: home, isDirectory: true)
                .appendingPathComponent(".owo", isDirectory: true)
        } else {
            owoHome = FileManager.default.homeDirectoryForCurrentUser
                .appendingPathComponent(".owo", isDirectory: true)
        }
        return owoHome
            .appendingPathComponent("global", isDirectory: true)
            .appendingPathComponent("captures", isDirectory: true)
    }

    /// Validates a caller-supplied `--out` path without creating, modifying, or truncating any file.
    ///
    /// Rejects relative paths, `.`/`..`, NUL/control bytes, non-`.png` extensions, target or ancestor
    /// symlinks (permitting only Darwin `/tmp` and `/var` as non-terminal root aliases), missing or
    /// world-writable parent directories, and existing symlink or non-regular target entries.
    public static func validateOutPath(_ rawPath: String) throws -> URL {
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
        guard !leafName.isEmpty, leafName != "/", leafName.lowercased().hasSuffix(".png") else {
            throw OwoCtlError.invalidPath(path: rawPath, reason: "out_path must end with .png")
        }
        if leafName.utf8.count > 255 {
            throw OwoCtlError.invalidPath(path: rawPath, reason: "out_path filename exceeds NAME_MAX")
        }

        try refuseSymlinksStrict(collapsed)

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
    /// 1. Upfront validation of `requestedOutPath` (zero disk writes on invalid path).
    /// 2. Atomic `0600` staging inside `capturesRoot` (`0700` dir, `O_NOFOLLOW`).
    /// 3. On-disk `O_NOFOLLOW` `0600` read-back + strict PNG & SHA-256 validation.
    /// 4. Atomic `0600` dirfd promotion to `requestedOutPath` when supplied (cleaning up staging on success/error).
    public static func stageValidateAndPromote(
        pngData: Data,
        capturesRoot: URL? = nil,
        prefix: String,
        requestedOutPath: String? = nil,
        defaultFilename: String? = nil,
        maxDimension: Int = defaultMaxPngDimension
    ) throws -> (url: URL, validated: ValidatedCapturePNG) {
        let externalTarget: URL?
        if let requestedOutPath {
            externalTarget = try validateOutPath(requestedOutPath)
        } else {
            externalTarget = nil
        }

        // Reject malformed PNG bytes before touching disk.
        _ = try validatePNGBytes(pngData, maxDimension: maxDimension)

        let rootURL = (capturesRoot ?? defaultCapturesRoot()).standardizedFileURL
        let rootPath = SafePathPolicy.collapseRepeatedSlashes(rootURL.path)
        try refuseSymlinksStrict(rootPath)
        try OwoCtlSwift.ensureSocketDir(rootPath)

        let stageName: String
        if externalTarget != nil {
            stageName = "\(prefix)-stage-\(UUID().uuidString.lowercased()).png"
        } else if let defaultFilename {
            guard !defaultFilename.isEmpty,
                  !defaultFilename.contains("/"),
                  defaultFilename != ".",
                  defaultFilename != "..",
                  defaultFilename.lowercased().hasSuffix(".png")
            else {
                throw OwoCtlError.invalidPath(path: defaultFilename, reason: "invalid default capture filename")
            }
            stageName = defaultFilename
        } else {
            stageName = "\(prefix)-\(UUID().uuidString.lowercased()).png"
        }

        let stagedURL = URL(fileURLWithPath: rootPath, isDirectory: true)
            .appendingPathComponent(stageName, isDirectory: false)
        var shouldCleanupStaged = true
        defer {
            if shouldCleanupStaged {
                unlinkRegularFileBestEffort(parentPath: rootPath, leafName: stageName)
            }
        }

        try SafeFileStore.atomicWrite0600(data: pngData, to: stagedURL, ensureSecureParent: true)

        guard let verifiedBytes = try SafeFileStore.read0600NoFollow(
            at: stagedURL,
            maxBytes: maxPngBytes,
            requirePrivateOwnerOnly: true
        ) else {
            throw OwoCtlError.invalidPath(path: stagedURL.path, reason: "staged capture file disappeared")
        }
        let validated = try validatePNGBytes(verifiedBytes, maxDimension: maxDimension)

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

    private static func readBEU32(_ bytes: UnsafeBufferPointer<UInt8>, at index: Int) -> UInt32 {
        (UInt32(bytes[index]) << 24)
            | (UInt32(bytes[index + 1]) << 16)
            | (UInt32(bytes[index + 2]) << 8)
            | UInt32(bytes[index + 3])
    }

    /// Rejects symlinks on `path` and every ancestor, allowing `/tmp` and `/var` ONLY as non-terminal ancestors.
    private static func refuseSymlinksStrict(_ collapsedPath: String) throws {
        try SafePathPolicy.validateSafePath(collapsedPath)
        var current = collapsedPath
        var isTerminal = true
        var visited = Set<String>()
        while !current.isEmpty && current != "/" && !visited.contains(current) {
            visited.insert(current)
            var st = Darwin.stat()
            if Darwin.lstat(current, &st) == 0, (st.st_mode & S_IFMT) == S_IFLNK {
                let allowedRootAlias = !isTerminal && SafePathPolicy.allowedDarwinRootAliases.contains(current)
                if !allowedRootAlias {
                    throw OwoCtlError.symlinkRefused(current)
                }
            }
            let parent = (current as NSString).deletingLastPathComponent
            if parent == current { break }
            current = parent
            isTerminal = false
        }
    }

    private static func openDirNoFollow(_ path: String) throws -> Int32 {
        let fd = Darwin.open(path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        guard fd >= 0 else {
            let code = errno
            if code == ELOOP {
                throw OwoCtlError.symlinkRefused(path)
            }
            throw ioError(context: "open(dir)", code: code, path: path)
        }
        return fd
    }

    private static func verifyNotWorldWritableDirectory(fd: Int32, path: String) throws {
        var st = Darwin.stat()
        guard Darwin.fstat(fd, &st) == 0 else {
            throw ioError(context: "fstat(dir)", code: errno, path: path)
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
        throw ioError(context: "fstatat(target)", code: code, path: fullPath)
    }

    private static func promoteStagedPNG(
        stagedParentPath: String,
        stagedLeafName: String,
        targetURL: URL,
        pngBytes: Data
    ) throws {
        let targetPath = SafePathPolicy.collapseRepeatedSlashes(targetURL.path)
        try refuseSymlinksStrict(targetPath)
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
        throw ioError(context: "renameat(promote)", code: code, path: targetPath)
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
            throw ioError(context: "openat(promote-tmp)", code: code, path: targetPath)
        }

        var renamed = false
        var tmpOpen = true
        defer {
            if tmpOpen { _ = Darwin.close(tmpFD) }
            if !renamed { _ = Darwin.unlinkat(targetDirFD, tmpName, 0) }
        }

        guard Darwin.fchmod(tmpFD, mode_t(0o600)) == 0 else {
            throw ioError(context: "fchmod(promote-tmp)", code: errno, path: targetPath)
        }
        try writeAll(fd: tmpFD, data: pngBytes, path: targetPath)
        guard Darwin.fsync(tmpFD) == 0 else {
            throw ioError(context: "fsync(promote-tmp)", code: errno, path: targetPath)
        }
        guard Darwin.close(tmpFD) == 0 else {
            tmpOpen = false
            throw ioError(context: "close(promote-tmp)", code: errno, path: targetPath)
        }
        tmpOpen = false

        try verifyTargetSlotNoFollow(dirFD: targetDirFD, leafName: targetLeafName, fullPath: targetPath)
        guard Darwin.renameat(targetDirFD, tmpName, targetDirFD, targetLeafName) == 0 else {
            throw ioError(context: "renameat(promote-exdev)", code: errno, path: targetPath)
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

    private static func writeAll(fd: Int32, data: Data, path: String) throws {
        try data.withUnsafeBytes { rawBuf in
            guard let base = rawBuf.baseAddress else { return }
            var offset = 0
            while offset < rawBuf.count {
                let n = Darwin.write(fd, base.advanced(by: offset), rawBuf.count - offset)
                if n < 0 {
                    let code = errno
                    if code == EINTR { continue }
                    throw ioError(context: "write", code: code, path: path)
                }
                if n == 0 {
                    throw ioError(context: "write EOF", code: EPIPE, path: path)
                }
                offset += n
            }
        }
    }

    private static func ioError(context: String, code: Int32, path: String) -> OwoCtlError {
        .ioError(
            context: "\(context) \(path)",
            code: code,
            message: String(cString: Darwin.strerror(code))
        )
    }
}
