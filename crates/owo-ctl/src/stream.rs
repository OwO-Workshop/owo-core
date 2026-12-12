//! Binary stream primitives for `owo-ctl` v2 (`stream.open`):
//! - Darwin fail-closed `SCM_RIGHTS` single-FD send/recv (`OwnedFd`, `FD_CLOEXEC`, `fstat`,
//!   `MSG_CTRUNC`, and `> 1` FD rejection without FD leaks).
//! - MSB `inband` binary frames (`bit 31 = 1`; `bit 30` reserved for future CBOR and fail-closed).
//! - 16-byte cache-line-aligned `shm` seqlock header backed by unlinked `0600` files in a `0700`
//!   directory (strictly zero `unix_path` / `direct_socket_path` side sockets).

use std::ffi::CString;
use std::io::{Read, Write};
use std::mem::{align_of, size_of};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{self, NonNull};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering, fence};

use serde::{Deserialize, Serialize};

use crate::MAX_FRAME_BYTES;
use crate::codec::FRAME_HEADER_LEN;
use crate::error::{CtlError, ErrorCode};
use crate::transport::{set_nosigpipe, verify_socket_dir};

/// Maximum concurrent open streams permitted per peer (`v2-master.md` §7.1 #2).
pub const MAX_OPEN_STREAMS_PER_PEER: usize = 32;

/// Number of ancillary FDs sized into the `recvmsg(2)` control buffer so `> 1` FD attacks are
/// detected cleanly and larger bursts trigger kernel `MSG_CTRUNC` without leaking descriptors.
pub const MAX_RECV_CMSG_FDS: usize = 8;

/// Frame header bit 31 (`0x8000_0000`): marks an `inband` binary stream frame.
pub const INBAND_FRAME_BIT: u32 = 0x8000_0000;

/// Frame header bit 30 (`0x4000_0000`): reserved for future opt-in CBOR framing (fail-closed).
pub const CBOR_RESERVED_BIT: u32 = 0x4000_0000;

/// Lower 30 bits of the `u32 BE` frame header carrying payload length in bytes.
pub const FRAME_LEN_MASK: u32 = 0x3FFF_FFFF;

/// Length of the `u32 BE` `stream_id` prefix inside an `inband` frame payload.
pub const INBAND_STREAM_ID_LEN: usize = 4;

/// Total wire header length for an `inband` frame (`u32 BE` frame header + `u32 BE` `stream_id`).
pub const INBAND_HEADER_LEN: usize = FRAME_HEADER_LEN + INBAND_STREAM_ID_LEN;

/// Exact byte size of [`ShmSeqlockHeader`].
pub const SHM_HEADER_BYTES: usize = 16;

/// Upper bound on a single `shm` mapping (`64 MiB`) to prevent unbounded allocations.
pub const MAX_SHM_BYTES: usize = 64 * 1024 * 1024;

static SHM_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Negotiable `stream.open` transport modes in `owo-ctl` v2.
///
/// Legacy ambient side-socket transports (`unix_path`, `direct_socket_path`) are intentionally
/// absent and fail closed with [`ErrorCode::UnsupportedTransport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamTransport {
    /// Out-of-band 1-FD POSIX `SCM_RIGHTS` handoff over `owod.sock`.
    Fd,
    /// Unlinked `0600` shared-memory file with a 16-byte seqlock header handed off via `SCM_RIGHTS`.
    Shm,
    /// Multiplexed MSB (`bit 31 = 1`) binary frames carried inline on the control stream.
    Inband,
}

impl StreamTransport {
    /// Returns the canonical lowercase wire identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fd => "fd",
            Self::Shm => "shm",
            Self::Inband => "inband",
        }
    }

    /// Parses a wire transport string, failing closed with [`ErrorCode::UnsupportedTransport`]
    /// on legacy (`unix_path`, `direct_socket_path`) or unknown transports.
    pub fn parse(raw: &str) -> Result<Self, CtlError> {
        match raw {
            "fd" => Ok(Self::Fd),
            "shm" => Ok(Self::Shm),
            "inband" => Ok(Self::Inband),
            _ => Err(CtlError::stream(
                ErrorCode::UnsupportedTransport,
                format!("unsupported stream transport '{raw}' (allowed: fd, shm, inband)"),
            )),
        }
    }
}

/// Expected POSIX file descriptor kind verified via `fstat(2)` on `SCM_RIGHTS` receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamFdKind {
    /// Connected `AF_UNIX` `socketpair` descriptor (`S_IFSOCK`).
    Socket,
    /// Unlinked user-owned `0600` regular file for seqlock shared memory (`S_IFREG`).
    Shm,
    /// Read-only regular file descriptor for zero-copy bulk transfers (`S_IFREG`).
    Blob,
}

