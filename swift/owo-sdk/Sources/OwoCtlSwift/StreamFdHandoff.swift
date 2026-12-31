import Darwin
import Foundation

/// Owned POSIX file descriptor with deterministic `close()` on `deinit`.
public final class OwnedFileDescriptor: @unchecked Sendable {
    private let lock = NSLock()
    private var rawFD: Int32

    /// Takes ownership of an open POSIX file descriptor (`-1` for an already-closed sentinel).
    public init(fd: Int32) {
        self.rawFD = fd
    }

    deinit {
        close()
    }

    /// Current raw descriptor, or `-1` once closed.
    /// Callers sharing an instance across threads must use `withFD(_:)` to avoid close/reuse races.
    public var fd: Int32 {
        lock.withLock { rawFD }
    }

    /// Borrows the open descriptor while holding the internal lock so concurrent `close()` cannot race.
    public func withFD<R>(_ body: (Int32) throws -> R) throws -> R {
        try lock.withLock {
            guard rawFD >= 0 else {
                throw OwoCtlError.ioError(
                    context: "OwnedFileDescriptor",
                    code: EBADF,
                    message: "file descriptor is closed"
                )
            }
            return try body(rawFD)
        }
    }

    /// Transfers ownership of the raw descriptor out of this wrapper, returning `-1` if already closed.
    public func take() -> Int32 {
        lock.withLock {
            let current = rawFD
            rawFD = -1
            return current
        }
    }

    /// Idempotently closes the underlying descriptor if still open.
    public func close() {
        let toClose = take()
        if toClose >= 0 {
            _ = Darwin.close(toClose)
        }
    }
}

/// Expected POSIX file descriptor kind verified via `fstat(2)` on `SCM_RIGHTS` receipt.
public enum StreamFdKind: String, Sendable, Equatable, Codable {
    /// Connected `AF_UNIX` `socketpair` descriptor (`S_IFSOCK`).
    case socket
    /// Unlinked user-owned `0600` regular file for seqlock shared memory (`S_IFREG`, `st_nlink == 0`).
    case shm
    /// Read-only regular file descriptor for zero-copy bulk transfers (`S_IFREG`, `O_RDONLY`).
    case blob
}

/// Fail-closed Darwin `SCM_RIGHTS` single-FD handoff matching `crates/owo-ctl/src/stream.rs`.
public enum StreamFdHandoff {
    // Sized above Darwin XNU's single-sendmsg SCM_RIGHTS ceiling (~253 FDs) so an adversarial
    // multi-FD burst cannot trigger XNU unp_externalize MSG_CTRUNC kernel FD leaks.
    private static let maxRecvCmsgFDs = 256

    private static func align32(_ len: Int) -> Int {
        (len + 3) & ~3
    }

    private static var cmsgHdrLenAligned: Int {
        align32(MemoryLayout<cmsghdr>.size)
    }

    private static func cmsgSpace(_ dataLen: Int) -> Int {
        cmsgHdrLenAligned + align32(dataLen)
    }

    private static func cmsgLen(_ dataLen: Int) -> Int {
        cmsgHdrLenAligned + dataLen
    }

    /// Sends the 4-byte big-endian `streamID` tag accompanied by exactly one FD over `SCM_RIGHTS`.
    /// Applies `SO_NOSIGPIPE` best-effort and does not close `fd`; callers owning an
    /// `OwnedFileDescriptor` may drop it after `send` returns.
    public static func send(sockFD: Int32, streamID: UInt32, fd: Int32) throws {
        try applyNoSigPipeBestEffort(sockFD)
        var tagBE = streamID.bigEndian
        let fdSize = MemoryLayout<Int32>.size
        let controlSize = cmsgSpace(fdSize)
        var controlWords = [UInt64](repeating: 0, count: (controlSize + 7) / 8)
        var savedErrno: Int32 = 0

        let rc: Int = withUnsafeMutableBytes(of: &tagBE) { tagBuf in
            controlWords.withUnsafeMutableBytes { cBuf in
                var iov = iovec(iov_base: tagBuf.baseAddress, iov_len: tagBuf.count)
                var hdr = cmsghdr(
                    cmsg_len: socklen_t(cmsgLen(fdSize)),
                    cmsg_level: SOL_SOCKET,
                    cmsg_type: SCM_RIGHTS
                )
                withUnsafeBytes(of: &hdr) { hdrBytes in
                    cBuf.baseAddress!.copyMemory(from: hdrBytes.baseAddress!, byteCount: hdrBytes.count)
                }
                var rawFD = fd
                withUnsafeBytes(of: &rawFD) { fdBytes in
                    cBuf.baseAddress!.advanced(by: cmsgHdrLenAligned).copyMemory(
                        from: fdBytes.baseAddress!,
                        byteCount: fdSize
                    )
                }
                return withUnsafeMutablePointer(to: &iov) { iovPtr in
                    var msg = msghdr()
                    msg.msg_iov = iovPtr
                    msg.msg_iovlen = 1
                    msg.msg_control = cBuf.baseAddress
                    msg.msg_controllen = socklen_t(controlSize)
                    while true {
                        let sent = Darwin.sendmsg(sockFD, &msg, 0)
                        if sent >= 0 { return sent }
                        let code = errno
                        if code == EINTR { continue }
                        savedErrno = code
                        return -1
                    }
                }
            }
        }
        if rc < 0 {
            if savedErrno == EAGAIN || savedErrno == EWOULDBLOCK {
                throw OwoCtlError.timeout("sendmsg(SCM_RIGHTS) timed out")
            }
            throw OwoCtlError.ioError(
                context: "sendmsg(SCM_RIGHTS)",
                code: savedErrno,
                message: String(cString: Darwin.strerror(savedErrno))
            )
        }
        if rc == 0 {
            throw OwoCtlError.ioError(
                context: "sendmsg(SCM_RIGHTS)",
                code: EPIPE,
                message: "peer closed before receiving SCM_RIGHTS"
            )
        }
        if rc != 4 {
            throw OwoCtlError.invalidFrame("short sendmsg(SCM_RIGHTS): sent \(rc) of 4 bytes")
        }
    }

