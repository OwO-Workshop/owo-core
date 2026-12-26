import Darwin
import Foundation
import OwoCtlSwift
import Synchronization

/// Owned POSIX file descriptor with `FD_CLOEXEC` and deterministic `close()` on `deinit`.
public final class OwnedFileDescriptor: @unchecked Sendable {
    private let lock = NSLock()
    private var rawFD: Int32

    public init(fd: Int32) {
        self.rawFD = fd
    }

    deinit {
        close()
    }

    public var fd: Int32 {
        lock.withLock { rawFD }
    }

    public func close() {
        let toClose: Int32 = lock.withLock {
            let current = rawFD
            rawFD = -1
            return current
        }
        if toClose >= 0 {
            _ = Darwin.close(toClose)
        }
    }
}

/// 4 KiB page-aligned unlinked `0600` shared-memory seqlock slot for `rms.f32x32.v1`
/// matching `owo-core/crates/owo-ctl/src/stream.rs` (`ShmSeqlockHeader` + payload).
///
/// Memory layout (total 4096 bytes):
/// - `[0..<8]`:   `seq: Atomic<UInt64>` (even = quiescent, odd = write in progress)
/// - `[8..<12]`:  `payload_len: Atomic<UInt32>` (`128` bytes = `32 * Float`)
/// - `[12..<16]`: `flags: Atomic<UInt32>` (`bit 0 = speechDetected`)
/// - `[16..<144]`: 32 little-endian IEEE-754 `Float` RMS bands clamped to `[0.0, 1.0]`
public final class RmsShmSlot: @unchecked Sendable {
    public static let format = OwoCtlConstants.rmsShmFormat
    public static let bandCount = OwoCtlConstants.rmsShmBandCount
    public static let headerBytes = OwoCtlConstants.rmsShmHeaderBytes
    public static let payloadBytes = OwoCtlConstants.rmsShmPayloadBytes
    public static let totalBytes = OwoCtlConstants.rmsShmTotalBytes
    public static let maxShmBytes = 64 * 1024 * 1024
    public static let speechDetectedFlag: UInt32 = 1 << 0

    private static let fileCounter = Atomic<UInt64>(1)

    private let basePtr: UnsafeMutableRawPointer
    public let mappedBytes: Int
    public let writable: Bool
    private let writeLock = NSLock()

    public var capacity: Int { mappedBytes - Self.headerBytes }

    private init(basePtr: UnsafeMutableRawPointer, mappedBytes: Int, writable: Bool) {
        self.basePtr = basePtr
        self.mappedBytes = mappedBytes
        self.writable = writable
    }

    deinit {
        _ = Darwin.munmap(basePtr, mappedBytes)
    }

    private var seqPtr: UnsafeMutablePointer<Atomic<UInt64>> {
        basePtr.assumingMemoryBound(to: Atomic<UInt64>.self)
    }

    private var payloadLenPtr: UnsafeMutablePointer<Atomic<UInt32>> {
        basePtr.advanced(by: 8).assumingMemoryBound(to: Atomic<UInt32>.self)
    }

    private var flagsPtr: UnsafeMutablePointer<Atomic<UInt32>> {
        basePtr.advanced(by: 12).assumingMemoryBound(to: Atomic<UInt32>.self)
    }

    private var payloadPtr: UnsafeMutableRawPointer {
        basePtr.advanced(by: Self.headerBytes)
    }

    /// Reads the current seqlock sequence counter with acquiring semantics.
    public var seq: UInt64 {
        seqPtr.pointee.load(ordering: .acquiring)
    }