/// Classification of a decoded 4-byte `u32 BE` wire frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameHeaderKind {
    /// Standard JSON control-plane frame (`bit 31 = 0`, `bit 30 = 0`).
    Json { payload_len: usize },
    /// Multiplexed binary `inband` stream frame (`bit 31 = 1`, `bit 30 = 0`).
    Inband { payload_len: usize },
}

/// Decoded `inband` binary frame (`bit 31 = 1`, `stream_id: u32 BE`, raw payload bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InbandFrame {
    pub stream_id: u32,
    pub payload: Vec<u8>,
}

/// Validates and classifies a 4-byte `u32 BE` wire header word.
///
/// Always fails closed if reserved `bit 30` (`CBOR_RESERVED_BIT`) is set, if the payload length
/// is zero, or if the payload length exceeds `max_frame_bytes.min(MAX_FRAME_BYTES)`.
pub fn parse_wire_header(
    header_word: u32,
    max_frame_bytes: usize,
) -> Result<FrameHeaderKind, CtlError> {
    if (header_word & CBOR_RESERVED_BIT) != 0 {
        return Err(CtlError::InvalidFrame(
            "reserved CBOR frame header bit 30 is set".into(),
        ));
    }
    let cap = max_frame_bytes.min(MAX_FRAME_BYTES);
    let payload_len = (header_word & FRAME_LEN_MASK) as usize;
    if payload_len == 0 {
        return Err(CtlError::InvalidFrame(
            "zero-length frame is forbidden".into(),
        ));
    }
    if payload_len > cap {
        return Err(CtlError::FrameTooLarge {
            len: payload_len,
            max: cap,
        });
    }
    if (header_word & INBAND_FRAME_BIT) != 0 {
        Ok(FrameHeaderKind::Inband { payload_len })
    } else {
        Ok(FrameHeaderKind::Json { payload_len })
    }
}

