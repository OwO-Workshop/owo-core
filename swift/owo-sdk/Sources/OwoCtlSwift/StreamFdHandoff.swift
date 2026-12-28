import Darwin
import Foundation

/// Fail-closed Darwin `SCM_RIGHTS` single-FD handoff matching `crates/owo-ctl/src/stream.rs`.
public enum StreamFdHandoff {
    private static let maxRecvCmsgFDs = 8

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

    /// Receives the 4-byte big-endian `streamID` tag and exactly one FD over `SCM_RIGHTS`.
    /// Extra received FDs are closed immediately so error returns never leak descriptors.
    public static func recv(sockFD: Int32) throws -> (streamID: UInt32, fd: Int32) {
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

        var receivedFDs: [Int32] = []
        var offset = 0
        controlBuf.withUnsafeBytes { cBuf in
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
                            let flags = Darwin.fcntl(rawFD, F_GETFD)
                            if flags >= 0 {
                                _ = Darwin.fcntl(rawFD, F_SETFD, flags | FD_CLOEXEC)
                            }
                            receivedFDs.append(rawFD)
                        }
                    }
                }
                let step = align32(rawLen)
                if step <= 0 { break }
                offset += step
            }
        }

        func closeAll() {
            for fd in receivedFDs where fd >= 0 {
                _ = Darwin.close(fd)
            }
        }

        if (msgFlags & MSG_CTRUNC) != 0 {
            closeAll()
            throw OwoCtlError.invalidFrame("SCM_RIGHTS control message truncated (MSG_CTRUNC)")
        }
        if receivedBytes != 4 {
            closeAll()
            throw OwoCtlError.invalidFrame("expected 4-byte stream_id tag with SCM_RIGHTS, received \(receivedBytes) B")
        }
        guard receivedFDs.count == 1 else {
            closeAll()
            throw OwoCtlError.invalidFrame("expected 1 FD via SCM_RIGHTS, received \(receivedFDs.count)")
        }
        return (UInt32(bigEndian: tagBE), receivedFDs[0])
    }
}