    /// Creates an unlinked `0600` 4 KiB backing file inside pinned `0700` `directory`, maps it
    /// read-write, initializes the 16-byte seqlock header, and returns `(slot, ownedFD)` so the
    /// caller can transfer `ownedFD` over `SCM_RIGHTS` or drop it after mapping.
    public static func createUnlinked(
        in directory: URL,
        totalBytes: Int = RmsShmSlot.totalBytes
    ) throws -> (slot: RmsShmSlot, fd: OwnedFileDescriptor) {
        guard totalBytes >= Self.headerBytes + Self.payloadBytes, totalBytes <= Self.maxShmBytes else {
            throw OwoCtlError.invalidParams("shm totalBytes \(totalBytes) out of bounds")
        }

        try SpeakPathPolicy.ensureSecureDirectory(directory.path)
        let dirFD = try openVerifiedShmDir(directory.path)
        defer { _ = Darwin.close(dirFD) }

        let ownedFD = try openAndUnlinkShmFile(dirFD: dirFD, dirPath: directory.path)

        while true {
            if Darwin.fchmod(ownedFD.fd, 0o600) == 0 { break }
            let code = errno
            if code == EINTR { continue }
            throw OwoCtlError.ioError(context: "fchmod(0600) shm", code: code, message: String(cString: Darwin.strerror(code)))
        }
        while true {
            if Darwin.ftruncate(ownedFD.fd, off_t(totalBytes)) == 0 { break }
            let code = errno
            if code == EINTR { continue }
            throw OwoCtlError.ioError(context: "ftruncate shm", code: code, message: String(cString: Darwin.strerror(code)))
        }

        let slot = try mmapFD(ownedFD.fd, totalBytes: totalBytes, writable: true)
        slot.seqPtr.pointee.store(0, ordering: .relaxed)
        slot.payloadLenPtr.pointee.store(UInt32(Self.payloadBytes), ordering: .relaxed)
        slot.flagsPtr.pointee.store(0, ordering: .relaxed)
        atomicMemoryFence(ordering: .releasing)
        return (slot, ownedFD)
    }

    /// Maps an `SCM_RIGHTS`-received or local unlinked `0600` `shm` descriptor after `fstat(2)` verification.
    public static func mapFromFD(_ fd: Int32, writable: Bool) throws -> RmsShmSlot {
        let st = try verifyShmFDStat(fd)
        let totalLen = Int(st.st_size)
        guard totalLen >= Self.headerBytes + Self.payloadBytes else {
            throw OwoCtlError.invalidFrame("shm file too small (\(totalLen) B; need >= \(Self.headerBytes + Self.payloadBytes) B)")
        }
        guard totalLen <= Self.maxShmBytes else {
            throw OwoCtlError.frameTooLarge(len: totalLen, max: Self.maxShmBytes)
        }
        return try mmapFD(fd, totalBytes: totalLen, writable: writable)
    }

    /// Publishes 32 clamped `Float` RMS bands into the seqlock slot with zero heap allocations.
    /// Returns the new quiescent even sequence number.
    @discardableResult
    public func writeBands(_ bands: [Float], flags: UInt32 = 0) throws -> UInt64 {
        try bands.withUnsafeBufferPointer { buf in
            try writeBands(buf, flags: flags)
        }
    }

    /// Publishes 32 clamped `Float` RMS bands from an unsafe buffer with zero heap allocations.
    @discardableResult
    public func writeBands(_ bands: UnsafeBufferPointer<Float>, flags: UInt32 = 0) throws -> UInt64 {
        guard writable else {
            throw OwoCtlError.invalidParams("cannot write to read-only shm mapping")
        }
        return writeLock.withLock {
            let odd = seqPtr.pointee.load(ordering: .relaxed) | 1
            seqPtr.pointee.store(odd, ordering: .relaxed)
            atomicMemoryFence(ordering: .releasing)

            payloadLenPtr.pointee.store(UInt32(Self.payloadBytes), ordering: .relaxed)
            flagsPtr.pointee.store(flags, ordering: .relaxed)

            let dstWords = payloadPtr.assumingMemoryBound(to: Atomic<UInt32>.self)
            let inputCount = bands.count
            for idx in 0..<Self.bandCount {
                let raw: Float = idx < inputCount ? bands[idx] : 0.0
                let clamped: Float = raw.isFinite ? min(max(raw, 0.0), 1.0) : 0.0
                dstWords[idx].store(clamped.bitPattern.littleEndian, ordering: .relaxed)
            }

            let even = odd &+ 1
            seqPtr.pointee.store(even, ordering: .releasing)
            return even
        }
    }

    /// Resets all 32 bands and flags to zero (quiescent silence state).
    @discardableResult
    public func writeSilence() throws -> UInt64 {
        try writeBands(UnsafeBufferPointer<Float>(start: nil, count: 0), flags: 0)
    }