/// Encodes an `inband` MSB binary frame (`bit 31 = 1`, `bit 30 = 0`).
pub fn encode_inband_frame(
    stream_id: u32,
    payload: &[u8],
    max_frame_bytes: usize,
) -> Result<Vec<u8>, CtlError> {
    let cap = max_frame_bytes.min(MAX_FRAME_BYTES);
    let body_len = INBAND_STREAM_ID_LEN
        .checked_add(payload.len())
        .ok_or(CtlError::FrameTooLarge {
            len: usize::MAX,
            max: cap,
        })?;
    if body_len > cap {
        return Err(CtlError::FrameTooLarge {
            len: body_len,
            max: cap,
        });
    }
    let body_u32 = u32::try_from(body_len).map_err(|_| CtlError::FrameTooLarge {
        len: body_len,
        max: cap,
    })?;
    if (body_u32 & !FRAME_LEN_MASK) != 0 {
        return Err(CtlError::FrameTooLarge {
            len: body_len,
            max: cap,
        });
    }
    let header_word = INBAND_FRAME_BIT | body_u32;
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + body_len);
    out.extend_from_slice(&header_word.to_be_bytes());
    out.extend_from_slice(&stream_id.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Decodes a complete single `inband` MSB binary frame (rejecting JSON frames, bit 30,
/// truncated payloads, or trailing bytes).
pub fn decode_inband_frame(
    frame_bytes: &[u8],
    max_frame_bytes: usize,
) -> Result<InbandFrame, CtlError> {
    if frame_bytes.len() < FRAME_HEADER_LEN {
        return Err(CtlError::InvalidFrame(format!(
            "inband frame shorter than 4-byte header ({} B)",
            frame_bytes.len()
        )));
    }
    let header_word = u32::from_be_bytes([
        frame_bytes[0],
        frame_bytes[1],
        frame_bytes[2],
        frame_bytes[3],
    ]);
    let payload_len = match parse_wire_header(header_word, max_frame_bytes)? {
        FrameHeaderKind::Inband { payload_len } => payload_len,
        FrameHeaderKind::Json { .. } => {
            return Err(CtlError::InvalidFrame(
                "expected inband MSB frame (bit 31 = 1), received JSON control frame".into(),
            ));
        }
    };
    if payload_len < INBAND_STREAM_ID_LEN {
        return Err(CtlError::InvalidFrame(format!(
            "inband frame body ({payload_len} B) shorter than 4-byte stream_id"
        )));
    }
    let body = &frame_bytes[FRAME_HEADER_LEN..];
    if body.len() != payload_len {
        return Err(CtlError::InvalidFrame(format!(
            "declared inband length {payload_len} does not match body length {}",
            body.len()
        )));
    }
    let stream_id = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
    Ok(InbandFrame {
        stream_id,
        payload: body[INBAND_STREAM_ID_LEN..].to_vec(),
    })
}

/// Synchronously writes one `inband` MSB binary frame to `writer` and flushes.
pub fn write_inband_frame<W: Write>(
    writer: &mut W,
    stream_id: u32,
    payload: &[u8],
    max_frame_bytes: usize,
) -> Result<(), CtlError> {
    let bytes = encode_inband_frame(stream_id, payload, max_frame_bytes)?;
    writer
        .write_all(&bytes)
        .map_err(|err| CtlError::io("write_inband_frame", err))?;
    writer
        .flush()
        .map_err(|err| CtlError::io("flush_inband_frame", err))?;
    Ok(())
}

/// Synchronously reads one `inband` MSB binary frame from `reader`, validating the header before
/// allocating the payload buffer.
pub fn read_inband_frame<R: Read>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<InbandFrame, CtlError> {
    let mut header = [0u8; FRAME_HEADER_LEN];
    read_exact_stream(reader, &mut header, "inband frame header")?;
    let payload_len = match parse_wire_header(u32::from_be_bytes(header), max_frame_bytes)? {
        FrameHeaderKind::Inband { payload_len } => payload_len,
        FrameHeaderKind::Json { .. } => {
            return Err(CtlError::InvalidFrame(
                "expected inband MSB frame (bit 31 = 1), received JSON control frame".into(),
            ));
        }
    };
    if payload_len < INBAND_STREAM_ID_LEN {
        return Err(CtlError::InvalidFrame(format!(
            "inband frame body ({payload_len} B) shorter than 4-byte stream_id"
        )));
    }
    let mut stream_id_buf = [0u8; INBAND_STREAM_ID_LEN];
    read_exact_stream(reader, &mut stream_id_buf, "inband stream_id")?;
    let mut payload = vec![0u8; payload_len - INBAND_STREAM_ID_LEN];
    if !payload.is_empty() {
        read_exact_stream(reader, &mut payload, "inband payload")?;
    }
    Ok(InbandFrame {
        stream_id: u32::from_be_bytes(stream_id_buf),
        payload,
    })
}

fn read_exact_stream<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
    what: &str,
) -> Result<(), CtlError> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => {
                return Err(CtlError::InvalidFrame(format!(
                    "unexpected EOF while reading {what} ({filled}/{} bytes)",
                    buf.len()
                )));
            }
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(CtlError::Timeout(format!(
                    "timed out reading {what}: {err}"
                )));
            }
            Err(err) => return Err(CtlError::io(format!("read {what}"), err)),
        }
    }
    Ok(())
}

/// Sets `FD_CLOEXEC` on `fd` via `fcntl(F_GETFD)` / `fcntl(F_SETFD)`.
///
/// Mandatory on macOS because Darwin lacks `MSG_CMSG_CLOEXEC` on `recvmsg(2)`.
pub fn set_fd_cloexec(fd: RawFd) -> Result<(), CtlError> {
    // SAFETY: `F_GETFD` takes no variadic argument and checks fd validity in the kernel.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(CtlError::io(
            "fcntl(F_GETFD)",
            std::io::Error::last_os_error(),
        ));
    }
    if (flags & libc::FD_CLOEXEC) != 0 {
        return Ok(());
    }
    // SAFETY: `F_SETFD` accepts a single `c_int` flag mask.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(CtlError::io(
            "fcntl(F_SETFD, FD_CLOEXEC)",
            std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}

/// Queries whether `FD_CLOEXEC` is currently set on `fd`.
pub fn is_fd_cloexec(fd: RawFd) -> Result<bool, CtlError> {
    // SAFETY: `F_GETFD` takes no variadic argument.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(CtlError::io(
            "fcntl(F_GETFD)",
            std::io::Error::last_os_error(),
        ));
    }
    Ok((flags & libc::FD_CLOEXEC) != 0)
}

fn fstat_fd(fd: RawFd) -> Result<libc::stat, CtlError> {
    // SAFETY: `libc::stat` is a plain C POD struct where all-zero initialization is valid.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `st` is writable for the duration of `fstat`.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(CtlError::io("fstat", std::io::Error::last_os_error()));
    }
    Ok(st)
}