    /// Receives the 4-byte big-endian `streamID` tag and exactly one verified FD over `SCM_RIGHTS`.
    /// Immediately wraps every received FD in `OwnedFileDescriptor` with `FD_CLOEXEC` and verifies
    /// `fstat(2)` against `expectedKind` so zero descriptors leak on any error path.
    public static func recv(
        sockFD: Int32,
        expectedKind: StreamFdKind
    ) throws -> (streamID: UInt32, fd: OwnedFileDescriptor) {
        var tagBE: UInt32 = 0
        let fdSize = MemoryLayout<Int32>.size
        let controlSize = cmsgSpace(maxRecvCmsgFDs * fdSize)
        var controlWords = [UInt64](repeating: UInt64.max, count: (controlSize + 7) / 8)
        var msgFlags: Int32 = 0
        var receivedControlLen = 0
        var savedErrno: Int32 = 0

        let receivedBytes: Int = withUnsafeMutableBytes(of: &tagBE) { tagBuf in
            controlWords.withUnsafeMutableBytes { cBuf in
                var iov = iovec(iov_base: tagBuf.baseAddress, iov_len: tagBuf.count)
                return withUnsafeMutablePointer(to: &iov) { iovPtr in
                    var msg = msghdr()
                    msg.msg_iov = iovPtr
                    msg.msg_iovlen = 1
                    msg.msg_control = cBuf.baseAddress
                    msg.msg_controllen = socklen_t(controlSize)
                    while true {
                        msg.msg_flags = 0
                        msg.msg_controllen = socklen_t(controlSize)
                        let n = Darwin.recvmsg(sockFD, &msg, 0)
                        if n >= 0 {
                            msgFlags = msg.msg_flags
                            receivedControlLen = min(Int(msg.msg_controllen), controlSize)
                            return n
                        }
                        let code = errno
                        if code == EINTR { continue }
                        savedErrno = code
                        return -1
                    }
                }
            }
        }
        if receivedBytes < 0 {
            if savedErrno == EAGAIN || savedErrno == EWOULDBLOCK {
                throw OwoCtlError.timeout("recvmsg(SCM_RIGHTS) timed out")
            }
            throw OwoCtlError.ioError(
                context: "recvmsg(SCM_RIGHTS)",
                code: savedErrno,
                message: String(cString: Darwin.strerror(savedErrno))
            )
        }

        // Wrap every kernel-installed FD immediately so throwing closes all received descriptors.
        var receivedFDs: [OwnedFileDescriptor] = []
        var cloexecErr: OwoCtlError?
        var offset = 0
        controlWords.withUnsafeBytes { cBuf in
            guard let base = cBuf.baseAddress else { return }
            while offset + MemoryLayout<cmsghdr>.size <= receivedControlLen {
                var hdr = cmsghdr()
                withUnsafeMutableBytes(of: &hdr) { hdrDst in
                    hdrDst.copyMemory(
                        from: UnsafeRawBufferPointer(start: base.advanced(by: offset), count: MemoryLayout<cmsghdr>.size)
                    )
                }
                let rawLen = Int(hdr.cmsg_len)
                if rawLen < MemoryLayout<cmsghdr>.size { break }
                let boundedLen = min(rawLen, receivedControlLen - offset)
                if hdr.cmsg_level == SOL_SOCKET && hdr.cmsg_type == SCM_RIGHTS && boundedLen > cmsgHdrLenAligned {
                    let dataOffset = offset + cmsgHdrLenAligned
                    let dataBytes = min(boundedLen - cmsgHdrLenAligned, receivedControlLen - dataOffset)
                    let count = dataBytes / fdSize
                    for idx in 0..<count {
                        var rawFD: Int32 = -1
                        withUnsafeMutableBytes(of: &rawFD) { fdDst in
                            fdDst.copyMemory(
                                from: UnsafeRawBufferPointer(
                                    start: base.advanced(by: dataOffset + idx * fdSize),
                                    count: fdSize
                                )
                            )
                        }
                        if rawFD >= 0 {
                            let owned = OwnedFileDescriptor(fd: rawFD)
                            if cloexecErr == nil {
                                do {
                                    try setCloexec(owned.fd)
                                } catch let err as OwoCtlError {
                                    cloexecErr = err
                                } catch {
                                    cloexecErr = .invalidFrame("failed to set FD_CLOEXEC: \(error)")
                                }
                            }
                            receivedFDs.append(owned)
                        }
                    }
                }
                let step = align32(rawLen)
                if step <= 0 { break }
                offset += step
            }
        }

        if (msgFlags & MSG_CTRUNC) != 0 {
            throw OwoCtlError.invalidFrame("SCM_RIGHTS control message truncated (MSG_CTRUNC)")
        }
        if receivedBytes != 4 {
            throw OwoCtlError.invalidFrame("expected 4-byte stream_id tag with SCM_RIGHTS, received \(receivedBytes) B")
        }
        if let cloexecErr {
            throw cloexecErr
        }
        guard receivedFDs.count == 1 else {
            throw OwoCtlError.invalidFrame("expected 1 FD via SCM_RIGHTS, received \(receivedFDs.count)")
        }
        let ownedFD = receivedFDs[0]
        try verifyFDKind(ownedFD.fd, expected: expectedKind)
        if expectedKind == .socket {
            try applyNoSigPipeBestEffort(ownedFD.fd)
        }
        return (UInt32(bigEndian: tagBE), ownedFD)
    }

