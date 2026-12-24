//! Binary stream primitives for `owo-ctl` v2 (`stream.open`):
//! - Darwin fail-closed `SCM_RIGHTS` single-FD send/recv (`OwnedFd`, `FD_CLOEXEC`, `fstat`,
//!   `MSG_CTRUNC`, and `> 1` FD rejection without FD leaks).
//! - MSB `inband` binary frames (`bit 31 = 1`; `bit 30` reserved for future CBOR and fail-closed).
//! - 16-byte aligned `shm` seqlock header backed by unlinked `0600` files in a pinned `0700`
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

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::MAX_FRAME_BYTES;
use crate::codec::FRAME_HEADER_LEN;
use crate::error::{CtlError, ErrorCode};
use crate::transport::set_nosigpipe;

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

/// Exact byte size of [`ShmSeqlockHeader`].
pub const SHM_HEADER_BYTES: usize = 16;

/// Upper bound on a single `shm` mapping (`64 MiB`) to prevent unbounded allocations.
pub const MAX_SHM_BYTES: usize = 64 * 1024 * 1024;

const _: () = assert!(MAX_FRAME_BYTES <= FRAME_LEN_MASK as usize);
const _: () = assert!(MAX_SHM_BYTES <= u32::MAX as usize);

static SHM_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Negotiable `stream.open` transport modes in `owo-ctl` v2.
///
/// Reserved/future transports (`shm_ring`, `mach_port`, and forward-tolerant `Unknown(String)`)
/// deserialize without crashing framing and fail closed during negotiation with
/// [`ErrorCode::UnsupportedTransport`]. Legacy ambient side-socket transports (`unix_path`,
/// `direct_socket_path`) are rejected fail-closed with [`ErrorCode::UnsupportedTransport`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StreamTransport {
    /// Out-of-band 1-FD POSIX `SCM_RIGHTS` handoff over `owod.sock`.
    Fd,
    /// Unlinked `0600` shared-memory file with a 16-byte seqlock header handed off via `SCM_RIGHTS`.
    Shm,
    /// Multiplexed MSB (`bit 31 = 1`) binary frames carried inline on the control stream.
    Inband,
    /// Reserved future shared-memory ring transport (`v2-master.md` §7.1).
    ShmRing,
    /// Reserved future Darwin Mach port transport (`v2-master.md` §7.1).
    MachPort,
    /// Forward-tolerant unknown future transport token.
    Unknown(String),
}

impl StreamTransport {
    /// Returns the canonical lowercase wire identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Fd => "fd",
            Self::Shm => "shm",
            Self::Inband => "inband",
            Self::ShmRing => "shm_ring",
            Self::MachPort => "mach_port",
            Self::Unknown(raw) => raw.as_str(),
        }
    }

    /// Validates forward-tolerant transport tokens, rejecting legacy ambient side-socket modes
    /// (`unix_path`, `direct_socket_path`) with [`ErrorCode::UnsupportedTransport`] and malformed
    /// tokens (empty, `> 64` B, or ASCII control bytes) with [`ErrorCode::InvalidParams`].
    pub fn validate(&self) -> Result<(), CtlError> {
        if let Self::Unknown(raw) = self {
            if matches!(raw.as_str(), "unix_path" | "direct_socket_path") {
                return Err(CtlError::stream(
                    ErrorCode::UnsupportedTransport,
                    format!("legacy side-socket stream transport '{raw}' is forbidden in v2"),
                ));
            }
            if raw.is_empty() || raw.len() > 64 {
                return Err(CtlError::InvalidParams(
                    "unknown StreamTransport value length must be 1..=64 bytes".into(),
                ));
            }
            if raw.bytes().any(|b| b < 0x20 || b == 0x7F) {
                return Err(CtlError::InvalidParams(
                    "unknown StreamTransport value must not contain control bytes".into(),
                ));
            }
        }
        Ok(())
    }

    /// Parses a wire transport string, failing closed with [`ErrorCode::UnsupportedTransport`]
    /// on legacy (`unix_path`, `direct_socket_path`), reserved (`shm_ring`, `mach_port`), or
    /// unknown transports.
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

impl Serialize for StreamTransport {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for StreamTransport {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        let parsed = match raw.as_str() {
            "fd" => Self::Fd,
            "shm" => Self::Shm,
            "inband" => Self::Inband,
            "shm_ring" => Self::ShmRing,
            "mach_port" => Self::MachPort,
            _ => Self::Unknown(raw),
        };
        parsed.validate().map_err(de::Error::custom)?;
        Ok(parsed)
    }
}