/// Verifies via `fstat(2)` that `fd` matches the expected [`StreamFdKind`].
///
/// Fails closed with [`ErrorCode::InvalidFrame`] on type mismatch or insecure `Shm` ownership/mode.
pub fn verify_fd_kind(fd: RawFd, expected: StreamFdKind) -> Result<(), CtlError> {
    let st = fstat_fd(fd)?;
    let file_type = st.st_mode & libc::S_IFMT;
    match expected {
        StreamFdKind::Socket => {
            if file_type != libc::S_IFSOCK {
                return Err(CtlError::InvalidFrame(format!(
                    "expected S_IFSOCK for Socket stream FD, got mode {:#o}",
                    st.st_mode
                )));
            }
        }
        StreamFdKind::Shm => {
            if file_type != libc::S_IFREG {
                return Err(CtlError::InvalidFrame(format!(
                    "expected S_IFREG for Shm stream FD, got mode {:#o}",
                    st.st_mode
                )));
            }
            // SAFETY: `geteuid()` is thread-safe and infallible.
            let expected_uid = unsafe { libc::geteuid() };
            if st.st_uid != expected_uid {
                return Err(CtlError::InvalidFrame(format!(
                    "shm FD uid {} does not match current euid {expected_uid}",
                    st.st_uid
                )));
            }
            let perm = u32::from(st.st_mode) & 0o7777;
            if (perm & 0o077) != 0 {
                return Err(CtlError::InvalidFrame(format!(
                    "shm FD exposes group/world permission bits ({perm:#o}; must be 0600)"
                )));
            }
        }
        StreamFdKind::Blob => {
            if file_type != libc::S_IFREG {
                return Err(CtlError::InvalidFrame(format!(
                    "expected S_IFREG for Blob stream FD, got mode {:#o}",
                    st.st_mode
                )));
            }
        }
    }
    Ok(())
}

/// Sends `payload` (`>= 1` B) accompanied by exactly one POSIX file descriptor via `SCM_RIGHTS`.
///
/// Does not close `fd`; callers holding an [`OwnedFd`] may drop it immediately after `Ok`.
pub fn send_stream_fd(
    sock_fd: RawFd,
    payload: &[u8],
    fd: BorrowedFd<'_>,
) -> Result<usize, CtlError> {
    if payload.is_empty() {
        return Err(CtlError::InvalidFrame(
            "SCM_RIGHTS sendmsg requires at least 1 byte of payload".into(),
        ));
    }
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr() as *mut libc::c_void,
        iov_len: payload.len(),
    };
    let fd_bytes = size_of::<RawFd>() as libc::c_uint;
    // SAFETY: `CMSG_SPACE` is a pure alignment/size calculation.
    let cmsg_space = unsafe { libc::CMSG_SPACE(fd_bytes) } as usize;
    let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(size_of::<u64>())];

    // SAFETY: `msghdr` is a plain C POD struct where all-zero initialization is valid.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
    msg.msg_controllen = cmsg_space as _;

    // SAFETY: `msg_control` is 8-byte aligned and sized via `CMSG_SPACE`.
    let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
    if cmsg.is_null() {
        return Err(CtlError::stream(
            ErrorCode::InternalError,
            "CMSG_FIRSTHDR returned null while building SCM_RIGHTS message",
        ));
    }
    let raw_fd = fd.as_raw_fd();
    // SAFETY: `cmsg` points within `cmsg_buf` with room for one `RawFd`.
    unsafe {
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes) as _;
        ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>(), raw_fd);
    }

    #[cfg(target_os = "linux")]
    let flags = libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;

    loop {
        // SAFETY: `msg`, `iov`, `payload`, and `cmsg_buf` remain live for the duration of `sendmsg`.
        let rc = unsafe { libc::sendmsg(sock_fd, &msg, flags) };
        if rc >= 0 {
            return Ok(rc as usize);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if matches!(
            err.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            return Err(CtlError::Timeout(format!(
                "sendmsg(SCM_RIGHTS) timed out: {err}"
            )));
        }
        return Err(CtlError::io("sendmsg(SCM_RIGHTS)", err));
    }
}