    /// Verifies via `fstat(2)` (and `fcntl(F_GETFL)` for `.blob`) that `fd` matches `expected`.
    /// Fails closed with `OwoCtlError.invalidFrame` on type mismatch, linked/non-`0600`/foreign-UID `.shm`,
    /// or non-`O_RDONLY` `.blob`.
    public static func verifyFDKind(_ fd: Int32, expected: StreamFdKind) throws {
        var st = Darwin.stat()
        guard Darwin.fstat(fd, &st) == 0 else {
            let code = errno
            throw OwoCtlError.ioError(
                context: "fstat SCM_RIGHTS fd",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
        let fileType = st.st_mode & S_IFMT
        switch expected {
        case .socket:
            guard fileType == S_IFSOCK else {
                throw OwoCtlError.invalidFrame(
                    "expected S_IFSOCK for socket stream FD, got mode \(String(st.st_mode, radix: 8))"
                )
            }
        case .shm:
            guard fileType == S_IFREG else {
                throw OwoCtlError.invalidFrame(
                    "expected S_IFREG for shm stream FD, got mode \(String(st.st_mode, radix: 8))"
                )
            }
            guard st.st_nlink == 0 else {
                throw OwoCtlError.invalidFrame("shm stream FD must be unlinked (st_nlink == 0), got \(st.st_nlink)")
            }
            let expectedUID = Darwin.geteuid()
            guard st.st_uid == expectedUID else {
                throw OwoCtlError.invalidFrame("shm stream FD uid \(st.st_uid) does not match euid \(expectedUID)")
            }
            let perm = UInt32(st.st_mode) & 0o7777
            guard perm == 0o600 else {
                throw OwoCtlError.invalidFrame("shm stream FD mode must be 0600, got \(String(perm, radix: 8))")
            }
        case .blob:
            guard fileType == S_IFREG else {
                throw OwoCtlError.invalidFrame(
                    "expected S_IFREG for blob stream FD, got mode \(String(st.st_mode, radix: 8))"
                )
            }
            let fl = Darwin.fcntl(fd, F_GETFL)
            guard fl >= 0 else {
                let code = errno
                throw OwoCtlError.ioError(
                    context: "fcntl(F_GETFL)",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }
            guard (fl & O_ACCMODE) == O_RDONLY else {
                throw OwoCtlError.invalidFrame("blob stream FD must be opened O_RDONLY")
            }
        }
    }

    private static func setCloexec(_ fd: Int32) throws {
        let flags = Darwin.fcntl(fd, F_GETFD)
        guard flags >= 0 else {
            let code = errno
            throw OwoCtlError.ioError(
                context: "fcntl(F_GETFD)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
        if (flags & FD_CLOEXEC) != 0 { return }
        guard Darwin.fcntl(fd, F_SETFD, flags | FD_CLOEXEC) == 0 else {
            let code = errno
            throw OwoCtlError.ioError(
                context: "fcntl(F_SETFD, FD_CLOEXEC)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
    }

    private static func applyNoSigPipeBestEffort(_ fd: Int32) throws {
        var one: Int32 = 1
        let rc = Darwin.setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))
        if rc != 0 {
            let code = errno
            // Darwin returns EINVAL/ENOTCONN on SO_NOSIGPIPE if the peer already closed its end.
            if code != EINVAL && code != ENOTCONN {
                throw OwoCtlError.ioError(
                    context: "setsockopt(SO_NOSIGPIPE)",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }
        }
    }
}
