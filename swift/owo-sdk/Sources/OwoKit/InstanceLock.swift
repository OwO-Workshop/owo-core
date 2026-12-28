import Darwin
import Foundation
import OwoCtlSwift

@_silgen_name("flock")
private func posixFlock(_ fd: Int32, _ operation: Int32) -> Int32

/// Errors raised by `InstanceLock` when acquiring or managing an exclusive single-instance lockfile.
public enum InstanceLockError: Error, Sendable, Equatable, CustomStringConvertible {
    case alreadyRunning(pid: Int32?, lockPath: String)
    case ioError(context: String, code: Int32, path: String)

    public var description: String {
        switch self {
        case .alreadyRunning(let pid, let path):
            if let pid {
                return "Another instance (pid \(pid)) already holds lockfile '\(path)'."
            }
            return "Another instance already holds lockfile '\(path)'."
        case .ioError(let context, let code, let path):
            return "Instance lock failed in \(context) at '\(path)': errno=\(code) (\(String(cString: Darwin.strerror(code))))"
        }
    }
}

/// Hardened non-blocking POSIX `flock(2)` single-instance lockfile primitive.
///
/// Enforces:
/// - Ancestor and target symlink refusal (permitting only macOS system `/tmp` and `/var` root links)
/// - `0700` user-owned parent directory opened with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`
/// - `openat` leaf with `O_CREAT | O_RDWR | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK` and mode `0o600`
/// - `fstat` regular-file (`S_IFREG`) and `st_uid == geteuid()` verification
/// - `fchmod(fd, 0o600)` tightening prior to `flock(fd, LOCK_EX | LOCK_NB)`
public final class InstanceLock: @unchecked Sendable {
    private let lock = NSLock()
    private var fd: Int32
    public let lockURL: URL

