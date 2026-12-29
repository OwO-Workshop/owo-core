import Darwin
import Foundation
import OwoCtlSwift

/// Parent-pinned `0700`/`0600` `O_NOFOLLOW` file store shared by Macros, Speak, and Frame.
///
/// Writes pin the verified parent with `O_DIRECTORY | O_NOFOLLOW`, then
/// `openat` -> `fchmod(0600)` -> write-all -> `fsync` -> `renameat` -> parent `fsync`.
/// Reads return `nil` on `ENOENT` and fail closed on symlinks, non-regular files,
/// wrong UID, group/world/special mode bits, or oversize payloads.
public enum SafeFileStore {
    /// Default maximum vault/capture payload (`2 MiB`) used when callers omit `maxBytes`.
    public static let defaultMaxBytes = 2 * 1024 * 1024

    /// Atomically writes `data` as a `0600` regular file, refusing symlink targets and ancestors.
    public static func atomicWrite0600(
        data: Data,
        to destination: URL,
        ensureSecureParent: Bool = true
    ) throws {
        let destPath = destination.standardizedFileURL.path
        try SafePathPolicy.validateSafePath(destPath)
        try SafePathPolicy.refuseSymlinksOnAncestors(destPath)

        let collapsed = SafePathPolicy.collapseRepeatedSlashes(destPath)
        let parentPath = SafePathPolicy.parentDirectory(of: collapsed)
        let leafName = (collapsed as NSString).lastPathComponent
        guard !leafName.isEmpty, leafName != "/", leafName != ".", leafName != ".." else {
            throw OwoCtlError.invalidPath(path: destPath, reason: "destination must end in a regular file name")
        }
        if leafName.utf8.count > 255 {
            throw OwoCtlError.invalidPath(path: destPath, reason: "destination file name exceeds NAME_MAX")
        }

        if ensureSecureParent {
            try OwoCtlSwift.ensureSocketDir(parentPath)
        }
        try SafePathPolicy.refuseSymlinksOnAncestors(destPath)

        let dirFD = Darwin.open(parentPath, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        guard dirFD >= 0 else {
            let code = errno
            if code == ELOOP {
                throw OwoCtlError.symlinkRefused(parentPath)
            }
            throw ioError(context: "open(parent)", code: code, path: parentPath)
        }
        defer { _ = Darwin.close(dirFD) }

        try verifyPrivateDirectory(fd: dirFD, path: parentPath)

        var existing = Darwin.stat()
        if Darwin.fstatat(dirFD, leafName, &existing, AT_SYMLINK_NOFOLLOW) == 0 {
            let ftype = existing.st_mode & S_IFMT
            if ftype == S_IFLNK {
                throw OwoCtlError.symlinkRefused(destPath)
            }
            if ftype != S_IFREG {
                throw OwoCtlError.invalidPath(path: destPath, reason: "refusing to overwrite non-regular file")
            }
        } else if errno != ENOENT {
            throw ioError(context: "fstatat(leaf)", code: errno, path: destPath)
        }

        let tmpName = ".tmp-\(UUID().uuidString.lowercased())"
        let tmpFD = Darwin.openat(
            dirFD,
            tmpName,
            O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
            mode_t(0o600)
        )
        guard tmpFD >= 0 else {
            let code = errno
            if code == ELOOP {
                throw OwoCtlError.symlinkRefused(tmpName)
            }
            throw ioError(context: "openat(tmp)", code: code, path: destPath)
        }

        var renamed = false
        var tmpOpen = true
        defer {
            if tmpOpen {
                _ = Darwin.close(tmpFD)
            }
            if !renamed {
                _ = Darwin.unlinkat(dirFD, tmpName, 0)
            }
        }

        do {
            guard Darwin.fchmod(tmpFD, mode_t(0o600)) == 0 else {
                throw ioError(context: "fchmod 0600", code: errno, path: destPath)
            }
            try writeAll(fd: tmpFD, data: data, path: destPath)
            guard Darwin.fsync(tmpFD) == 0 else {
                throw ioError(context: "fsync(tmp)", code: errno, path: destPath)
            }
            guard Darwin.close(tmpFD) == 0 else {
                tmpOpen = false
                throw ioError(context: "close(tmp)", code: errno, path: destPath)
            }
            tmpOpen = false

            var leafStat = Darwin.stat()
            if Darwin.fstatat(dirFD, leafName, &leafStat, AT_SYMLINK_NOFOLLOW) == 0 {
                if (leafStat.st_mode & S_IFMT) == S_IFLNK {
                    throw OwoCtlError.symlinkRefused(destPath)
                }
            } else if errno != ENOENT {
                throw ioError(context: "fstatat(pre-rename)", code: errno, path: destPath)
            }

            guard Darwin.renameat(dirFD, tmpName, dirFD, leafName) == 0 else {
                throw ioError(context: "renameat", code: errno, path: destPath)
            }
            renamed = true
            _ = Darwin.fsync(dirFD)
        }
    }

    /// Reads a regular file without following symlinks. Returns `nil` only on `ENOENT`.
    public static func read0600NoFollow(
        at url: URL,
        maxBytes: Int = defaultMaxBytes,
        requirePrivateOwnerOnly: Bool = true
    ) throws -> Data? {
        let filePath = url.standardizedFileURL.path
        try SafePathPolicy.validateSafePath(filePath)
        try SafePathPolicy.refuseSymlinksOnAncestors(filePath)

        let collapsed = SafePathPolicy.collapseRepeatedSlashes(filePath)
        let parentPath = SafePathPolicy.parentDirectory(of: collapsed)
        let leafName = (collapsed as NSString).lastPathComponent
        guard !leafName.isEmpty, leafName != "/", leafName != ".", leafName != ".." else {
            throw OwoCtlError.invalidPath(path: filePath, reason: "read path must end in a regular file name")
        }

        let dirFD = Darwin.open(parentPath, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        if dirFD < 0 {
            let code = errno
            if code == ENOENT {
                return nil
            }
            if code == ELOOP {
                throw OwoCtlError.symlinkRefused(parentPath)
            }
            throw ioError(context: "open(parent)", code: code, path: parentPath)
        }
        defer { _ = Darwin.close(dirFD) }

        let fd = Darwin.openat(dirFD, leafName, O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)
        if fd < 0 {
            let code = errno
            if code == ENOENT {
                return nil
            }
            if code == ELOOP {
                throw OwoCtlError.symlinkRefused(filePath)
            }
            throw ioError(context: "openat", code: code, path: filePath)
        }
        defer { _ = Darwin.close(fd) }

        var st = Darwin.stat()
        guard Darwin.fstat(fd, &st) == 0 else {
            throw ioError(context: "fstat", code: errno, path: filePath)
        }
        guard (st.st_mode & S_IFMT) == S_IFREG else {
            throw OwoCtlError.invalidPath(path: filePath, reason: "path is not a regular file")
        }
        if requirePrivateOwnerOnly {
            let expectedUid = Darwin.geteuid()
            let mode = UInt32(st.st_mode) & 0o7777
            if st.st_uid != expectedUid {
                throw OwoCtlError.insecurePermissions(
                    path: filePath,
                    mode: mode,
                    uid: st.st_uid,
                    expectedUid: expectedUid,
                    reason: "file is not owned by the current effective user"
                )
            }
            if (mode & 0o7077) != 0 {
                throw OwoCtlError.insecurePermissions(
                    path: filePath,
                    mode: mode,
                    uid: st.st_uid,
                    expectedUid: expectedUid,
                    reason: "file exposes special, group, or world permission bits (must be 0600)"
                )
            }
        }
        if st.st_size < 0 || st.st_size > Int64(maxBytes) {
            throw OwoCtlError.frameTooLarge(len: Int(max(0, st.st_size)), max: maxBytes)
        }

        var data = Data()
        data.reserveCapacity(Int(st.st_size))
        var buf = [UInt8](repeating: 0, count: 16_384)
        while true {
            let n = buf.withUnsafeMutableBytes { raw -> Int in
                guard let base = raw.baseAddress else { return -1 }
                return Darwin.read(fd, base, raw.count)
            }
            if n > 0 {
                if data.count + n > maxBytes {
                    throw OwoCtlError.frameTooLarge(len: data.count + n, max: maxBytes)
                }
                data.append(buf, count: n)
            } else if n == 0 {
                break
            } else {
                let code = errno
                if code == EINTR { continue }
                throw ioError(context: "read", code: code, path: filePath)
            }
        }
        return data
    }

    private static func verifyPrivateDirectory(fd: Int32, path: String) throws {
        var dirStat = Darwin.stat()
        guard Darwin.fstat(fd, &dirStat) == 0 else {
            throw ioError(context: "fstat(parent)", code: errno, path: path)
        }
        let euid = Darwin.geteuid()
        let dirMode = UInt32(dirStat.st_mode) & 0o7777
        guard (dirStat.st_mode & S_IFMT) == S_IFDIR, dirStat.st_uid == euid, (dirMode & 0o077) == 0 else {
            throw OwoCtlError.insecurePermissions(
                path: path,
                mode: dirMode,
                uid: dirStat.st_uid,
                expectedUid: euid,
                reason: "parent directory must be a user-owned 0700 directory"
            )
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