/// Expected POSIX file descriptor kind verified via `fstat(2)` on `SCM_RIGHTS` receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamFdKind {
    /// Connected `AF_UNIX` `socketpair` descriptor (`S_IFSOCK`).
    Socket,
    /// Unlinked user-owned `0600` regular file for seqlock shared memory (`S_IFREG`, `st_nlink == 0`).
    Shm,
    /// Read-only regular file descriptor for zero-copy bulk transfers (`S_IFREG`, `O_RDONLY`).
    Blob,
}

/// Classification of a decoded 4-byte `u32 BE` wire frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameHeaderKind {
    /// Standard JSON control-plane frame (`bit 31 = 0`, `bit 30 = 0`).
    Json { payload_len: usize },
    /// Multiplexed binary `inband` stream frame (`bit 31 = 1`, `bit 30 = 0`, `>= 4` B).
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
/// Fails closed if reserved `bit 30` (`CBOR_RESERVED_BIT`) is set, if `payload_len == 0`,
/// if an `inband` frame declares fewer than 4 bytes (`stream_id`), or if `payload_len`
/// exceeds `max_frame_bytes.min(MAX_FRAME_BYTES)`.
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
        if payload_len < INBAND_STREAM_ID_LEN {
            return Err(CtlError::InvalidFrame(format!(
                "inband frame body ({payload_len} B) shorter than 4-byte stream_id"
            )));
        }
        Ok(FrameHeaderKind::Inband { payload_len })
    } else {
        Ok(FrameHeaderKind::Json { payload_len })
    }
}

