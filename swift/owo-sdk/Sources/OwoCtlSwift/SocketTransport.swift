import Darwin
import Foundation

/// Maximum `sockaddr_un.sun_path` length minus trailing NUL byte (`SPEC.md` §2.1).
public let MAX_SUN_PATH_BYTES = 103

/// Canonical `owod` Unix socket filename.
public let DEFAULT_SOCKET_NAME = "owod.sock"

private let DARWIN_CS_DARWIN_USER_TEMP_DIR: Int32 = 65537
private let UMASK_LOCK = NSLock()

/// Abstract byte-stream transport seam (`PROG-043`: seam at the transport, real client runs in every sim).
public protocol OwoCtlTransport: AnyObject {
    func readExact(count: Int) throws -> Data
    func writeAll(_ data: Data) throws
    func pollReadable(timeoutMs: Int32) throws -> Bool
    func close()
    /// Returns `true` when an idle pooled connection is healthy to reuse before sending a request.
    func isIdleConnectionHealthy() -> Bool
    /// Updates per-call I/O timeout when supported by the underlying transport.
    func setTimeout(ms: UInt64) throws
}

public extension OwoCtlTransport {
    func isIdleConnectionHealthy() -> Bool { true }
    func setTimeout(ms: UInt64) throws {}
}

/// Optional transport seam for transports that multiplex a `WakePipe` without an OS socket FD
/// (e.g., deterministic in-memory test transports).
public protocol OwoWakeableTransport: OwoCtlTransport {
    func pollReadable(timeoutMs: Int32, wakePipe: WakePipe?) throws -> WakePollOutcome
}

/// Darwin system root aliases permitted as ancestor symlinks (`/tmp -> private/tmp`, `/var -> private/var`).
public let ALLOWED_DARWIN_ROOT_ALIASES: Set<String> = ["/tmp", "/var"]

/// Rejects empty paths, NUL/control bytes (including DEL `0x7F`), URL schemes (`://`), and `..` traversal components.
public func validateSafePath(_ path: String) throws {
    let bytes = Array(path.utf8)
    if bytes.isEmpty {
        throw OwoCtlError.invalidPath(path: "", reason: "path is empty")
    }
    if bytes.contains(where: { $0 == 0 || $0 < 0x20 || $0 == 0x7F }) {
        throw OwoCtlError.invalidPath(path: path, reason: "path contains NUL or control bytes")
    }
    if path.contains("://") {
        throw OwoCtlError.invalidPath(path: path, reason: "URL schemes are forbidden")
    }
    for component in path.split(separator: "/") where component == ".." {
        throw OwoCtlError.invalidPath(path: path, reason: "path contains disallowed '..' traversal")
    }
}

/// Collapses repeated slashes, trailing slashes, and `.` components while preserving a leading `/`
/// (or `"."` when a relative path reduces to empty), so `/tmp/.` and `/tmp/./.` normalize to `/tmp`.
public func collapseRepeatedSlashes(_ path: String) -> String {
    guard !path.isEmpty else { return "" }
    let isAbsolute = path.hasPrefix("/")
    let parts = path.split(separator: "/", omittingEmptySubsequences: true)
    let filtered = parts.filter { $0 != "." }
    if filtered.isEmpty {
        if isAbsolute { return "/" }
        return parts.isEmpty ? "" : "."
    }
    let joined = filtered.joined(separator: "/")
    return isAbsolute ? "/" + joined : joined
}

/// Refuses symlinks on `path` and every existing ancestor, permitting only Darwin `/tmp` and `/var`.
/// When `allowRootAliasesOnTerminal` is `false`, `/tmp` and `/var` are allowed strictly as
/// non-terminal ancestors (never as the terminal component itself).
public func refuseSymlinksOnAncestors(
    _ path: String,
    allowRootAliasesOnTerminal: Bool = true
) throws {
    try validateSafePath(path)

    var current = collapseRepeatedSlashes(path)
    var isTerminal = true
    var visited = Set<String>()
    while !current.isEmpty && current != "/" && !visited.contains(current) {
        visited.insert(current)
        var st = Darwin.stat()
        if Darwin.lstat(current, &st) == 0, (st.st_mode & S_IFMT) == S_IFLNK {
            let allowedAlias = (allowRootAliasesOnTerminal || !isTerminal)
                && ALLOWED_DARWIN_ROOT_ALIASES.contains(current)
            if !allowedAlias {
                throw OwoCtlError.symlinkRefused(current)
            }
        }
        let parent = (current as NSString).deletingLastPathComponent
        if parent == current { break }
        current = parent
        isTerminal = false
    }
}