    /// Resolves the canonical `~/.owo/products/<serviceId>/<serviceId>.lock` lockfile location.
    public static func defaultLockURL(
        serviceId: String,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        let base: URL
        if let owoHome = environment["OWO_HOME"], !owoHome.isEmpty {
            base = URL(fileURLWithPath: owoHome, isDirectory: true)
        } else if let home = environment["HOME"], !home.isEmpty {
            base = URL(fileURLWithPath: home, isDirectory: true).appendingPathComponent(".owo", isDirectory: true)
        } else {
            base = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".owo", isDirectory: true)
        }
        return base
            .appendingPathComponent("products", isDirectory: true)
            .appendingPathComponent(serviceId, isDirectory: true)
            .appendingPathComponent("\(serviceId).lock", isDirectory: false)
    }

    /// Acquires an exclusive non-blocking `flock` lock on `lockURL`.
    public static func acquire(
        at lockURL: URL,
        pid: Int32 = ProcessInfo.processInfo.processIdentifier
    ) throws -> InstanceLock {
        try acquire(at: lockURL, pid: pid, expectedUid: Darwin.geteuid())
    }

    /// Internal seam allowing deterministic UID-mismatch verification in unit tests without root privileges.
    internal static func acquire(
        at lockURL: URL,
        pid: Int32,
        expectedUid: uid_t
    ) throws -> InstanceLock {
        let lockPath = lockURL.path
        try validateLockPath(lockPath)
        try refuseSymlinksOnAncestors(lockPath)

        let collapsed = collapseRepeatedSlashes(lockPath)
        let parentPath = parentDirectory(of: collapsed)
        let leafName = (collapsed as NSString).lastPathComponent
        guard !leafName.isEmpty, leafName != "/", leafName != ".", leafName != ".." else {
            throw OwoCtlError.invalidPath(path: lockPath, reason: "lockfile path must end in a regular file name")
        }

        try OwoCtlSwift.ensureSocketDir(parentPath)
        try refuseSymlinksOnAncestors(lockPath)

        // Pin verified parent directory via O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC before openat(2)
        // so swapping parentPath for a symlink cannot redirect O_CREAT/ftruncate.
        let dirFD = Darwin.open(parentPath, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        guard dirFD >= 0 else {
            let code = errno
            if code == ELOOP {
                throw OwoCtlError.symlinkRefused(parentPath)
            }
            throw InstanceLockError.ioError(context: "open(parent)", code: code, path: parentPath)
        }
        defer { _ = Darwin.close(dirFD) }

        var dirStat = Darwin.stat()
        guard Darwin.fstat(dirFD, &dirStat) == 0 else {
            let code = errno
            throw InstanceLockError.ioError(context: "fstat(parent)", code: code, path: parentPath)
        }
        let euid = Darwin.geteuid()
        let dirMode = UInt32(dirStat.st_mode) & 0o7777
        guard (dirStat.st_mode & S_IFMT) == S_IFDIR, dirStat.st_uid == euid, (dirMode & 0o077) == 0 else {
            throw OwoCtlError.insecurePermissions(
                path: parentPath,
                mode: dirMode,
                uid: dirStat.st_uid,
                expectedUid: euid,
                reason: "lock parent directory must be a user-owned 0700 directory"
            )
        }

        let opened = Darwin.openat(
            dirFD,
            leafName,
            O_CREAT | O_RDWR | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK,
            mode_t(0o600)
        )
        guard opened >= 0 else {
            let code = errno
            if code == ELOOP {
                throw OwoCtlError.symlinkRefused(lockPath)
            }
            throw InstanceLockError.ioError(context: "openat", code: code, path: lockPath)
        }

        var st = Darwin.stat()
        guard Darwin.fstat(opened, &st) == 0 else {
            let code = errno
            _ = Darwin.close(opened)
            throw InstanceLockError.ioError(context: "fstat", code: code, path: lockPath)
        }
        guard (st.st_mode & S_IFMT) == S_IFREG else {
            _ = Darwin.close(opened)
            throw InstanceLockError.ioError(context: "fstat(non-regular)", code: EINVAL, path: lockPath)
        }
        guard st.st_uid == expectedUid else {
            let mode = UInt32(st.st_mode) & 0o7777
            _ = Darwin.close(opened)
            throw OwoCtlError.insecurePermissions(
                path: lockPath,
                mode: mode,
                uid: st.st_uid,
                expectedUid: expectedUid,
                reason: "lock file owner uid \(st.st_uid) does not match effective uid \(expectedUid)"
            )
        }
        guard Darwin.fchmod(opened, mode_t(0o600)) == 0 else {
            let code = errno
            _ = Darwin.close(opened)
            throw InstanceLockError.ioError(context: "fchmod", code: code, path: lockPath)
        }

        while true {
            if posixFlock(opened, LOCK_EX | LOCK_NB) == 0 {
                break
            }
            let code = errno
            if code == EINTR { continue }
            let existingPid = readPid(fd: opened)
            _ = Darwin.close(opened)
            if code == EWOULDBLOCK || code == EAGAIN {
                throw InstanceLockError.alreadyRunning(pid: existingPid, lockPath: lockPath)
            }
            throw InstanceLockError.ioError(context: "flock", code: code, path: lockPath)
        }

        do {
            try writePid(fd: opened, pid: pid, lockPath: lockPath)
        } catch {
            _ = posixFlock(opened, LOCK_UN)
            _ = Darwin.close(opened)
            throw error
        }
        return InstanceLock(fd: opened, lockURL: lockURL)
    }

    /// Refuses symlinks on `path` and every existing ancestor, permitting only macOS `/tmp` and `/var`.
    public static func refuseSymlinksOnAncestors(_ path: String) throws {
        var current = collapseRepeatedSlashes(path)
        var visited = Set<String>()
        while !current.isEmpty && current != "/" && !visited.contains(current) {
            visited.insert(current)
            var st = Darwin.stat()
            if Darwin.lstat(current, &st) == 0, (st.st_mode & S_IFMT) == S_IFLNK {
                if current != "/tmp" && current != "/var" {
                    throw OwoCtlError.symlinkRefused(current)
                }
            }
            let parent = (current as NSString).deletingLastPathComponent
            if parent == current { break }
            current = parent
        }
    }

    private init(fd: Int32, lockURL: URL) {
        self.fd = fd
        self.lockURL = lockURL
    }

    deinit {
        release()
    }

    public var isHeld: Bool {
        lock.withLock { fd >= 0 }
    }

    internal var rawFileDescriptor: Int32 {
        lock.withLock { fd }
    }

    /// Releases the exclusive `flock` and closes the underlying descriptor. Idempotent and thread-safe.
    public func release() {
        let closing: Int32 = lock.withLock {
            let current = fd
            fd = -1
            return current
        }
        guard closing >= 0 else { return }
        _ = posixFlock(closing, LOCK_UN)
        _ = Darwin.close(closing)
    }

    // MARK: - Private Helpers

    private static func validateLockPath(_ path: String) throws {
        let bytes = Array(path.utf8)
        if bytes.isEmpty {
            throw OwoCtlError.invalidPath(path: "", reason: "lockfile path is empty")
        }
        if bytes.contains(where: { $0 == 0 || $0 < 0x20 }) {
            throw OwoCtlError.invalidPath(path: path, reason: "lockfile path contains NUL or control bytes")
        }
        for component in path.split(separator: "/") where component == ".." {
            throw OwoCtlError.invalidPath(path: path, reason: "lockfile path contains disallowed '..' traversal")
        }
    }

    private static func collapseRepeatedSlashes(_ path: String) -> String {
        guard path.contains("//") || (path.count > 1 && path.hasSuffix("/")) else {
            return path
        }
        let isAbsolute = path.hasPrefix("/")
        let parts = path.split(separator: "/", omittingEmptySubsequences: true)
        if parts.isEmpty {
            return isAbsolute ? "/" : ""
        }
        let joined = parts.joined(separator: "/")
        return isAbsolute ? "/" + joined : joined
    }

    private static func parentDirectory(of collapsedPath: String) -> String {
        let parent = (collapsedPath as NSString).deletingLastPathComponent
        return parent.isEmpty ? "." : parent
    }

    private static func writePid(fd: Int32, pid: Int32, lockPath: String) throws {
        if Darwin.ftruncate(fd, 0) != 0 {
            let code = errno
            throw InstanceLockError.ioError(context: "ftruncate", code: code, path: lockPath)
        }
        if Darwin.lseek(fd, 0, SEEK_SET) < 0 {
            let code = errno
            throw InstanceLockError.ioError(context: "lseek", code: code, path: lockPath)
        }
        let data = Data("\(pid)\n".utf8)
        try data.withUnsafeBytes { rawBuf in
            guard let base = rawBuf.baseAddress else { return }
            var offset = 0
            while offset < rawBuf.count {
                let n = Darwin.write(fd, base.advanced(by: offset), rawBuf.count - offset)
                if n < 0 {
                    let code = errno
                    if code == EINTR { continue }
                    throw InstanceLockError.ioError(context: "write(pid)", code: code, path: lockPath)
                }
                if n == 0 {
                    throw InstanceLockError.ioError(context: "write(pid)", code: EPIPE, path: lockPath)
                }
                offset += n
            }
        }
    }

    private static func readPid(fd: Int32) -> Int32? {
        guard Darwin.lseek(fd, 0, SEEK_SET) >= 0 else { return nil }
        var buf = [UInt8](repeating: 0, count: 64)
        while true {
            let n = Darwin.read(fd, &buf, buf.count)
            if n < 0 {
                if errno == EINTR { continue }
                return nil
            }
            guard n > 0 else { return nil }
            let text = String(bytes: buf[0..<n], encoding: .utf8)?
                .trimmingCharacters(in: .whitespacesAndNewlines)
            guard let text, let parsed = Int32(text), parsed > 0 else { return nil }
            return parsed
        }
    }
}