    /// Lock-free zero-allocation seqlock read into caller's pre-allocated `>= 32`-element `Float` buffer.
    /// Returns `(seq, flags)` upon observing a torn-free even sequence snapshot.
    public func readBands(
        into destination: UnsafeMutableBufferPointer<Float>,
        maxRetries: Int = 64
    ) throws -> (seq: UInt64, flags: UInt32) {
        guard destination.count >= Self.bandCount else {
            throw OwoCtlError.invalidParams("destination buffer must hold at least \(Self.bandCount) Float bands")
        }
        let srcWords = payloadPtr.assumingMemoryBound(to: Atomic<UInt32>.self)
        let attempts = max(1, maxRetries)

        for attempt in 0..<attempts {
            let seq1 = seqPtr.pointee.load(ordering: .acquiring)
            if (seq1 & 1) != 0 {
                Self.seqlockBackoff(attempt: attempt)
                continue
            }
            let payloadLen = Int(payloadLenPtr.pointee.load(ordering: .relaxed))
            let flags = flagsPtr.pointee.load(ordering: .relaxed)
            if payloadLen != Self.payloadBytes {
                atomicMemoryFence(ordering: .acquiring)
                if seqPtr.pointee.load(ordering: .relaxed) != seq1 {
                    Self.seqlockBackoff(attempt: attempt)
                    continue
                }
                throw OwoCtlError.invalidFrame(
                    "unexpected rms.f32x32.v1 payload_len \(payloadLen) (expected \(Self.payloadBytes))"
                )
            }
            for idx in 0..<Self.bandCount {
                let bits = UInt32(littleEndian: srcWords[idx].load(ordering: .relaxed))
                destination[idx] = Float(bitPattern: bits)
            }
            atomicMemoryFence(ordering: .acquiring)
            let seq2 = seqPtr.pointee.load(ordering: .relaxed)
            if seq1 == seq2 {
                return (seq1, flags)
            }
            Self.seqlockBackoff(attempt: attempt)
        }
        throw OwoCtlError.timeout("shm seqlock read exceeded retry budget under concurrent writes")
    }

    private static func seqlockBackoff(attempt: Int) {
        if attempt >= 16 && (attempt & 15) == 15 {
            // Brief sleep after initial fast yields survives OS/VM writer preemption mid-write.
            Darwin.usleep(100)
        } else if (attempt & 3) == 3 {
            _ = Darwin.sched_yield()
        }
    }

    // MARK: - Darwin Syscall Helpers

    private static func verifyShmFDStat(_ fd: Int32) throws -> Darwin.stat {
        var st = Darwin.stat()
        guard Darwin.fstat(fd, &st) == 0 else {
            let code = errno
            throw OwoCtlError.ioError(context: "fstat shm", code: code, message: String(cString: Darwin.strerror(code)))
        }
        let fileType = st.st_mode & S_IFMT
        guard fileType == S_IFREG else {
            throw OwoCtlError.invalidFrame("expected S_IFREG for shm FD, got mode \(String(st.st_mode, radix: 8))")
        }
        guard st.st_nlink == 0 else {
            throw OwoCtlError.invalidFrame("shm FD must be unlinked (st_nlink == 0), got \(st.st_nlink)")
        }
        let expectedUID = Darwin.geteuid()
        guard st.st_uid == expectedUID else {
            throw OwoCtlError.invalidFrame("shm FD uid \(st.st_uid) does not match euid \(expectedUID)")
        }
        let perm = UInt32(st.st_mode) & 0o7777
        guard perm == 0o600 else {
            throw OwoCtlError.invalidFrame("shm FD mode must be 0600, got \(String(perm, radix: 8))")
        }
        return st
    }