/// Validates an `AF_UNIX` socket path against empty input, `SUN_LEN > 103`, NUL/control bytes,
/// URL schemes, and `..` path traversal components.
public func validateSocketPath(_ path: String) throws {
    try validateSafePath(path)
    let byteCount = path.utf8.count
    if byteCount > MAX_SUN_PATH_BYTES {
        throw OwoCtlError.invalidPath(
            path: path,
            reason: "socket path is \(byteCount) bytes, exceeding \(MAX_SUN_PATH_BYTES)-byte sun_path limit"
        )
    }
}

/// Queries macOS `confstr(_CS_DARWIN_USER_TEMP_DIR)` without trusting `$TMPDIR` or `/tmp`.
public func darwinUserTempDir() -> String? {
    let needed = Darwin.confstr(DARWIN_CS_DARWIN_USER_TEMP_DIR, nil, 0)
    guard needed > 0 && needed <= 4096 else { return nil }
    var buf = [CChar](repeating: 0, count: needed)
    let written = Darwin.confstr(DARWIN_CS_DARWIN_USER_TEMP_DIR, &buf, buf.count)
    guard written > 1 && written <= buf.count else { return nil }
    let utf8Bytes = buf.prefix(written - 1).map { UInt8(bitPattern: $0) }
    let trimmed = String(decoding: utf8Bytes, as: UTF8.self)
        .trimmingCharacters(in: CharacterSet(charactersIn: "/"))
    guard !trimmed.isEmpty else { return nil }
    return "/" + trimmed
}

/// Pure, deterministic `owod.sock` path resolver matching `crates/owo-ctl/src/transport.rs`:
/// 1. `$OWO_CTL_SOCK` (validated, `<= 103` B)
/// 2. `$OWO_RUNTIME_DIR/owod.sock`
/// 3. `$OWO_HOME/global/run/owod.sock` (default `$HOME/.owo/global/run/owod.sock`)
/// 4. `<confstr(_CS_DARWIN_USER_TEMP_DIR)>/owo/owod.sock` fallback if primary exceeds `103` B.
public func resolveSocketPath(
    envCtlSock: String?,
    envRuntimeDir: String?,
    envOwoHome: String?,
    homeDir: String?,
    darwinTempDir: String?
) throws -> String {
    if let explicit = envCtlSock, !explicit.isEmpty {
        try validateSocketPath(explicit)
        return explicit
    }

    let primary: String?
    if let runtime = envRuntimeDir, !runtime.isEmpty {
        primary = joinPath(runtime, DEFAULT_SOCKET_NAME)
    } else if let owoHome = envOwoHome, !owoHome.isEmpty {
        primary = joinPath(joinPath(joinPath(owoHome, "global"), "run"), DEFAULT_SOCKET_NAME)
    } else if let home = homeDir, !home.isEmpty {
        primary = joinPath(joinPath(joinPath(joinPath(home, ".owo"), "global"), "run"), DEFAULT_SOCKET_NAME)
    } else {
        primary = nil
    }

    if let candidate = primary, candidate.utf8.count <= MAX_SUN_PATH_BYTES {
        try validateSocketPath(candidate)
        return candidate
    }

    if let tmpDir = darwinTempDir, !tmpDir.isEmpty {
        let fallback = joinPath(joinPath(tmpDir, "owo"), DEFAULT_SOCKET_NAME)
        try validateSocketPath(fallback)
        return fallback
    }

    throw OwoCtlError.invalidPath(
        path: primary ?? "",
        reason: "cannot resolve socket path within \(MAX_SUN_PATH_BYTES) bytes (no valid _CS_DARWIN_USER_TEMP_DIR fallback)"
    )
}

/// Resolves the live `owod.sock` path from process environment and macOS `confstr`.
public func resolveSocketPath() throws -> String {
    let env = ProcessInfo.processInfo.environment
    return try resolveSocketPath(
        envCtlSock: env["OWO_CTL_SOCK"],
        envRuntimeDir: env["OWO_RUNTIME_DIR"],
        envOwoHome: env["OWO_HOME"],
        homeDir: env["HOME"],
        darwinTempDir: darwinUserTempDir()
    )
}