/// Receives `>= 1` B of payload and exactly one `SCM_RIGHTS` file descriptor from `sock_fd`.
///
/// Fail-closed Darwin hygiene:
/// - Immediately wraps every received FD in [`OwnedFd`] and sets `FD_CLOEXEC` so zero FDs leak
///   on any error path.
/// - Fails closed with [`ErrorCode::InvalidFrame`] on `MSG_CTRUNC`, `0` FDs, or `> 1` FDs.
/// - Verifies `fstat(2)` matches `expected_kind` and applies `SO_NOSIGPIPE` on sockets.
pub fn recv_stream_fd(
    sock_fd: RawFd,
    buf: &mut [u8],
    expected_kind: StreamFdKind,
) -> Result<(usize, OwnedFd), CtlError> {
    if buf.is_empty() {
        return Err(CtlError::InvalidFrame(
            "SCM_RIGHTS recvmsg requires a non-empty payload buffer".into(),
        ));
    }
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast::<libc::c_void>(),
        iov_len: buf.len(),
    };
    let fd_array_bytes = (MAX_RECV_CMSG_FDS * size_of::<RawFd>()) as libc::c_uint;
    // SAFETY: `CMSG_SPACE` is a pure alignment/size calculation.
    let cmsg_space = unsafe { libc::CMSG_SPACE(fd_array_bytes) } as usize;
    // Pre-fill with `0xFF` (`RawFd = -1`) so unwritten slots can never be mistaken for FD 0 (stdin).
    let mut cmsg_buf = vec![u64::MAX; cmsg_space.div_ceil(size_of::<u64>())];

    // SAFETY: `msghdr` is a plain C POD struct where all-zero initialization is valid.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
    msg.msg_controllen = cmsg_space as _;

    let received_bytes = loop {
        // SAFETY: `msg`, `iov`, `buf`, and `cmsg_buf` remain live for the duration of `recvmsg`.
        let rc = unsafe { libc::recvmsg(sock_fd, &mut msg, 0) };
        if rc >= 0 {
            break rc as usize;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if matches!(
            err.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            return Err(CtlError::Timeout(format!(
                "recvmsg(SCM_RIGHTS) timed out: {err}"
            )));
        }
        return Err(CtlError::io("recvmsg(SCM_RIGHTS)", err));
    };

    // Collect EVERY kernel-installed FD into `OwnedFd` first so any error return closes all of them.
    // Clamp strictly to `msg.msg_controllen` (never trusting `cmsg_len` past `ctrl_end`, which on
    // Darwin `MSG_CTRUNC` can exceed the bytes actually copied by the kernel).
    let mut received_fds: Vec<OwnedFd> = Vec::new();
    let mut cloexec_err: Option<CtlError> = None;
    let ctrl_start = cmsg_buf.as_ptr() as usize;
    let ctrl_len = (msg.msg_controllen as usize).min(cmsg_space);
    let ctrl_end = ctrl_start.saturating_add(ctrl_len);
    // SAFETY: `CMSG_LEN(0)` computes the fixed header overhead of `cmsghdr`.
    let cmsg_hdr_len = unsafe { libc::CMSG_LEN(0) } as usize;
    // SAFETY: `msg` was populated by a successful `recvmsg` call with `cmsg_buf` live.
    let mut cmsg = if ctrl_len >= size_of::<libc::cmsghdr>() {
        unsafe { libc::CMSG_FIRSTHDR(&msg) }
    } else {
        ptr::null_mut()
    };
    while !cmsg.is_null() {
        let cmsg_addr = cmsg as usize;
        if cmsg_addr < ctrl_start
            || cmsg_addr.saturating_add(size_of::<libc::cmsghdr>()) > ctrl_end
        {
            break;
        }
        // SAFETY: `cmsg` is bounds-checked inside `[ctrl_start, ctrl_end)`.
        let (level, ty, raw_len) = unsafe {
            (
                (*cmsg).cmsg_level,
                (*cmsg).cmsg_type,
                (*cmsg).cmsg_len as usize,
            )
        };
        let bounded_len = raw_len.min(ctrl_end.saturating_sub(cmsg_addr));
        if level == libc::SOL_SOCKET && ty == libc::SCM_RIGHTS && bounded_len > cmsg_hdr_len {
            // SAFETY: `CMSG_DATA` returns a pointer to the payload bytes within `cmsg_buf`.
            let data_ptr = unsafe { libc::CMSG_DATA(cmsg) };
            let data_addr = data_ptr as usize;
            let max_data_bytes = ctrl_end.saturating_sub(data_addr);
            let data_bytes = bounded_len.saturating_sub(cmsg_hdr_len).min(max_data_bytes);
            let count = data_bytes / size_of::<RawFd>();
            for idx in 0..count {
                // SAFETY: `idx * size_of::<RawFd>()` stays within `[data_addr, ctrl_end)`.
                let raw = unsafe {
                    ptr::read_unaligned(data_ptr.add(idx * size_of::<RawFd>()).cast::<RawFd>())
                };
                if raw >= 0 {
                    // SAFETY: `raw` is a fresh file descriptor installed by the kernel via `recvmsg`.
                    let owned = unsafe { OwnedFd::from_raw_fd(raw) };
                    if cloexec_err.is_none()
                        && let Err(err) = set_fd_cloexec(owned.as_raw_fd())
                    {
                        cloexec_err = Some(err);
                    }
                    received_fds.push(owned);
                }
            }
        }
        // SAFETY: Advances to the next control header within `cmsg_buf` or returns null.
        cmsg = unsafe { libc::CMSG_NXTHDR(&msg, cmsg) };
    }

    if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
        return Err(CtlError::InvalidFrame(
            "SCM_RIGHTS control message truncated (MSG_CTRUNC)".into(),
        ));
    }
    if received_bytes == 0 {
        return Err(CtlError::InvalidFrame(
            "unexpected EOF while receiving SCM_RIGHTS FD".into(),
        ));
    }
    if let Some(err) = cloexec_err {
        return Err(err);
    }
    if received_fds.is_empty() {
        return Err(CtlError::InvalidFrame(
            "expected 1 FD via SCM_RIGHTS, received 0".into(),
        ));
    }
    if received_fds.len() > 1 {
        return Err(CtlError::InvalidFrame(format!(
            "expected 1 FD via SCM_RIGHTS, received {} (> 1)",
            received_fds.len()
        )));
    }

    let Some(fd) = received_fds.pop() else {
        return Err(CtlError::InvalidFrame(
            "expected 1 FD via SCM_RIGHTS, received 0".into(),
        ));
    };
    verify_fd_kind(fd.as_raw_fd(), expected_kind)?;
    if expected_kind == StreamFdKind::Socket
        && let Err(err) = set_nosigpipe(fd.as_raw_fd())
    {
        let ignorable = matches!(
            &err,
            CtlError::Io { source, .. }
                if matches!(source.raw_os_error(), Some(libc::EINVAL | libc::ENOTCONN))
        );
        if !ignorable {
            return Err(err);
        }
    }
    Ok((received_bytes, fd))
}