    private static func openVerifiedShmDir(_ path: String) throws -> Int32 {
        let fd = Darwin.open(path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        if fd < 0 {
            let code = errno
            if code == ELOOP {
                throw OwoCtlError.symlinkRefused(path)
            }
            throw OwoCtlError.ioError(context: "open shm dir \(path)", code: code, message: String(cString: Darwin.strerror(code)))
        }
        var st = Darwin.stat()
        guard Darwin.fstat(fd, &st) == 0 else {
            let code = errno
            _ = Darwin.close(fd)
            throw OwoCtlError.ioError(context: "fstat shm dir \(path)", code: code, message: String(cString: Darwin.strerror(code)))
        }
        let expectedUID = Darwin.geteuid()
        let mode = UInt32(st.st_mode) & 0o7777
        if st.st_uid != expectedUID || (mode & 0o077) != 0 {
            _ = Darwin.close(fd)
            throw OwoCtlError.insecurePermissions(
                path: path,
                mode: mode,
                uid: st.st_uid,
                expectedUid: expectedUID,
                reason: "shm directory must be user-owned mode 0700"
            )
        }
        return fd
    }

    private static func openAndUnlinkShmFile(dirFD: Int32, dirPath: String) throws -> OwnedFileDescriptor {
        let pid = ProcessInfo.processInfo.processIdentifier
        for _ in 0..<16 {
            let seq = fileCounter.wrappingAdd(1, ordering: .relaxed).oldValue
            let name = ".owo-shm-\(pid)-\(seq).tmp"
            var rawFD: Int32 = -1
            while true {
                rawFD = name.withCString { cName in
                    Darwin.openat(dirFD, cName, O_RDWR | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
                }
                if rawFD >= 0 { break }
                let code = errno
                if code == EINTR { continue }
                if code == EEXIST { break }
                throw OwoCtlError.ioError(
                    context: "openat shm \(dirPath)/\(name)",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }
            if rawFD < 0 { continue }
            let owned = OwnedFileDescriptor(fd: rawFD)
            let unlinkRC = name.withCString { cName in
                Darwin.unlinkat(dirFD, cName, 0)
            }
            if unlinkRC != 0 {
                let code = errno
                throw OwoCtlError.ioError(
                    context: "unlinkat shm \(dirPath)/\(name)",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }
            return owned
        }
        throw OwoCtlError.ioError(
            context: "allocate unlinked shm file",
            code: EEXIST,
            message: "failed to allocate unique unlinked shm file after 16 attempts"
        )
    }

    private static func mmapFD(_ fd: Int32, totalBytes: Int, writable: Bool) throws -> RmsShmSlot {
        let prot = writable ? (PROT_READ | PROT_WRITE) : PROT_READ
        let mapped = Darwin.mmap(nil, totalBytes, prot, MAP_SHARED, fd, 0)
        guard mapped != MAP_FAILED, let ptr = mapped else {
            let code = errno
            throw OwoCtlError.ioError(context: "mmap shm", code: code, message: String(cString: Darwin.strerror(code)))
        }
        return RmsShmSlot(basePtr: ptr, mappedBytes: totalBytes, writable: writable)
    }
}

/// Fail-closed Darwin `SCM_RIGHTS` single-FD handoff matching `owo-core/crates/owo-ctl/src/stream.rs`.
public enum StreamFDTransfer {
    private static let maxRecvCmsgFDs = 8

    /// Darwin `__DARWIN_ALIGN32` (`<sys/socket.h>`).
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
    public static func send(sockFD: Int32, streamID: UInt32, fd: Int32) throws {
        var tagBE = streamID.bigEndian
        let fdSize = MemoryLayout<Int32>.size
        let controlSize = cmsgSpace(fdSize)
        var controlBuf = [UInt8](repeating: 0, count: controlSize)

        let rc: Int = withUnsafeMutableBytes(of: &tagBE) { tagBuf in
            controlBuf.withUnsafeMutableBytes { cBuf in
                var iov = iovec(iov_base: tagBuf.baseAddress, iov_len: tagBuf.count)
                let hdrPtr = cBuf.baseAddress!.assumingMemoryBound(to: cmsghdr.self)
                hdrPtr.pointee.cmsg_len = socklen_t(cmsgLen(fdSize))
                hdrPtr.pointee.cmsg_level = SOL_SOCKET
                hdrPtr.pointee.cmsg_type = SCM_RIGHTS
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
                        if errno == EINTR { continue }
                        return -1
                    }
                }
            }
        }
        guard rc == 4 else {
            let code = errno
            throw OwoCtlError.ioError(
                context: "sendmsg(SCM_RIGHTS)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
    }

    /// Receives the 4-byte big-endian `streamID` tag and exactly one verified FD over `SCM_RIGHTS`.
    /// Immediately wraps every received FD in `OwnedFileDescriptor` with `FD_CLOEXEC` so zero FDs
    /// leak on `MSG_CTRUNC`, `0` FDs, `> 1` FDs, or `fstat` verification failures.
    public static func recv(
        sockFD: Int32,
        expectedKind: SpeakStreamFdKind = .shm
    ) throws -> (streamID: UInt32, fd: OwnedFileDescriptor) {
        var tagBE: UInt32 = 0
        let fdSize = MemoryLayout<Int32>.size
        let controlSize = cmsgSpace(maxRecvCmsgFDs * fdSize)
        var controlBuf = [UInt8](repeating: 0xFF, count: controlSize)
        var msgFlags: Int32 = 0
        var receivedControlLen = 0

        let receivedBytes: Int = withUnsafeMutableBytes(of: &tagBE) { tagBuf in
            controlBuf.withUnsafeMutableBytes { cBuf in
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
                        if errno == EINTR { continue }
                        return -1
                    }
                }
            }
        }
        if receivedBytes < 0 {
            let code = errno
            if code == EAGAIN || code == EWOULDBLOCK {
                throw OwoCtlError.timeout("recvmsg(SCM_RIGHTS) timed out")
            }
            throw OwoCtlError.ioError(
                context: "recvmsg(SCM_RIGHTS)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }

        // Collect every kernel-installed FD immediately into OwnedFileDescriptor so error returns never leak.
        var receivedFDs: [OwnedFileDescriptor] = []
        var cloexecErr: OwoCtlError?
        var offset = 0
        controlBuf.withUnsafeBytes { cBuf in
            guard let base = cBuf.baseAddress else { return }
            while offset + MemoryLayout<cmsghdr>.size <= receivedControlLen {
                var hdr = cmsghdr()
                withUnsafeMutableBytes(of: &hdr) { hdrDst in
                    hdrDst.copyMemory(from: UnsafeRawBufferPointer(start: base.advanced(by: offset), count: MemoryLayout<cmsghdr>.size))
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
        return (UInt32(bigEndian: tagBE), ownedFD)
    }

    private static func setCloexec(_ fd: Int32) throws {
        let flags = Darwin.fcntl(fd, F_GETFD)
        guard flags >= 0 else {
            let code = errno
            throw OwoCtlError.ioError(context: "fcntl(F_GETFD)", code: code, message: String(cString: Darwin.strerror(code)))
        }
        if (flags & FD_CLOEXEC) != 0 { return }
        guard Darwin.fcntl(fd, F_SETFD, flags | FD_CLOEXEC) == 0 else {
            let code = errno
            throw OwoCtlError.ioError(context: "fcntl(F_SETFD, FD_CLOEXEC)", code: code, message: String(cString: Darwin.strerror(code)))
        }
    }

    private static func verifyFDKind(_ fd: Int32, expected: SpeakStreamFdKind) throws {
        var st = Darwin.stat()
        guard Darwin.fstat(fd, &st) == 0 else {
            let code = errno
            throw OwoCtlError.ioError(context: "fstat SCM_RIGHTS fd", code: code, message: String(cString: Darwin.strerror(code)))
        }
        let fileType = st.st_mode & S_IFMT
        switch expected {
        case .socket:
            guard fileType == S_IFSOCK else {
                throw OwoCtlError.invalidFrame("expected S_IFSOCK for socket stream FD")
            }
        case .shm:
            guard fileType == S_IFREG, st.st_nlink == 0, st.st_uid == Darwin.geteuid(), (UInt32(st.st_mode) & 0o7777) == 0o600 else {
                throw OwoCtlError.invalidFrame("shm stream FD failed unlinked 0600 owner-only verification")
            }
        case .blob:
            let fl = Darwin.fcntl(fd, F_GETFL)
            guard fileType == S_IFREG, fl >= 0, (fl & O_ACCMODE) == O_RDONLY else {
                throw OwoCtlError.invalidFrame("blob stream FD must be regular O_RDONLY file")
            }
        }
    }
}