fn parse_inband_body_len(header_word: u32, max_frame_bytes: usize) -> Result<usize, CtlError> {
    match parse_wire_header(header_word, max_frame_bytes)? {
        FrameHeaderKind::Inband { payload_len } => Ok(payload_len),
        FrameHeaderKind::Json { .. } => Err(CtlError::InvalidFrame(
            "expected inband MSB frame (bit 31 = 1), received JSON control frame".into(),
        )),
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
    let header_word = INBAND_FRAME_BIT | (body_len as u32);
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
    let payload_len = parse_inband_body_len(header_word, max_frame_bytes)?;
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
    crate::codec::read_exact_frame(reader, &mut header, "inband frame header", true)?;
    let payload_len = parse_inband_body_len(u32::from_be_bytes(header), max_frame_bytes)?;
    let mut stream_id_buf = [0u8; INBAND_STREAM_ID_LEN];
    crate::codec::read_exact_frame(reader, &mut stream_id_buf, "inband stream_id", false)?;
    let mut payload = vec![0u8; payload_len - INBAND_STREAM_ID_LEN];
    if !payload.is_empty() {
        crate::codec::read_exact_frame(reader, &mut payload, "inband payload", false)?;
    }
    Ok(InbandFrame {
        stream_id: u32::from_be_bytes(stream_id_buf),
        payload,
    })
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

fn fstat_fd(fd: RawFd) -> Result<libc::stat, CtlError> {
    // SAFETY: `libc::stat` is a plain C POD struct where all-zero initialization is valid.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `st` is writable for the duration of `fstat`.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(CtlError::io("fstat", std::io::Error::last_os_error()));
    }
    Ok(st)
}

fn verify_fd_kind_stat(fd: RawFd, expected: StreamFdKind) -> Result<libc::stat, CtlError> {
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
            if st.st_nlink != 0 {
                return Err(CtlError::InvalidFrame(format!(
                    "shm FD must be unlinked (st_nlink == 0), got {}",
                    st.st_nlink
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
            if perm != 0o600 {
                return Err(CtlError::InvalidFrame(format!(
                    "shm FD mode must be 0600, got {perm:#o}"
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
            // SAFETY: `F_GETFL` takes no variadic argument.
            let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if fl < 0 {
                return Err(CtlError::io(
                    "fcntl(F_GETFL)",
                    std::io::Error::last_os_error(),
                ));
            }
            if (fl & libc::O_ACCMODE) != libc::O_RDONLY {
                return Err(CtlError::InvalidFrame(
                    "blob stream FD must be opened O_RDONLY".into(),
                ));
            }
        }
    }
    Ok(st)
}

/// Verifies via `fstat(2)` (and `F_GETFL` for `Blob`) that `fd` matches `expected`.
///
/// Fails closed with [`ErrorCode::InvalidFrame`] on type mismatch, linked/non-`0600` `Shm`,
/// or non-`O_RDONLY` `Blob`.
pub fn verify_fd_kind(fd: RawFd, expected: StreamFdKind) -> Result<(), CtlError> {
    verify_fd_kind_stat(fd, expected).map(|_| ())
}

fn apply_nosigpipe_best_effort(fd: RawFd) -> Result<(), CtlError> {
    if let Err(err) = set_nosigpipe(fd) {
        // Darwin returns EINVAL/ENOTCONN on `setsockopt(SO_NOSIGPIPE)` when the peer has already
        // closed its end of an `AF_UNIX` stream.
        let ignorable = matches!(
            &err,
            CtlError::Io { source, .. }
                if matches!(source.raw_os_error(), Some(libc::EINVAL | libc::ENOTCONN))
        );
        if !ignorable {
            return Err(err);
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
    #[cfg(target_os = "macos")]
    apply_nosigpipe_best_effort(sock_fd)?;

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
    let Some(cmsg_nn) = NonNull::new(unsafe { libc::CMSG_FIRSTHDR(&msg) }) else {
        return Err(CtlError::stream(
            ErrorCode::InternalError,
            "CMSG_FIRSTHDR returned null while building SCM_RIGHTS message",
        ));
    };
    let cmsg = cmsg_nn.as_ptr();
    let raw_fd = fd.as_raw_fd();
    // SAFETY: `cmsg` is non-null and points within `cmsg_buf` with room for one `RawFd`.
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

    let received_bytes = loop {
        msg.msg_controllen = cmsg_space as _;
        msg.msg_flags = 0;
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
        NonNull::new(unsafe { libc::CMSG_FIRSTHDR(&msg) })
    } else {
        None
    };
    while let Some(cmsg_nn) = cmsg {
        let cmsg_ptr = cmsg_nn.as_ptr();
        let cmsg_addr = cmsg_ptr as usize;
        if cmsg_addr < ctrl_start
            || cmsg_addr.saturating_add(size_of::<libc::cmsghdr>()) > ctrl_end
        {
            break;
        }
        // SAFETY: `cmsg_nn` is non-null and bounds-checked inside `[ctrl_start, ctrl_end)`.
        let hdr = unsafe { ptr::read_unaligned(cmsg_ptr) };
        let (level, ty, raw_len) = (hdr.cmsg_level, hdr.cmsg_type, hdr.cmsg_len as usize);
        if raw_len < size_of::<libc::cmsghdr>() {
            break;
        }
        let bounded_len = raw_len.min(ctrl_end.saturating_sub(cmsg_addr));
        if level == libc::SOL_SOCKET && ty == libc::SCM_RIGHTS && bounded_len > cmsg_hdr_len {
            // SAFETY: `CMSG_DATA` returns a pointer to the payload bytes within `cmsg_buf`.
            let data_ptr = unsafe { libc::CMSG_DATA(cmsg_ptr) };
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
        let next = NonNull::new(unsafe { libc::CMSG_NXTHDR(&msg, cmsg_ptr) });
        if let Some(next_nn) = next
            && (next_nn.as_ptr() as usize) <= cmsg_addr
        {
            break;
        }
        cmsg = next;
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
    if expected_kind == StreamFdKind::Socket {
        apply_nosigpipe_best_effort(fd.as_raw_fd())?;
    }
    Ok((received_bytes, fd))
}

/// Drains and immediately closes the trailing 4-byte `u32 BE` `stream_id` tag and `SCM_RIGHTS`
/// file descriptor paired with an ignored or unsupported `stream.open` handoff so subsequent
/// length-prefixed control frames remain synchronized.
///
/// Delegates to [`recv_stream_fd`] (preserving `FD_CLOEXEC`, `MSG_CTRUNC`, `!= 1` FD, and
/// `fstat(2)` verification with zero FD leaks) and fails closed if the received tag is not an
/// exact 4-byte `u32 BE` `stream_id`. Callers must treat `Err(CtlError::InvalidFrame(_))` as
/// connection-fatal and never resume frame reads after a desynced drain.
pub fn drain_stream_fd(sock_fd: RawFd, expected_kind: StreamFdKind) -> Result<u32, CtlError> {
    let mut tag = [0u8; INBAND_STREAM_ID_LEN];
    let (n, fd) = recv_stream_fd(sock_fd, &mut tag, expected_kind)?;
    drop(fd);
    if n != INBAND_STREAM_ID_LEN {
        return Err(CtlError::InvalidFrame(format!(
            "expected {INBAND_STREAM_ID_LEN}-byte stream_id tag while draining SCM_RIGHTS FD, got {n} B"
        )));
    }
    Ok(u32::from_be_bytes(tag))
}

/// 16-byte aligned (page-aligned at offset `0`) `shm` seqlock header placed at the start of every
/// shared-memory stream mapping (`v2-master.md` §7.1 #7, §8).
///
/// Fields are private so safe callers holding a read-only (`PROT_READ`) [`ShmRegion`] cannot
/// perform atomic writes through interior mutability.
#[repr(C, align(16))]
#[derive(Debug)]
pub struct ShmSeqlockHeader {
    seq: AtomicU64,
    payload_len: AtomicU32,
    flags: AtomicU32,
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
    /// Creates an unlinked `0600` backing file inside pinned `0700` `shm_dir`, maps it
    /// read-write, initializes the 16-byte [`ShmSeqlockHeader`], and returns `(region, fd)` so the
    /// caller can transfer `fd` over `SCM_RIGHTS` and drop it once sent.
    pub fn create_unlinked(
        shm_dir: &Path,
        payload_capacity: usize,
    ) -> Result<(Self, OwnedFd), CtlError> {
        let dir_fd = open_verified_shm_dir(shm_dir)?;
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

        let owned_fd = open_and_unlink_shm_file(&dir_fd, shm_dir)?;

        loop {
            // SAFETY: `owned_fd` is a newly created unlinked regular file owned by this process.
            if unsafe { libc::fchmod(owned_fd.as_raw_fd(), 0o600) } == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(CtlError::io("fchmod(0600) shm", err));
        }
        loop {
            // SAFETY: `owned_fd` is open `O_RDWR` and `total_len <= MAX_SHM_BYTES`.
            if unsafe { libc::ftruncate(owned_fd.as_raw_fd(), total_len as libc::off_t) } == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(CtlError::io("ftruncate shm", err));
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
        let st = verify_fd_kind_stat(fd.as_raw_fd(), StreamFdKind::Shm)?;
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

    /// Reads the current seqlock sequence counter with `Acquire` ordering.
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.header().seq.load(Ordering::Acquire)
    }

    fn header(&self) -> &ShmSeqlockHeader {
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
        self.write_slot_vectored(&[payload], flags)
    }

    /// Publishes concatenated `chunks` and `flags` directly into the shared slot using the
    /// seqlock protocol without intermediate heap allocation (e.g. `&[&owor_header, rgba]`).
    ///
    /// Validates writability and total length before touching the seqlock sequence counter,
    /// returning the new quiescent even sequence number.
    pub fn write_slot_vectored(&self, chunks: &[&[u8]], flags: u32) -> Result<u64, CtlError> {
        if !self.writable {
            return Err(CtlError::stream(
                ErrorCode::Forbidden,
                "cannot write to a read-only shm mapping",
            ));
        }
        let capacity = self.capacity();
        let mut total_len: usize = 0;
        for chunk in chunks {
            total_len = total_len
                .checked_add(chunk.len())
                .ok_or(CtlError::FrameTooLarge {
                    len: usize::MAX,
                    max: capacity,
                })?;
        }
        if total_len > capacity {
            return Err(CtlError::FrameTooLarge {
                len: total_len,
                max: capacity,
            });
        }

        let _guard = self.write_lock.lock().map_err(|_| CtlError::LockPoisoned)?;
        let header = self.header();
        let odd = header.seq.load(Ordering::Relaxed).wrapping_add(1) | 1;
        header.seq.store(odd, Ordering::Relaxed);
        fence(Ordering::Release);

        // Compile-time assert guarantees `capacity < MAX_SHM_BYTES <= u32::MAX`.
        header.payload_len.store(total_len as u32, Ordering::Relaxed);
        header.flags.store(flags, Ordering::Relaxed);
        let dst = self.payload_atoms();
        let mut offset = 0usize;
        for chunk in chunks {
            for (slot, &byte) in dst[offset..].iter().zip(chunk.iter()) {
                slot.store(byte, Ordering::Relaxed);
            }
            offset += chunk.len();
        }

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
                out.clear();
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
        out.clear();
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

fn open_verified_shm_dir(shm_dir: &Path) -> Result<OwnedFd, CtlError> {
    let c_dir = CString::new(shm_dir.as_os_str().as_bytes()).map_err(|_| CtlError::InvalidPath {
        path: shm_dir.display().to_string(),
        reason: "shm directory path contains NUL byte".into(),
    })?;
    // SAFETY: `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` pins the directory atomically against symlinks.
    let raw_fd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP)
            || (err.raw_os_error() == Some(libc::ENOTDIR)
                && std::fs::symlink_metadata(shm_dir)
                    .is_ok_and(|meta| meta.file_type().is_symlink()))
        {
            return Err(CtlError::SymlinkRefused(shm_dir.to_path_buf()));
        }
        if err.raw_os_error() == Some(libc::ENOTDIR) {
            return Err(CtlError::InvalidPath {
                path: shm_dir.display().to_string(),
                reason: "shm parent is not a directory".into(),
            });
        }
        return Err(CtlError::io(
            format!("open shm dir {}", shm_dir.display()),
            err,
        ));
    }
    // SAFETY: `raw_fd` is a newly opened directory descriptor owned by this call.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let st = fstat_fd(dir_fd.as_raw_fd())?;
    // SAFETY: `geteuid()` is thread-safe and infallible.
    let expected_uid = unsafe { libc::geteuid() };
    let mode = u32::from(st.st_mode) & 0o7777;
    if st.st_uid != expected_uid {
        return Err(CtlError::InsecurePermissions {
            path: shm_dir.to_path_buf(),
            mode,
            uid: st.st_uid,
            expected_uid,
            reason: "shm directory is not owned by the current effective user".into(),
        });
    }
    if (mode & 0o077) != 0 {
        return Err(CtlError::InsecurePermissions {
            path: shm_dir.to_path_buf(),
            mode,
            uid: st.st_uid,
            expected_uid,
            reason: "shm directory exposes group or world permission bits (must be 0700)".into(),
        });
    }
    Ok(dir_fd)
}

fn open_and_unlink_shm_file(dir_fd: &OwnedFd, shm_dir: &Path) -> Result<OwnedFd, CtlError> {
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = SHM_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!(".owo-shm-{pid}-{seq}.tmp");
        let c_name = CString::new(name.as_str()).map_err(|_| CtlError::InvalidPath {
            path: name.clone(),
            reason: "shm filename contains NUL byte".into(),
        })?;
        let raw_fd = loop {
            // SAFETY: `dir_fd` is a pinned `O_DIRECTORY | O_NOFOLLOW` descriptor; variadic mode uses `c_uint`.
            let fd = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_name.as_ptr(),
                    libc::O_RDWR
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd >= 0 {
                break fd;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if err.raw_os_error() == Some(libc::EEXIST) {
                break -1;
            }
            return Err(CtlError::io(
                format!("openat shm {}/{name}", shm_dir.display()),
                err,
            ));
        };
        if raw_fd < 0 {
            continue;
        }
        // SAFETY: `raw_fd` is a newly opened descriptor owned exclusively by this call.
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        // Immediately unlink via `dir_fd` so zero backing path lingers on disk (`v2-master.md` §7.1 #7).
        // SAFETY: `c_name` is the exact entry just created under `dir_fd` with `O_CREAT | O_EXCL`.
        if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) } != 0 {
            return Err(CtlError::io(
                format!("unlinkat shm {}/{name}", shm_dir.display()),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::fd::AsFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    use crate::owor::{decode_owor_rgba8_frame, encode_owor_header};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct TempShmDir(PathBuf);

    impl TempShmDir {
        fn create(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
            let seq = SHM_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let base = crate::transport::darwin_user_temp_dir().unwrap_or_else(std::env::temp_dir);
            let path = base.join(format!("owo-ctl-stream-{tag}-{}-{seq}", std::process::id()));
            fs::create_dir_all(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
            Ok(Self(path))
        }
    }

    impl Drop for TempShmDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn write_slot_vectored_round_trips_owor_chunks_empty_chunks_and_bounds() -> TestResult {
        let dir = TempShmDir::create("vec")?;
        let rgba: Vec<u8> = (0u8..48).collect();
        let hdr = encode_owor_header(4, 3, 1_700_000_042, rgba.len())?;
        let exact_cap = hdr.len() + rgba.len();

        let (writer, fd) = ShmRegion::create_unlinked(&dir.0, exact_cap)?;
        let reader = ShmRegion::map_from_fd(&fd, false)?;

        // Zero-copy vectored [header, rgba] write at exact capacity
        let seq = writer.write_slot_vectored(&[&hdr, &rgba], 0x1234)?;
        assert_eq!(seq, 2);

        let mut buf = Vec::new();
        let (read_seq, flags) = reader.read_slot(&mut buf, 16)?;
        assert_eq!(read_seq, 2);
        assert_eq!(flags, 0x1234);
        let decoded = decode_owor_rgba8_frame(&buf)?;
        assert_eq!(decoded.width, 4);
        assert_eq!(decoded.height, 3);
        assert_eq!(decoded.timestamp_ms, 1_700_000_042);
        assert_eq!(decoded.rgba, rgba.as_slice());

        // Mixed empty and non-empty chunks
        let seq2 = writer.write_slot_vectored(&[b"", b"ab", b"", b"cde", b""], 7)?;
        assert_eq!(seq2, 4);
        let (read_seq2, flags2) = reader.read_slot(&mut buf, 16)?;
        assert_eq!(read_seq2, 4);
        assert_eq!(flags2, 7);
        assert_eq!(buf, b"abcde");

        // Zero-chunk write yields empty payload
        let seq3 = writer.write_slot_vectored(&[], 9)?;
        assert_eq!(seq3, 6);
        let (read_seq3, flags3) = reader.read_slot(&mut buf, 16)?;
        assert_eq!(read_seq3, 6);
        assert_eq!(flags3, 9);
        assert!(buf.is_empty());

        // Over-capacity vectored write fails before touching seqlock seq
        let oversize = writer.write_slot_vectored(&[&hdr, &rgba, &[0xFF]], 0);
        assert!(matches!(oversize, Err(CtlError::FrameTooLarge { .. })));
        assert_eq!(writer.seq(), 6);

        // Read-only mapping rejects vectored writes
        let ro_err = reader.write_slot_vectored(&[b"hi"], 0);
        assert!(matches!(
            ro_err,
            Err(CtlError::Stream {
                code: ErrorCode::Forbidden,
                ..
            })
        ));
        assert_eq!(writer.seq(), 6);
        Ok(())
    }

    #[test]
    fn write_slot_vectored_concurrent_writers_never_tear_readers() -> TestResult {
        struct StopGuard(Arc<AtomicBool>);
        impl Drop for StopGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let dir = TempShmDir::create("vec-conc")?;
        let (writer, fd) = ShmRegion::create_unlinked(&dir.0, 28 + 1024)?;
        let writer = Arc::new(writer);
        let reader = ShmRegion::map_from_fd(&fd, false)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_guard = StopGuard(Arc::clone(&stop));

        let stop_r = Arc::clone(&stop);
        let reader_thread = thread::spawn(move || -> Result<ShmRegion, String> {
            let mut scratch = Vec::new();
            while !stop_r.load(Ordering::Acquire) {
                match reader.read_slot(&mut scratch, 64) {
                    Ok((0, _)) | Err(CtlError::Timeout(_)) => {}
                    Ok((seq, _)) => {
                        let frame = decode_owor_rgba8_frame(&scratch)
                            .map_err(|e| format!("corrupt OWOR frame at seq {seq}: {e}"))?;
                        let Some(&first) = frame.rgba.first() else {
                            return Err("empty rgba".into());
                        };
                        if frame.rgba.iter().any(|&b| b != first) {
                            return Err("torn vectored SHM payload observed".into());
                        }
                    }
                    Err(err) => return Err(format!("unexpected read_slot error: {err}")),
                }
            }
            Ok(reader)
        });

        let mut handles = Vec::new();
        for tid in 0u8..4 {
            let w = Arc::clone(&writer);
            handles.push(thread::spawn(move || -> Result<(), CtlError> {
                let fill = 0x20u8.wrapping_add(tid.wrapping_mul(0x31));
                let rgba = vec![fill; 16 * 16 * 4];
                let hdr = encode_owor_header(16, 16, u64::from(tid), rgba.len())?;
                for _ in 0..80 {
                    let seq = w.write_slot_vectored(&[&hdr, &rgba], 0)?;
                    assert_eq!(seq & 1, 0);
                }
                Ok(())
            }));
        }

        for h in handles {
            let res = h.join().map_err(|_| "writer thread panicked")?;
            res?;
        }
        drop(stop_guard);
        let reader = reader_thread
            .join()
            .map_err(|_| "reader thread panicked")?
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        assert_eq!(writer.seq(), 4 * 80 * 2);

        // Final quiescent read ensures at least one complete vectored frame is always verified.
        let mut final_buf = Vec::new();
        let (final_seq, _) = reader.read_slot(&mut final_buf, 16)?;
        assert_eq!(final_seq, 4 * 80 * 2);
        let final_frame = decode_owor_rgba8_frame(&final_buf)?;
        assert_eq!((final_frame.width, final_frame.height), (16, 16));
        let first = *final_frame.rgba.first().ok_or("empty final rgba")?;
        assert!(final_frame.rgba.iter().all(|&b| b == first));
        Ok(())
    }

    #[test]
    fn drain_stream_fd_keeps_framing_synced_and_closes_fd() -> TestResult {
        let dir = TempShmDir::create("drain")?;
        let (mut tx, mut rx) = UnixStream::pair()?;

        // 1. Drain a Shm FD with a 4-byte stream_id tag, then verify subsequent frame stays synced
        let (_region, shm_fd) = ShmRegion::create_unlinked(&dir.0, 256)?;
        let sid: u32 = 42;
        send_stream_fd(tx.as_raw_fd(), &sid.to_be_bytes(), shm_fd.as_fd())?;
        drop(shm_fd);
        tx.write_all(b"NEXT")?;
        tx.flush()?;

        let drained_sid = drain_stream_fd(rx.as_raw_fd(), StreamFdKind::Shm)?;
        assert_eq!(drained_sid, 42);
        let mut next = [0u8; 4];
        rx.read_exact(&mut next)?;
        assert_eq!(&next, b"NEXT");

        // 2. Drain a Socket FD and confirm the peer end sees immediate EOF (zero FD leak)
        let (sock_a, mut sock_b) = UnixStream::pair()?;
        send_stream_fd(tx.as_raw_fd(), &7u32.to_be_bytes(), sock_a.as_fd())?;
        drop(sock_a);
        assert_eq!(drain_stream_fd(rx.as_raw_fd(), StreamFdKind::Socket)?, 7);
        let mut probe = [0u8; 1];
        assert_eq!(sock_b.read(&mut probe)?, 0);

        // 2b. Drain a read-only Blob FD and confirm framing stays synced
        let blob_path = dir.0.join("blob.bin");
        fs::write(&blob_path, b"blob-payload")?;
        let blob_file = fs::File::open(&blob_path)?;
        send_stream_fd(tx.as_raw_fd(), &11u32.to_be_bytes(), blob_file.as_fd())?;
        drop(blob_file);
        tx.write_all(b"OKAY")?;
        tx.flush()?;
        assert_eq!(drain_stream_fd(rx.as_raw_fd(), StreamFdKind::Blob)?, 11);
        rx.read_exact(&mut next)?;
        assert_eq!(&next, b"OKAY");

        // 3. Kind mismatch fails closed and closes received FD
        let (sock_c, mut sock_d) = UnixStream::pair()?;
        send_stream_fd(tx.as_raw_fd(), &9u32.to_be_bytes(), sock_c.as_fd())?;
        drop(sock_c);
        assert!(matches!(
            drain_stream_fd(rx.as_raw_fd(), StreamFdKind::Shm),
            Err(CtlError::InvalidFrame(_))
        ));
        assert_eq!(sock_d.read(&mut probe)?, 0);

        // 4. Short tag (< 4 bytes) fails closed and closes received FD
        let (sock_e, mut sock_f) = UnixStream::pair()?;
        send_stream_fd(tx.as_raw_fd(), &[0x00, 0x01], sock_e.as_fd())?;
        drop(sock_e);
        assert!(matches!(
            drain_stream_fd(rx.as_raw_fd(), StreamFdKind::Socket),
            Err(CtlError::InvalidFrame(_))
        ));
        assert_eq!(sock_f.read(&mut probe)?, 0);
        Ok(())
    }
}