/// 16-byte cache-line-aligned `shm` seqlock header placed at offset `0` of every shared-memory
/// stream mapping (`v2-master.md` §7.1 #7, §8).
///
/// Protocol:
/// - `seq` is even when the payload slot is quiescent and odd while a write is in progress.
/// - Writers increment `seq` to odd (`Release`), update `payload_len`/`flags` and payload bytes,
///   issue a `Release` fence, then store `seq + 1` (`Release`).
/// - Readers load `seq` (`Acquire`), retry if odd, copy `payload_len` bytes, issue an `Acquire`
///   fence, re-read `seq`, and accept only when `seq1 == seq2`.
#[repr(C, align(16))]
#[derive(Debug)]
pub struct ShmSeqlockHeader {
    pub seq: AtomicU64,
    pub payload_len: AtomicU32,
    pub flags: AtomicU32,
}

const _: () = assert!(size_of::<ShmSeqlockHeader>() == SHM_HEADER_BYTES);
const _: () = assert!(align_of::<ShmSeqlockHeader>() == 16);

/// RAII `mmap(MAP_SHARED)` wrapper around an unlinked `0600` file carrying a 16-byte
/// [`ShmSeqlockHeader`] followed by a `capacity`-byte atomic payload slot.
#[derive(Debug)]
pub struct ShmRegion {
    ptr: NonNull<u8>,
    total_len: usize,
    writable: bool,
    write_lock: Mutex<()>,
}

// SAFETY: Every shared memory read/write uses atomic operations with explicit Acquire/Release
// fences, and concurrent writes within a process are serialized by `write_lock`.
unsafe impl Send for ShmRegion {}
// SAFETY: Shared references synchronize writers via `write_lock` and readers via atomic seqlock.
unsafe impl Sync for ShmRegion {}