/// Verifies a socket parent directory via `lstat`: non-symlink, directory, owned by `geteuid()`, `0700`.
public func verifySocketDir(_ dir: String) throws {
    var st = stat()
    if Darwin.lstat(dir, &st) != 0 {
        let code = errno
        throw OwoCtlError.ioError(
            context: "lstat \(dir)",
            code: code,
            message: String(cString: Darwin.strerror(code))
        )
    }
    let fileType = st.st_mode & S_IFMT
    if fileType == S_IFLNK {
        throw OwoCtlError.symlinkRefused(dir)
    }
    if fileType != S_IFDIR {
        throw OwoCtlError.invalidPath(path: dir, reason: "socket parent is not a directory")
    }
    let expectedUid = Darwin.geteuid()
    let mode = UInt32(st.st_mode) & 0o7777
    if st.st_uid != expectedUid {
        throw OwoCtlError.insecurePermissions(
            path: dir,
            mode: mode,
            uid: st.st_uid,
            expectedUid: expectedUid,
            reason: "socket directory is not owned by the current effective user"
        )
    }
    if (mode & 0o077) != 0 {
        throw OwoCtlError.insecurePermissions(
            path: dir,
            mode: mode,
            uid: st.st_uid,
            expectedUid: expectedUid,
            reason: "socket directory exposes group or world permission bits (must be 0700)"
        )
    }
}

/// Verifies an existing socket file via `lstat`: non-symlink ancestors + target, `S_IFSOCK`,
/// owned by `geteuid()`, `0600`.
public func verifySocketFile(_ path: String) throws {
    try validateSocketPath(path)
    try refuseSymlinksOnAncestors(path, allowRootAliasesOnTerminal: false)
    // Never bypass verifySocketDir on relative paths: check "." when no "/" is present.
    let parent = parentDirectory(of: path)
    try verifySocketDir(parent.isEmpty ? "." : parent)

    var st = stat()
    if Darwin.lstat(path, &st) != 0 {
        let code = errno
        throw OwoCtlError.ioError(
            context: "lstat \(path)",
            code: code,
            message: String(cString: Darwin.strerror(code))
        )
    }
    let fileType = st.st_mode & S_IFMT
    if fileType == S_IFLNK {
        throw OwoCtlError.symlinkRefused(path)
    }
    if fileType != S_IFSOCK {
        throw OwoCtlError.invalidPath(path: path, reason: "path exists and is not a Unix domain socket")
    }
    let expectedUid = Darwin.geteuid()
    let mode = UInt32(st.st_mode) & 0o7777
    if st.st_uid != expectedUid {
        throw OwoCtlError.insecurePermissions(
            path: path,
            mode: mode,
            uid: st.st_uid,
            expectedUid: expectedUid,
            reason: "socket is not owned by the current effective user"
        )
    }
    if (mode & 0o077) != 0 {
        throw OwoCtlError.insecurePermissions(
            path: path,
            mode: mode,
            uid: st.st_uid,
            expectedUid: expectedUid,
            reason: "socket exposes group or world permission bits (must be 0600)"
        )
    }
}