impl ShmRegion {
    /// Creates an unlinked `0600` backing file inside verified `0700` `shm_dir`, maps it
    /// read-write, initializes the 16-byte [`ShmSeqlockHeader`], and returns `(region, fd)` so the
    /// caller can transfer `fd` over `SCM_RIGHTS` and drop it once sent.
    pub fn create_unlinked(
        shm_dir: &Path,
        payload_capacity: usize,
    ) -> Result<(Self, OwnedFd), CtlError> {
        verify_socket_dir(shm_dir)?;
        if payload_capacity == 0 {
            return Err(CtlError::InvalidParams(
                "shm payload_capacity must be >= 1 byte".into(),
            ));
        }
        let total_len =
            SHM_HEADER_BYTES
                .checked_add(payload_capacity)
                .ok_or(CtlError::FrameTooLarge {
                    len: usize::MAX,
                    max: MAX_SHM_BYTES,
                })?;
        if total_len > MAX_SHM_BYTES {
            return Err(CtlError::FrameTooLarge {
                len: total_len,
                max: MAX_SHM_BYTES,
            });
        }
        let off_len = libc::off_t::try_from(total_len).map_err(|_| CtlError::FrameTooLarge {
            len: total_len,
            max: MAX_SHM_BYTES,
        })?;

        let owned_fd = open_and_unlink_shm_file(shm_dir)?;

        // SAFETY: `owned_fd` is a newly created unlinked regular file owned by this process.
        if unsafe { libc::fchmod(owned_fd.as_raw_fd(), 0o600) } != 0 {
            return Err(CtlError::io(
                "fchmod(0600) shm",
                std::io::Error::last_os_error(),
            ));
        }
        // SAFETY: `owned_fd` is open `O_RDWR` and `off_len` is positive and bounded.
        if unsafe { libc::ftruncate(owned_fd.as_raw_fd(), off_len) } != 0 {
            return Err(CtlError::io(
                "ftruncate shm",
                std::io::Error::last_os_error(),
            ));
        }

        let region = mmap_fd(&owned_fd, total_len, true)?;
        let header = region.header();
        header.seq.store(0, Ordering::Relaxed);
        header.payload_len.store(0, Ordering::Relaxed);
        header.flags.store(0, Ordering::Relaxed);
        fence(Ordering::Release);
        Ok((region, owned_fd))
    }

    /// Maps an `SCM_RIGHTS`-received `Shm` file descriptor after `fstat(2)` verification.
    pub fn map_from_fd(fd: &OwnedFd, writable: bool) -> Result<Self, CtlError> {
        verify_fd_kind(fd.as_raw_fd(), StreamFdKind::Shm)?;
        let st = fstat_fd(fd.as_raw_fd())?;
        let total_len = usize::try_from(st.st_size).map_err(|_| {
            CtlError::InvalidFrame(format!("invalid negative shm st_size {}", st.st_size))
        })?;
        if total_len <= SHM_HEADER_BYTES {
            return Err(CtlError::InvalidFrame(format!(
                "shm file too small ({total_len} B; need > {SHM_HEADER_BYTES} B)"
            )));
        }
        if total_len > MAX_SHM_BYTES {
            return Err(CtlError::FrameTooLarge {
                len: total_len,
                max: MAX_SHM_BYTES,
            });
        }
        mmap_fd(fd, total_len, writable)
    }

    /// Payload capacity in bytes (excluding the 16-byte seqlock header).
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.total_len - SHM_HEADER_BYTES
    }

    /// Returns a shared reference to the 16-byte seqlock header at offset `0`.
    #[must_use]
    pub fn header(&self) -> &ShmSeqlockHeader {
        // SAFETY: `mmap` returns a page-aligned (>= 4096 B) pointer with `total_len > 16`.
        unsafe { &*self.ptr.as_ptr().cast::<ShmSeqlockHeader>() }
    }

    fn payload_atoms(&self) -> &[AtomicU8] {
        // SAFETY: `self.ptr + SHM_HEADER_BYTES` is valid for `self.capacity()` bytes, and
        // `AtomicU8` has size 1 and alignment 1 matching `u8`.
        unsafe {
            std::slice::from_raw_parts(
                self.ptr.as_ptr().add(SHM_HEADER_BYTES).cast::<AtomicU8>(),
                self.capacity(),
            )
        }
    }

    /// Publishes `payload` and `flags` into the shared slot using the seqlock protocol.
    ///
    /// Returns the new quiescent even sequence number.
    pub fn write_slot(&self, payload: &[u8], flags: u32) -> Result<u64, CtlError> {
        if !self.writable {
            return Err(CtlError::stream(
                ErrorCode::Forbidden,
                "cannot write to a read-only shm mapping",
            ));
        }
        if payload.len() > self.capacity() {
            return Err(CtlError::FrameTooLarge {
                len: payload.len(),
                max: self.capacity(),
            });
        }
        let len_u32 = u32::try_from(payload.len()).map_err(|_| CtlError::FrameTooLarge {
            len: payload.len(),
            max: self.capacity(),
        })?;

        let _guard = self.write_lock.lock().map_err(|_| CtlError::LockPoisoned)?;
        let header = self.header();
        let prev = header.seq.load(Ordering::Relaxed);
        let odd = if (prev & 1) == 0 {
            prev.wrapping_add(1)
        } else {
            prev
        };
        header.seq.store(odd, Ordering::Relaxed);
        fence(Ordering::Release);

        header.payload_len.store(len_u32, Ordering::Relaxed);
        header.flags.store(flags, Ordering::Relaxed);
        let dst = self.payload_atoms();
        for (slot, &byte) in dst.iter().zip(payload.iter()) {
            slot.store(byte, Ordering::Relaxed);
        }

        fence(Ordering::Release);
        let even = odd.wrapping_add(1);
        header.seq.store(even, Ordering::Release);
        Ok(even)
    }

    /// Copies a consistent snapshot from the shared slot into `out`, returning `(seq, flags)`.
    pub fn read_slot(&self, out: &mut Vec<u8>, max_retries: usize) -> Result<(u64, u32), CtlError> {
        let header = self.header();
        let src = self.payload_atoms();
        let attempts = max_retries.max(1);

        for _ in 0..attempts {
            let seq1 = header.seq.load(Ordering::Acquire);
            if (seq1 & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }
            let len = header.payload_len.load(Ordering::Relaxed) as usize;
            let flags = header.flags.load(Ordering::Relaxed);
            if len > src.len() {
                fence(Ordering::Acquire);
                if header.seq.load(Ordering::Relaxed) != seq1 {
                    std::hint::spin_loop();
                    continue;
                }
                return Err(CtlError::InvalidFrame(format!(
                    "shm header payload_len {len} exceeds capacity {}",
                    src.len()
                )));
            }
            out.clear();
            out.reserve(len);
            for atom in &src[..len] {
                out.push(atom.load(Ordering::Relaxed));
            }
            fence(Ordering::Acquire);
            let seq2 = header.seq.load(Ordering::Relaxed);
            if seq1 == seq2 {
                return Ok((seq1, flags));
            }
            std::hint::spin_loop();
        }
        Err(CtlError::Timeout(
            "shm seqlock read exceeded retry budget under concurrent writes".into(),
        ))
    }
}

impl Drop for ShmRegion {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.total_len` came from a successful `libc::mmap` call.
        let _ = unsafe { libc::munmap(self.ptr.as_ptr().cast::<libc::c_void>(), self.total_len) };
    }
}

fn open_and_unlink_shm_file(shm_dir: &Path) -> Result<OwnedFd, CtlError> {
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = SHM_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = shm_dir.join(format!(".owo-shm-{pid}-{seq}.tmp"));
        let c_path =
            CString::new(path.as_os_str().as_bytes()).map_err(|_| CtlError::InvalidPath {
                path: path.display().to_string(),
                reason: "shm path contains NUL byte".into(),
            })?;
        // SAFETY: `c_path` is NUL-terminated; variadic `open(2)` mode uses `c_uint` on Darwin.
        let raw_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw_fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EEXIST) {
                continue;
            }
            return Err(CtlError::io(format!("open shm {}", path.display()), err));
        }
        // SAFETY: `raw_fd` is a newly opened descriptor owned exclusively by this call.
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        // Immediately unlink so zero backing path lingers on disk (`v2-master.md` §7.1 #7).
        // SAFETY: `c_path` is the exact path just created with `O_CREAT | O_EXCL`.
        if unsafe { libc::unlink(c_path.as_ptr()) } != 0 {
            return Err(CtlError::io(
                format!("unlink shm {}", path.display()),
                std::io::Error::last_os_error(),
            ));
        }
        return Ok(owned);
    }
    Err(CtlError::stream(
        ErrorCode::Unavailable,
        "failed to allocate unique unlinked shm file after 16 attempts",
    ))
}

fn mmap_fd(fd: &OwnedFd, total_len: usize, writable: bool) -> Result<ShmRegion, CtlError> {
    let prot = if writable {
        libc::PROT_READ | libc::PROT_WRITE
    } else {
        libc::PROT_READ
    };
    // SAFETY: `fd` is a verified regular file of size `total_len > 0`.
    let raw_ptr = unsafe {
        libc::mmap(
            ptr::null_mut(),
            total_len,
            prot,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if raw_ptr == libc::MAP_FAILED {
        return Err(CtlError::io("mmap shm", std::io::Error::last_os_error()));
    }
    let Some(ptr) = NonNull::new(raw_ptr.cast::<u8>()) else {
        return Err(CtlError::stream(
            ErrorCode::InternalError,
            "mmap returned null pointer",
        ));
    };
    Ok(ShmRegion {
        ptr,
        total_len,
        writable,
        write_lock: Mutex::new(()),
    })
}