/// Ensures `dir` exists as a non-symlink `0700` directory owned by `geteuid()`.
/// Serializes `umask(0o077)` around intermediate directory creation so newly created ancestors
/// never expose group/other permission bits.
public func ensureSocketDir(_ dir: String) throws {
    var st = stat()
    if Darwin.lstat(dir, &st) != 0 {
        if errno == ENOENT {
            UMASK_LOCK.lock()
            let prev = Darwin.umask(0o077)
            let createResult: Result<Void, Error> = Result {
                try FileManager.default.createDirectory(
                    atPath: dir,
                    withIntermediateDirectories: true,
                    attributes: [.posixPermissions: 0o700]
                )
            }
            _ = Darwin.umask(prev)
            UMASK_LOCK.unlock()
            try createResult.get()
        } else {
            let code = errno
            throw OwoCtlError.ioError(
                context: "lstat \(dir)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
    } else if (st.st_mode & S_IFMT) == S_IFLNK {
        throw OwoCtlError.symlinkRefused(dir)
    }

    let fd = Darwin.open(dir, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
    if fd < 0 {
        let code = errno
        if code == ELOOP {
            throw OwoCtlError.symlinkRefused(dir)
        }
        throw OwoCtlError.ioError(
            context: "open dir \(dir)",
            code: code,
            message: String(cString: Darwin.strerror(code))
        )
    }
    defer { Darwin.close(fd) }

    var fst = stat()
    if Darwin.fstat(fd, &fst) != 0 {
        let code = errno
        throw OwoCtlError.ioError(
            context: "fstat \(dir)",
            code: code,
            message: String(cString: Darwin.strerror(code))
        )
    }
    let expectedUid = Darwin.geteuid()
    let mode = UInt32(fst.st_mode) & 0o7777
    if fst.st_uid != expectedUid {
        throw OwoCtlError.insecurePermissions(
            path: dir,
            mode: mode,
            uid: fst.st_uid,
            expectedUid: expectedUid,
            reason: "socket directory is not owned by the current effective user"
        )
    }
    if (mode & 0o077) != 0 {
        if Darwin.fchmod(fd, 0o700) != 0 {
            let code = errno
            throw OwoCtlError.ioError(
                context: "fchmod 0700 \(dir)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
    }
}

/// Hardened Darwin `AF_UNIX` stream transport with `FD_CLOEXEC`, `SO_NOSIGPIPE`, and `LOCAL_PEERTOKEN`.
public final class UnixSocketStream: OwoCtlTransport {
    private let fdLock = NSLock()
    private var _fd: Int32
    private var _timeoutMs: UInt64
    public var fd: Int32 {
        fdLock.withLock { _fd }
    }
    public let peer: VerifiedPeer

    init(fd: Int32, peer: VerifiedPeer, timeoutMs: UInt64 = HANDSHAKE_TIMEOUT_MS) {
        self._fd = fd
        self._timeoutMs = timeoutMs
        self.peer = peer
    }

    deinit {
        close()
    }

    /// Connects to a verified `0600` `AF_UNIX` socket, configures timeouts + `SO_NOSIGPIPE`,
    /// and runs mutual `LOCAL_PEERTOKEN` verification before reading byte 0.
    public static func connect(
        path: String,
        timeoutMs: UInt64 = HANDSHAKE_TIMEOUT_MS,
        policy: PeerAuthPolicy = .clientDefault
    ) throws -> UnixSocketStream {
        try verifySocketFile(path)

        let sockFd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        if sockFd < 0 {
            let code = errno
            throw OwoCtlError.ioError(
                context: "socket(AF_UNIX)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }

        do {
            try setCloexec(sockFd)
            try setNoSigPipe(sockFd)
            try setSocketTimeouts(sockFd, timeoutMs: timeoutMs)

            var addr = try makeUnixSockAddr(path: path)
            let addrLen = socklen_t(MemoryLayout<sockaddr_un>.size)
            let rc = withUnsafePointer(to: &addr) { ptr in
                ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                    Darwin.connect(sockFd, sockPtr, addrLen)
                }
            }
            if rc != 0 {
                let code = errno
                throw OwoCtlError.ioError(
                    context: "connect \(path)",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }

            let peer = try PeerAuthenticator.verifyClientPeer(fd: sockFd, policy: policy)
            return UnixSocketStream(fd: sockFd, peer: peer, timeoutMs: timeoutMs)
        } catch {
            Darwin.close(sockFd)
            throw error
        }
    }

    /// Re-verifies `LOCAL_PEERTOKEN` on the connected socket (used after cold `launchd` handoff).
    public func reverifyPeer(policy: PeerAuthPolicy = .clientDefault) throws -> VerifiedPeer {
        let currentFd = fd
        guard currentFd >= 0 else {
            throw OwoCtlError.ioError(context: "reverifyPeer", code: EBADF, message: "socket is closed")
        }
        return try PeerAuthenticator.verifyClientPeer(fd: currentFd, policy: policy)
    }

    public func readExact(count: Int) throws -> Data {
        guard count >= 0 else {
            throw OwoCtlError.invalidParams("readExact count must be >= 0, got \(count)")
        }
        if count == 0 { return Data() }
        let currentFd = fd
        guard currentFd >= 0 else {
            throw OwoCtlError.ioError(context: "readExact", code: EBADF, message: "socket is closed")
        }
        var buffer = Data(count: count)
        var filled = 0
        while filled < count {
            let n = buffer.withUnsafeMutableBytes { rawBuf -> Int in
                guard let base = rawBuf.baseAddress else { return -1 }
                return Darwin.read(currentFd, base.advanced(by: filled), count - filled)
            }
            if n > 0 {
                filled += n
            } else if n == 0 {
                close()
                throw OwoCtlError.invalidFrame(
                    "unexpected EOF while reading socket (\(filled)/\(count) bytes)"
                )
            } else {
                let code = errno
                if code == EINTR { continue }
                if code == EAGAIN || code == EWOULDBLOCK {
                    if filled == 0 {
                        throw OwoCtlError.timeout("timed out reading from Unix socket")
                    }
                    close()
                    throw OwoCtlError.invalidFrame(
                        "mid-frame timeout while reading socket (\(filled)/\(count) bytes)"
                    )
                }
                close()
                throw OwoCtlError.ioError(
                    context: "read",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }
        }
        return buffer
    }

    public func writeAll(_ data: Data) throws {
        if data.isEmpty { return }
        let currentFd = fd
        guard currentFd >= 0 else {
            throw OwoCtlError.ioError(context: "writeAll", code: EBADF, message: "socket is closed")
        }
        var written = 0
        let total = data.count
        while written < total {
            let n = data.withUnsafeBytes { rawBuf -> Int in
                guard let base = rawBuf.baseAddress else { return -1 }
                return Darwin.write(currentFd, base.advanced(by: written), total - written)
            }
            if n > 0 {
                written += n
            } else if n == 0 {
                close()
                throw OwoCtlError.ioError(context: "write", code: EPIPE, message: "zero-byte write on Unix socket")
            } else {
                let code = errno
                if code == EINTR { continue }
                if code == EAGAIN || code == EWOULDBLOCK {
                    if written == 0 {
                        throw OwoCtlError.timeout("timed out writing to Unix socket")
                    }
                    close()
                    throw OwoCtlError.invalidFrame(
                        "mid-frame timeout while writing socket (\(written)/\(total) bytes)"
                    )
                }
                close()
                throw OwoCtlError.ioError(
                    context: "write",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }
        }
    }

    public func pollReadable(timeoutMs: Int32) throws -> Bool {
        guard timeoutMs >= 0 else {
            throw OwoCtlError.invalidParams("pollReadable timeoutMs must be >= 0, got \(timeoutMs)")
        }
        let currentFd = fd
        guard currentFd >= 0 else {
            throw OwoCtlError.ioError(context: "pollReadable", code: EBADF, message: "socket is closed")
        }
        var pfd = pollfd(fd: currentFd, events: Int16(POLLIN), revents: 0)
        while true {
            let rc = Darwin.poll(&pfd, 1, timeoutMs)
            if rc > 0 {
                if (pfd.revents & Int16(POLLNVAL)) != 0 {
                    throw OwoCtlError.ioError(
                        context: "pollReadable",
                        code: EBADF,
                        message: "invalid socket descriptor"
                    )
                }
                return true
            }
            if rc == 0 {
                return false
            }
            let code = errno
            if code == EINTR { continue }
            throw OwoCtlError.ioError(
                context: "pollReadable",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
    }

    /// Updates `SO_RCVTIMEO` and `SO_SNDTIMEO` when `ms` differs from the cached timeout.
    /// Rejects `ms == 0` with `.invalidParams` so POSIX timeouts are never silently disabled.
    public func setTimeout(ms: UInt64) throws {
        guard ms > 0 else {
            throw OwoCtlError.invalidParams("socket timeoutMs must be > 0")
        }
        try fdLock.withLock {
            guard _fd >= 0 else {
                throw OwoCtlError.ioError(context: "setTimeout", code: EBADF, message: "socket is closed")
            }
            guard _timeoutMs != ms else { return }
            try setSocketTimeouts(_fd, timeoutMs: ms)
            _timeoutMs = ms
        }
    }

    /// Probes an idle `AF_UNIX` stream without consuming bytes so pooled clients detect peer FIN/RST
    /// before writing the next request.
    public func isIdleConnectionHealthy() -> Bool {
        let currentFd = fd
        guard currentFd >= 0 else { return false }
        var pfd = pollfd(fd: currentFd, events: Int16(POLLIN), revents: 0)
        while true {
            let rc = Darwin.poll(&pfd, 1, 0)
            if rc == 0 { return true }
            if rc < 0 {
                if errno == EINTR { continue }
                return false
            }
            if (pfd.revents & Int16(POLLHUP | POLLERR | POLLNVAL)) != 0 {
                return false
            }
            if (pfd.revents & Int16(POLLIN)) != 0 {
                var peekByte: UInt8 = 0
                let n = Darwin.recv(currentFd, &peekByte, 1, MSG_PEEK | MSG_DONTWAIT)
                if n == 0 { return false }
                if n < 0 {
                    let code = errno
                    if code == EAGAIN || code == EWOULDBLOCK { return true }
                    return false
                }
                return true
            }
            return true
        }
    }

    /// Shuts down read/write halves under `fdLock` so blocked readers wake safely without racing `close()` FD reuse.
    public func shutdown() {
        fdLock.withLock {
            if _fd >= 0 {
                _ = Darwin.shutdown(_fd, SHUT_RDWR)
            }
        }
    }

    public func close() {
        let toClose: Int32 = fdLock.withLock {
            let current = _fd
            _fd = -1
            return current
        }
        if toClose >= 0 {
            Darwin.close(toClose)
        }
    }
}

/// Hardened `0700`/`0600` `AF_UNIX` server listener verifying incoming peers via `LOCAL_PEERTOKEN`.
/// Holds an exclusive `flock` lockfile, probes before unlinking stale sockets, and verifies
/// `(st_dev, st_ino)` before unlinking on teardown so it can never delete a live daemon's socket.
public final class UnixSocketListener: @unchecked Sendable {
    private let lock = NSLock()
    private var fd: Int32
    private var lockFd: Int32
    private let boundDev: dev_t
    private let boundIno: UInt64
    public let path: String

    private init(fd: Int32, lockFd: Int32, boundDev: dev_t, boundIno: UInt64, path: String) {
        self.fd = fd
        self.lockFd = lockFd
        self.boundDev = boundDev
        self.boundIno = boundIno
        self.path = path
    }

    deinit {
        close()
    }

    public static func bind(path: String) throws -> UnixSocketListener {
        try validateSocketPath(path)
        let parent = parentDirectory(of: path)
        let resolvedParent = parent.isEmpty ? "." : parent
        try ensureSocketDir(resolvedParent)

        // Acquire exclusive non-blocking lockfile atomically via Darwin O_EXLOCK | O_NONBLOCK.
        let lockPath = joinPath(resolvedParent, ".owod.lock")
        let lockFd = Darwin.open(
            lockPath,
            O_RDWR | O_CREAT | O_NOFOLLOW | O_CLOEXEC | O_EXLOCK | O_NONBLOCK,
            0o600
        )
        if lockFd < 0 {
            let code = errno
            if code == ELOOP { throw OwoCtlError.symlinkRefused(lockPath) }
            if code == EAGAIN || code == EWOULDBLOCK {
                throw OwoCtlError.invalidPath(
                    path: lockPath,
                    reason: "another listener holds the exclusive socket lock"
                )
            }
            throw OwoCtlError.ioError(
                context: "open lock \(lockPath)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
        _ = Darwin.fchmod(lockFd, 0o600)

        // Probe any existing entry: only unlink genuinely stale sockets (ECONNREFUSED).
        var existing = stat()
        if Darwin.lstat(path, &existing) == 0 {
            let fileType = existing.st_mode & S_IFMT
            if fileType == S_IFLNK {
                Darwin.close(lockFd)
                throw OwoCtlError.symlinkRefused(path)
            }
            if fileType != S_IFSOCK {
                Darwin.close(lockFd)
                throw OwoCtlError.invalidPath(path: path, reason: "refusing to overwrite non-socket file")
            }
            let probeFd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
            if probeFd >= 0 {
                defer { Darwin.close(probeFd) }
                var probeAddr = try makeUnixSockAddr(path: path)
                let probeRc = withUnsafePointer(to: &probeAddr) { ptr in
                    ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                        Darwin.connect(probeFd, sockPtr, socklen_t(MemoryLayout<sockaddr_un>.size))
                    }
                }
                if probeRc == 0 {
                    Darwin.close(lockFd)
                    throw OwoCtlError.invalidPath(
                        path: path,
                        reason: "socket is already in use by an active listener"
                    )
                }
                let probeErr = errno
                if probeErr != ECONNREFUSED {
                    Darwin.close(lockFd)
                    throw OwoCtlError.ioError(
                        context: "probe existing socket \(path)",
                        code: probeErr,
                        message: String(cString: Darwin.strerror(probeErr))
                    )
                }
            }
            if Darwin.unlink(path) != 0 {
                let code = errno
                Darwin.close(lockFd)
                throw OwoCtlError.ioError(
                    context: "unlink stale socket \(path)",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }
        }

        let listenFd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        if listenFd < 0 {
            let code = errno
            Darwin.close(lockFd)
            throw OwoCtlError.ioError(
                context: "socket(AF_UNIX)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }

        var didBind = false
        do {
            try setCloexec(listenFd)
            var addr = try makeUnixSockAddr(path: path)
            let addrLen = socklen_t(MemoryLayout<sockaddr_un>.size)

            UMASK_LOCK.lock()
            let prevMask = Darwin.umask(0o077)
            let rc = withUnsafePointer(to: &addr) { ptr in
                ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                    Darwin.bind(listenFd, sockPtr, addrLen)
                }
            }
            let bindErrno = errno
            _ = Darwin.umask(prevMask)
            UMASK_LOCK.unlock()

            if rc != 0 {
                throw OwoCtlError.ioError(
                    context: "bind \(path)",
                    code: bindErrno,
                    message: String(cString: Darwin.strerror(bindErrno))
                )
            }
            didBind = true

            if Darwin.chmod(path, 0o600) != 0 {
                let code = errno
                throw OwoCtlError.ioError(
                    context: "chmod 0600 \(path)",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }
            if Darwin.listen(listenFd, 16) != 0 {
                let code = errno
                throw OwoCtlError.ioError(
                    context: "listen \(path)",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }
            try verifySocketFile(path)

            var boundStat = stat()
            if Darwin.lstat(path, &boundStat) != 0 {
                let code = errno
                throw OwoCtlError.ioError(
                    context: "lstat bound \(path)",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }

            return UnixSocketListener(
                fd: listenFd,
                lockFd: lockFd,
                boundDev: boundStat.st_dev,
                boundIno: boundStat.st_ino,
                path: path
            )
        } catch {
            Darwin.close(listenFd)
            if didBind {
                _ = Darwin.unlink(path)
            }
            Darwin.close(lockFd)
            throw error
        }
    }

    public func acceptVerified(
        timeoutMs: UInt64 = HANDSHAKE_TIMEOUT_MS,
        policy: PeerAuthPolicy = .serverDefault
    ) throws -> UnixSocketStream {
        lock.lock()
        let currentFd = fd
        guard currentFd >= 0 else {
            lock.unlock()
            throw OwoCtlError.ioError(context: "accept", code: EBADF, message: "listener is closed")
        }
        // Duplicate the listener FD while holding `lock` so concurrent `close()` cannot cause FD reuse.
        let dupFd = Darwin.fcntl(currentFd, F_DUPFD_CLOEXEC, 0)
        lock.unlock()
        if dupFd < 0 {
            let code = errno
            throw OwoCtlError.ioError(
                context: "dup listener fd",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
        defer { Darwin.close(dupFd) }

        // Enforce `timeoutMs` on accept via poll(2).
        var pfd = pollfd(fd: dupFd, events: Int16(POLLIN), revents: 0)
        let pollTimeout = Int32(min(timeoutMs, UInt64(Int32.max)))
        while true {
            let prc = Darwin.poll(&pfd, 1, pollTimeout)
            if prc > 0 { break }
            if prc == 0 {
                throw OwoCtlError.timeout("timed out waiting for incoming Unix socket connection")
            }
            if errno == EINTR { continue }
            let code = errno
            throw OwoCtlError.ioError(
                context: "poll accept \(path)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }

        var clientFd: Int32 = -1
        while true {
            clientFd = Darwin.accept(dupFd, nil, nil)
            if clientFd >= 0 { break }
            let code = errno
            if code == EINTR { continue }
            throw OwoCtlError.ioError(
                context: "accept \(path)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
        do {
            try setCloexec(clientFd)
            try setNoSigPipe(clientFd)
            try setSocketTimeouts(clientFd, timeoutMs: timeoutMs)
            let peer = try PeerAuthenticator.verifyServerPeer(fd: clientFd, policy: policy)
            return UnixSocketStream(fd: clientFd, peer: peer, timeoutMs: timeoutMs)
        } catch {
            Darwin.close(clientFd)
            throw error
        }
    }

    public func close() {
        lock.lock()
        let currentFd = fd
        let currentLockFd = lockFd
        fd = -1
        lockFd = -1
        lock.unlock()

        if currentFd >= 0 {
            Darwin.close(currentFd)
            var st = stat()
            // Only unlink if (st_dev, st_ino) still matches the exact socket we bound.
            if Darwin.lstat(path, &st) == 0,
                (st.st_mode & S_IFMT) == S_IFSOCK,
                st.st_dev == boundDev,
                st.st_ino == boundIno
            {
                _ = Darwin.unlink(path)
            }
        }
        if currentLockFd >= 0 {
            Darwin.close(currentLockFd)
        }
    }
}

// MARK: - Low-level Darwin Helpers

private func joinPath(_ base: String, _ child: String) -> String {
    if base.hasSuffix("/") {
        return base + child
    }
    return base + "/" + child
}

private func parentDirectory(of path: String) -> String {
    guard let idx = path.lastIndex(of: "/") else { return "" }
    if idx == path.startIndex { return "/" }
    return String(path[..<idx])
}

private func makeUnixSockAddr(path: String) throws -> sockaddr_un {
    try validateSocketPath(path)
    var addr = sockaddr_un()
    addr.sun_family = sa_family_t(AF_UNIX)
    let pathBytes = Array(path.utf8)
    let maxCapacity = MemoryLayout.size(ofValue: addr.sun_path)
    guard pathBytes.count < maxCapacity else {
        throw OwoCtlError.invalidPath(path: path, reason: "path exceeds sockaddr_un.sun_path buffer")
    }
    withUnsafeMutableBytes(of: &addr.sun_path) { rawBuf in
        rawBuf.initializeMemory(as: UInt8.self, repeating: 0)
        for (idx, byte) in pathBytes.enumerated() {
            rawBuf[idx] = byte
        }
    }
    return addr
}

private func setCloexec(_ fd: Int32) throws {
    let flags = Darwin.fcntl(fd, F_GETFD)
    if flags < 0 {
        let code = errno
        throw OwoCtlError.ioError(
            context: "fcntl(F_GETFD)",
            code: code,
            message: String(cString: Darwin.strerror(code))
        )
    }
    if Darwin.fcntl(fd, F_SETFD, flags | FD_CLOEXEC) < 0 {
        let code = errno
        throw OwoCtlError.ioError(
            context: "fcntl(F_SETFD, FD_CLOEXEC)",
            code: code,
            message: String(cString: Darwin.strerror(code))
        )
    }
}

private func setNoSigPipe(_ fd: Int32) throws {
    var on: Int32 = 1
    let rc = withUnsafePointer(to: &on) { ptr in
        Darwin.setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, ptr, socklen_t(MemoryLayout<Int32>.size))
    }
    if rc != 0 {
        let code = errno
        throw OwoCtlError.ioError(
            context: "setsockopt(SO_NOSIGPIPE)",
            code: code,
            message: String(cString: Darwin.strerror(code))
        )
    }
}

private func setSocketTimeouts(_ fd: Int32, timeoutMs: UInt64) throws {
    // POSIX treats zero timeval as "wait forever", so reject timeoutMs == 0 fail-closed.
    guard timeoutMs > 0 else {
        throw OwoCtlError.invalidParams("socket timeoutMs must be > 0")
    }
    var tv = timeval(
        tv_sec: Int(timeoutMs / 1_000),
        tv_usec: __darwin_suseconds_t((timeoutMs % 1_000) * 1_000)
    )
    let len = socklen_t(MemoryLayout<timeval>.size)
    let rcvRc = withUnsafePointer(to: &tv) { ptr in
        Darwin.setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, ptr, len)
    }
    if rcvRc != 0 {
        let code = errno
        throw OwoCtlError.ioError(
            context: "setsockopt(SO_RCVTIMEO)",
            code: code,
            message: String(cString: Darwin.strerror(code))
        )
    }
    let sndRc = withUnsafePointer(to: &tv) { ptr in
        Darwin.setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, ptr, len)
    }
    if sndRc != 0 {
        let code = errno
        throw OwoCtlError.ioError(
            context: "setsockopt(SO_SNDTIMEO)",
            code: code,
            message: String(cString: Darwin.strerror(code))
        )
    }
}
