//! Integration tests for `owo-ctl` v2 `ErrorCode`, `serde_json` `raw_value`, and `stream.rs`
//! (Darwin `SCM_RIGHTS` FD passing, MSB `inband` framing, and 16-byte `shm` seqlock).
//!
//! Adheres strictly to `RULE-025`: zero `unwrap()`, `expect()`, or `panic!()`.

use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::mem::{align_of, size_of};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use owo_ctl::stream::{
    CBOR_RESERVED_BIT, FRAME_LEN_MASK, FrameHeaderKind, INBAND_FRAME_BIT, INBAND_HEADER_LEN,
    INBAND_STREAM_ID_LEN, InbandFrame, MAX_OPEN_STREAMS_PER_PEER, MAX_RECV_CMSG_FDS,
    SHM_HEADER_BYTES, ShmRegion, ShmSeqlockHeader, StreamFdKind, StreamTransport,
    decode_inband_frame, encode_inband_frame, is_fd_cloexec, parse_wire_header, read_inband_frame,
    recv_stream_fd, send_stream_fd, verify_fd_kind, write_inband_frame,
};
use owo_ctl::{CtlError, ErrorCode, MAX_FRAME_BYTES};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempTestDir {
    path: PathBuf,
}

fn is_forbidden_temp_path(path: &Path) -> bool {
    path.starts_with(Path::new("/tmp")) || path.starts_with(Path::new("/private/tmp"))
}

impl TempTestDir {
    fn create(prefix: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let base = std::env::var_os("OWO_TEST_TMPDIR")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(owo_ctl::darwin_user_temp_dir)
            .or_else(|| {
                std::env::var_os("TMPDIR")
                    .map(PathBuf::from)
                    .filter(|p| !p.as_os_str().is_empty())
            })
            .ok_or("no private temp base directory available")?;
        if base
            .components()
            .any(|comp| matches!(comp, Component::ParentDir))
        {
            return Err("refusing temp base with '..'".into());
        }
        fs::create_dir_all(&base)?;
        if is_forbidden_temp_path(&fs::canonicalize(&base)?) {
            return Err("refusing shared temp directory".into());
        }
        let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn make_pipe() -> Result<(OwnedFd, OwnedFd), Box<dyn std::error::Error>> {
    let mut fds = [-1 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe(2)`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: `pipe(2)` succeeded and returned two valid distinct file descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: `fds[1]` is the write end returned by `pipe(2)`.
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

fn send_raw_fds(
    sock_fd: RawFd,
    payload: &[u8],
    fds: &[RawFd],
) -> Result<usize, Box<dyn std::error::Error>> {
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr() as *mut libc::c_void,
        iov_len: payload.len(),
    };
    let fd_bytes = std::mem::size_of_val(fds);
    // SAFETY: `CMSG_SPACE` is a pure size calculation macro.
    let cmsg_space = unsafe { libc::CMSG_SPACE(fd_bytes as libc::c_uint) } as usize;
    let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(size_of::<u64>())];

    // SAFETY: `msghdr` is a C POD struct where all-zero initialization is valid.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
    msg.msg_controllen = cmsg_space as _;

    // SAFETY: `msg_control` is valid, 8-byte aligned, and sized via `CMSG_SPACE`.
    let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
    if cmsg.is_null() {
        return Err("CMSG_FIRSTHDR returned null".into());
    }
    // SAFETY: `cmsg` points into `cmsg_buf` with enough room for `fd_bytes`.
    unsafe {
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes as libc::c_uint) as _;
        let data_ptr = libc::CMSG_DATA(cmsg);
        ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), data_ptr, fd_bytes);
    }

    // SAFETY: `msg` and its referenced buffers remain live for the duration of `sendmsg`.
    let rc = unsafe { libc::sendmsg(sock_fd, &msg, 0) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(rc as usize)
}

fn assert_pipe_eof(read_fd: OwnedFd) -> TestResult {
    let mut file = File::from(read_fd);
    let mut byte = [0u8; 1];
    let n = file.read(&mut byte)?;
    if n != 0 {
        return Err(format!("expected EOF on pipe read end, got {n} bytes").into());
    }
    Ok(())
}

#[test]
fn serde_json_raw_value_feature_is_enabled() -> TestResult {
    let raw = serde_json::value::RawValue::from_string(r#"{"k":"v","n":1}"#.to_owned())?;
    let serialized = serde_json::to_string(&raw)?;
    if serialized != r#"{"k":"v","n":1}"# {
        return Err(format!("unexpected RawValue output: {serialized}").into());
    }
    Ok(())
}

#[test]
fn error_code_v2_serialization_and_ctl_error_mapping() -> TestResult {
    let cases = [
        (ErrorCode::CycleDetected, "CYCLE_DETECTED"),
        (ErrorCode::Cancelled, "CANCELLED"),
        (ErrorCode::Forbidden, "FORBIDDEN"),
        (ErrorCode::UnsupportedTransport, "UNSUPPORTED_TRANSPORT"),
    ];
    for (code, wire) in cases {
        if code.as_str() != wire || code.to_string() != wire {
            return Err(format!("mismatch for {code:?}: expected {wire}").into());
        }
        let encoded = serde_json::to_string(&code)?;
        let expected_json = format!(r#""{wire}""#);
        if encoded != expected_json {
            return Err(format!("expected {expected_json}, got {encoded}").into());
        }
        let decoded: ErrorCode = serde_json::from_str(&encoded)?;
        if decoded != code {
            return Err(format!("round-trip mismatch: {decoded:?} != {code:?}").into());
        }
    }

    let cycle = CtlError::CycleDetected("a -> b -> a".into());
    if cycle.error_code() != ErrorCode::CycleDetected {
        return Err("CycleDetected error_code mismatch".into());
    }
    let cycle_obj = cycle.to_error_object();
    if cycle_obj.code != ErrorCode::CycleDetected || cycle_obj.retryable {
        return Err(format!("unexpected cycle ErrorObject: {cycle_obj:?}").into());
    }
    if !cycle.to_string().contains("CYCLE_DETECTED") {
        return Err(format!("unexpected Display: {cycle}").into());
    }

    let stream_err = CtlError::stream(
        ErrorCode::UnsupportedTransport,
        "unix_path is dropped in v2",
    );
    if stream_err.error_code() != ErrorCode::UnsupportedTransport {
        return Err("Stream error_code mismatch".into());
    }
    let stream_obj = stream_err.to_error_object();
    if stream_obj.code != ErrorCode::UnsupportedTransport || stream_obj.retryable {
        return Err(format!("unexpected stream ErrorObject: {stream_obj:?}").into());
    }
    if !stream_err.to_string().contains("UNSUPPORTED_TRANSPORT") {
        return Err(format!("unexpected Display: {stream_err}").into());
    }
    Ok(())
}

#[test]
fn stream_transport_accepts_fd_shm_inband_and_rejects_legacy_paths() -> TestResult {
    assert_eq!(MAX_OPEN_STREAMS_PER_PEER, 32);

    for (raw, expected) in [
        ("fd", StreamTransport::Fd),
        ("shm", StreamTransport::Shm),
        ("inband", StreamTransport::Inband),
    ] {
        let parsed = StreamTransport::parse(raw)?;
        if parsed != expected || parsed.as_str() != raw {
            return Err(format!("unexpected transport parse for {raw}: {parsed:?}").into());
        }
        let json = serde_json::to_string(&parsed)?;
        let round_trip: StreamTransport = serde_json::from_str(&json)?;
        if round_trip != expected {
            return Err(format!("transport serde mismatch for {raw}").into());
        }
    }

    for rejected in [
        "unix_path",
        "direct_socket_path",
        "shm_ring",
        "mach_port",
        "",
        "FD",
    ] {
        match StreamTransport::parse(rejected) {
            Err(err) if err.error_code() == ErrorCode::UnsupportedTransport => {}
            other => {
                return Err(format!(
                    "expected UnsupportedTransport for '{rejected}', got {other:?}"
                )
                .into());
            }
        }
        if serde_json::from_str::<StreamTransport>(&format!(r#""{rejected}""#)).is_ok() {
            return Err(format!("serde must reject legacy/unknown transport '{rejected}'").into());
        }
    }
    Ok(())
}

#[test]
fn scm_rights_round_trip_socket_sets_cloexec_and_transfers_data() -> TestResult {
    let (ctl_tx, ctl_rx) = UnixStream::pair()?;
    let (mut data_a, data_b) = UnixStream::pair()?;

    let sent = send_stream_fd(ctl_tx.as_raw_fd(), b"S", data_b.as_fd())?;
    if sent != 1 {
        return Err(format!("expected 1 byte sent, got {sent}").into());
    }
    // Drop sender's copy immediately after `>= 1` B sent (`v2-master.md` §7.1 #2).
    drop(data_b);

    let mut marker = [0u8; 4];
    let (n, rx_fd) = recv_stream_fd(ctl_rx.as_raw_fd(), &mut marker, StreamFdKind::Socket)?;
    if n != 1 || marker[0] != b'S' {
        return Err(format!("unexpected marker: n={n}, buf={:?}", &marker[..n]).into());
    }
    if !is_fd_cloexec(rx_fd.as_raw_fd())? {
        return Err("received SCM_RIGHTS FD missing FD_CLOEXEC".into());
    }
    verify_fd_kind(rx_fd.as_raw_fd(), StreamFdKind::Socket)?;

    let mut peer_stream = UnixStream::from(rx_fd);
    data_a.write_all(b"ping-vt100")?;
    let mut got = [0u8; 10];
    peer_stream.read_exact(&mut got)?;
    if &got != b"ping-vt100" {
        return Err(format!("unexpected socketpair payload: {got:?}").into());
    }
    Ok(())
}

#[test]
fn scm_rights_blob_and_fstat_kind_mismatch_fail_closed() -> TestResult {
    let tmp = TempTestDir::create("stream-blob")?;
    let blob_path = tmp.path().join("drop.bin");
    fs::write(&blob_path, b"owo-blob-data")?;
    fs::set_permissions(&blob_path, fs::Permissions::from_mode(0o644))?;

    let (ctl_tx, ctl_rx) = UnixStream::pair()?;

    // 1. Valid Blob FD (`O_RDONLY`, 0644 regular file) succeeds and sets FD_CLOEXEC.
    let blob_file = File::open(&blob_path)?;
    send_stream_fd(ctl_tx.as_raw_fd(), b"B", blob_file.as_fd())?;
    drop(blob_file);
    let mut marker = [0u8; 4];
    let (n, rx_blob) = recv_stream_fd(ctl_rx.as_raw_fd(), &mut marker, StreamFdKind::Blob)?;
    if n != 1 || marker[0] != b'B' || !is_fd_cloexec(rx_blob.as_raw_fd())? {
        return Err("blob SCM_RIGHTS handoff failed".into());
    }
    let mut content = String::new();
    File::from(rx_blob).read_to_string(&mut content)?;
    if content != "owo-blob-data" {
        return Err(format!("unexpected blob content: {content}").into());
    }

    // 2. Same 0644 file MUST fail closed when received as `StreamFdKind::Shm` (must be 0600).
    let blob_file2 = File::open(&blob_path)?;
    send_stream_fd(ctl_tx.as_raw_fd(), b"M", blob_file2.as_fd())?;
    drop(blob_file2);
    match recv_stream_fd(ctl_rx.as_raw_fd(), &mut marker, StreamFdKind::Shm) {
        Err(err) if err.error_code() == ErrorCode::InvalidFrame => {}
        other => return Err(format!("expected InvalidFrame for 0644 shm FD, got {other:?}").into()),
    }

    // 3. Socket FD received as `StreamFdKind::Blob` MUST fail closed via `fstat`.
    let (_sock_a, sock_b) = UnixStream::pair()?;
    send_stream_fd(ctl_tx.as_raw_fd(), b"X", sock_b.as_fd())?;
    drop(sock_b);
    match recv_stream_fd(ctl_rx.as_raw_fd(), &mut marker, StreamFdKind::Blob) {
        Err(err) if err.error_code() == ErrorCode::InvalidFrame => {}
        other => {
            return Err(format!(
                "expected InvalidFrame for socket-as-blob mismatch, got {other:?}"
            )
            .into());
        }
    }

    // 4. Empty payload / empty recv buffer fail closed.
    let (_s1, s2) = UnixStream::pair()?;
    match send_stream_fd(ctl_tx.as_raw_fd(), &[], s2.as_fd()) {
        Err(err) if err.error_code() == ErrorCode::InvalidFrame => {}
        other => return Err(format!("expected InvalidFrame on empty payload, got {other:?}").into()),
    }
    let mut empty = [];
    match recv_stream_fd(ctl_rx.as_raw_fd(), &mut empty, StreamFdKind::Socket) {
        Err(err) if err.error_code() == ErrorCode::InvalidFrame => {}
        other => return Err(format!("expected InvalidFrame on empty recv buf, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn scm_rights_rejects_zero_fds_and_more_than_one_fd_without_leaking() -> TestResult {
    let (mut ctl_tx, ctl_rx) = UnixStream::pair()?;
    let mut marker = [0u8; 4];

    // 1. Zero FDs attached -> fail closed (`InvalidFrame`).
    ctl_tx.write_all(b"Z")?;
    match recv_stream_fd(ctl_rx.as_raw_fd(), &mut marker, StreamFdKind::Socket) {
        Err(err) if err.error_code() == ErrorCode::InvalidFrame => {}
        other => return Err(format!("expected InvalidFrame for 0 FDs, got {other:?}").into()),
    }

    // 2. Two FDs attached -> fail closed (`InvalidFrame`) AND close both received FDs (pipe EOF).
    let (r1, w1) = make_pipe()?;
    let (r2, w2) = make_pipe()?;
    send_raw_fds(ctl_tx.as_raw_fd(), b"2", &[w1.as_raw_fd(), w2.as_raw_fd()])?;
    drop(w1);
    drop(w2);

    match recv_stream_fd(ctl_rx.as_raw_fd(), &mut marker, StreamFdKind::Blob) {
        Err(err) if err.error_code() == ErrorCode::InvalidFrame => {}
        other => return Err(format!("expected InvalidFrame for >1 FD, got {other:?}").into()),
    }
    assert_pipe_eof(r1)?;
    assert_pipe_eof(r2)?;
    Ok(())
}

#[test]
fn scm_rights_msg_ctrunc_fails_closed_without_leaking_fds() -> TestResult {
    let (ctl_tx, ctl_rx) = UnixStream::pair()?;
    let excess = MAX_RECV_CMSG_FDS + 4;
    let mut readers = Vec::with_capacity(excess);
    let mut writers = Vec::with_capacity(excess);
    for _ in 0..excess {
        let (r, w) = make_pipe()?;
        readers.push(r);
        writers.push(w);
    }
    let raw_writers: Vec<RawFd> = writers.iter().map(AsRawFd::as_raw_fd).collect();
    send_raw_fds(ctl_tx.as_raw_fd(), b"T", &raw_writers)?;
    // Drop all sender write ends so any leaked FD in `recv_stream_fd` would prevent pipe EOF.
    drop(writers);

    let mut marker = [0u8; 4];
    match recv_stream_fd(ctl_rx.as_raw_fd(), &mut marker, StreamFdKind::Blob) {
        Err(err) if err.error_code() == ErrorCode::InvalidFrame => {
            let msg = err.to_string();
            if !msg.contains("MSG_CTRUNC") {
                return Err(format!("expected MSG_CTRUNC diagnostic, got: {msg}").into());
            }
        }
        other => {
            return Err(format!("expected InvalidFrame(MSG_CTRUNC), got {other:?}").into());
        }
    }

    // Every FD actually delivered in the truncated `cmsg` buffer (`0..MAX_RECV_CMSG_FDS`) must be
    // closed by `recv_stream_fd` so its pipe read end hits immediate EOF without leaking or
    // double-closing. (Darwin XNU's `unp_externalize` may not deliver FDs past `msg_controllen`.)
    for reader in readers.into_iter().take(MAX_RECV_CMSG_FDS) {
        assert_pipe_eof(reader)?;
    }
    Ok(())
}

#[test]
fn inband_msb_frame_round_trip_and_cbor_bit_30_reserved() -> TestResult {
    assert_eq!(INBAND_FRAME_BIT, 0x8000_0000);
    assert_eq!(CBOR_RESERVED_BIT, 0x4000_0000);
    assert_eq!(FRAME_LEN_MASK, 0x3FFF_FFFF);
    assert_eq!(INBAND_STREAM_ID_LEN, 4);
    assert_eq!(INBAND_HEADER_LEN, 8);

    // Header classification: bit 31 = 0 => Json, bit 31 = 1 => Inband.
    assert_eq!(
        parse_wire_header(42, MAX_FRAME_BYTES)?,
        FrameHeaderKind::Json { payload_len: 42 }
    );
    assert_eq!(
        parse_wire_header(INBAND_FRAME_BIT | 64, MAX_FRAME_BYTES)?,
        FrameHeaderKind::Inband { payload_len: 64 }
    );

    // Reserved bit 30 MUST fail closed whether bit 31 is 0 or 1.
    for reserved in [CBOR_RESERVED_BIT | 16, INBAND_FRAME_BIT | CBOR_RESERVED_BIT | 16] {
        match parse_wire_header(reserved, MAX_FRAME_BYTES) {
            Err(err) if err.error_code() == ErrorCode::InvalidFrame => {}
            other => {
                return Err(format!(
                    "expected InvalidFrame for reserved bit 30 ({reserved:#010x}), got {other:?}"
                )
                .into());
            }
        }
        let mut wire = Vec::new();
        wire.extend_from_slice(&reserved.to_be_bytes());
        wire.extend_from_slice(&[0u8; 16]);
        match decode_inband_frame(&wire, MAX_FRAME_BYTES) {
            Err(err) if err.error_code() == ErrorCode::InvalidFrame => {}
            other => {
                return Err(format!(
                    "decode_inband_frame must reject reserved bit 30 ({reserved:#010x}), got {other:?}"
                )
                .into());
            }
        }
    }

    // Round-trip encode/decode with binary payload.
    let payload = [0x00u8, 0x01, 0x7F, 0x80, 0xFE, 0xFF];
    let frame = encode_inband_frame(77, &payload, MAX_FRAME_BYTES)?;
    if frame[0] & 0x80 == 0 || frame[0] & 0x40 != 0 {
        return Err(format!("bad MSB header byte: {:#04x}", frame[0]).into());
    }
    let decoded = decode_inband_frame(&frame, MAX_FRAME_BYTES)?;
    if decoded != (InbandFrame { stream_id: 77, payload: payload.to_vec() }) {
        return Err(format!("decoded frame mismatch: {decoded:?}").into());
    }

    // Streaming write/read including empty-payload inband frame (4B stream_id only).
    let mut wire_buf = Cursor::new(Vec::new());
    write_inband_frame(&mut wire_buf, 1, b"chunk-1", MAX_FRAME_BYTES)?;
    write_inband_frame(&mut wire_buf, 2, &[], MAX_FRAME_BYTES)?;
    wire_buf.set_position(0);
    let f1 = read_inband_frame(&mut wire_buf, MAX_FRAME_BYTES)?;
    let f2 = read_inband_frame(&mut wire_buf, MAX_FRAME_BYTES)?;
    if f1.stream_id != 1 || f1.payload != b"chunk-1" || f2.stream_id != 2 || !f2.payload.is_empty() {
        return Err(format!("streaming read mismatch: f1={f1:?}, f2={f2:?}").into());
    }

    // Reject JSON frame passed to decode_inband_frame, short body (< 4B), and oversized frame.
    let mut json_hdr = Vec::new();
    json_hdr.extend_from_slice(&8u32.to_be_bytes());
    json_hdr.extend_from_slice(&[b' '; 8]);
    match decode_inband_frame(&json_hdr, MAX_FRAME_BYTES) {
        Err(err) if err.error_code() == ErrorCode::InvalidFrame => {}
        other => return Err(format!("expected InvalidFrame for non-inband header, got {other:?}").into()),
    }

    let mut short_body = Vec::new();
    short_body.extend_from_slice(&(INBAND_FRAME_BIT | 3).to_be_bytes());
    short_body.extend_from_slice(&[1, 2, 3]);
    match decode_inband_frame(&short_body, MAX_FRAME_BYTES) {
        Err(err) if err.error_code() == ErrorCode::InvalidFrame => {}
        other => return Err(format!("expected InvalidFrame for <4B stream_id, got {other:?}").into()),
    }

    match encode_inband_frame(1, &[0u8; 64], 32) {
        Err(err) if err.error_code() == ErrorCode::FrameTooLarge => {}
        other => return Err(format!("expected FrameTooLarge, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn shm_seqlock_header_unlinked_and_scm_rights_handoff() -> TestResult {
    assert_eq!(SHM_HEADER_BYTES, 16);
    assert_eq!(size_of::<ShmSeqlockHeader>(), 16);
    assert_eq!(align_of::<ShmSeqlockHeader>(), 16);

    let tmp = TempTestDir::create("stream-shm")?;
    let shm_dir = tmp.path().join("shm");
    fs::create_dir_all(&shm_dir)?;
    fs::set_permissions(&shm_dir, fs::Permissions::from_mode(0o700))?;

    // Reject insecure 0755 shm directory fail-closed.
    let bad_dir = tmp.path().join("bad-shm");
    fs::create_dir_all(&bad_dir)?;
    fs::set_permissions(&bad_dir, fs::Permissions::from_mode(0o755))?;
    match ShmRegion::create_unlinked(&bad_dir, 256) {
        Err(CtlError::InsecurePermissions { .. }) => {}
        other => return Err(format!("expected InsecurePermissions for 0755 dir, got {other:?}").into()),
    }

    // Create unlinked shm region and verify zero directory entries remain on disk.
    let (writer, shm_fd) = ShmRegion::create_unlinked(&shm_dir, 4096)?;
    let dir_entries = fs::read_dir(&shm_dir)?.count();
    if dir_entries != 0 {
        return Err(format!("expected unlinked shm dir to have 0 entries, found {dir_entries}").into());
    }
    if writer.capacity() != 4096 {
        return Err(format!("unexpected shm capacity: {}", writer.capacity()).into());
    }

    // Pass shm FD via SCM_RIGHTS and map read-only in consumer.
    let (ctl_tx, ctl_rx) = UnixStream::pair()?;
    send_stream_fd(ctl_tx.as_raw_fd(), b"M", shm_fd.as_fd())?;
    drop(shm_fd);

    let mut marker = [0u8; 4];
    let (_, rx_fd) = recv_stream_fd(ctl_rx.as_raw_fd(), &mut marker, StreamFdKind::Shm)?;
    if !is_fd_cloexec(rx_fd.as_raw_fd())? {
        return Err("received shm FD missing FD_CLOEXEC".into());
    }
    let reader = ShmRegion::map_from_fd(&rx_fd, false)?;
    drop(rx_fd);

    // Read-only consumer cannot write.
    match reader.write_slot(b"nope", 0) {
        Err(err) if err.error_code() == ErrorCode::Forbidden => {}
        other => return Err(format!("expected Forbidden on read-only shm write, got {other:?}").into()),
    }

    // Oversized write fails closed.
    match writer.write_slot(&vec![0u8; 4097], 0) {
        Err(err) if err.error_code() == ErrorCode::FrameTooLarge => {}
        other => return Err(format!("expected FrameTooLarge on oversized shm write, got {other:?}").into()),
    }

    // Write/read seqlock round-trip.
    let seq1 = writer.write_slot(b"rms-frame-1", 0x0001_0002)?;
    if seq1 != 2 {
        return Err(format!("expected even seq 2 after first write, got {seq1}").into());
    }
    let mut out = Vec::new();
    let (r_seq, r_flags) = reader.read_slot(&mut out, 64)?;
    if r_seq != 2 || r_flags != 0x0001_0002 || out != b"rms-frame-1" {
        return Err(format!("unexpected shm read: seq={r_seq}, flags={r_flags:#x}, out={out:?}").into());
    }
    Ok(())
}

#[test]
fn shm_seqlock_concurrent_writer_and_reader_never_tear() -> TestResult {
    let tmp = TempTestDir::create("stream-shm-race")?;
    let (writer, shm_fd) = ShmRegion::create_unlinked(tmp.path(), 512)?;
    let reader = ShmRegion::map_from_fd(&shm_fd, false)?;
    drop(shm_fd);

    let done = Arc::new(AtomicBool::new(false));
    let done_writer = Arc::clone(&done);

    let writer_handle = thread::spawn(move || -> Result<(), String> {
        let mut buf = [0u8; 512];
        for iter in 1u64..=2_000 {
            let tag = iter.to_le_bytes();
            let fill = (iter & 0xFF) as u8;
            buf[..8].copy_from_slice(&tag);
            buf[8..504].fill(fill);
            buf[504..512].copy_from_slice(&tag);
            writer
                .write_slot(&buf, iter as u32)
                .map_err(|e| e.to_string())?;
        }
        done_writer.store(true, Ordering::Release);
        Ok(())
    });

    let mut out = Vec::with_capacity(512);
    let mut last_seq = 0u64;
    let mut consistent_reads = 0u64;
    while !done.load(Ordering::Acquire) || consistent_reads == 0 {
        match reader.read_slot(&mut out, 1024) {
            Ok((seq, flags)) => {
                if seq < last_seq {
                    return Err(format!("non-monotonic seqlock seq: {seq} < {last_seq}").into());
                }
                last_seq = seq;
                if seq > 0 {
                    if out.len() != 512 {
                        return Err(format!("torn payload length: {}", out.len()).into());
                    }
                    let head = u64::from_le_bytes([
                        out[0], out[1], out[2], out[3], out[4], out[5], out[6], out[7],
                    ]);
                    let tail = u64::from_le_bytes([
                        out[504], out[505], out[506], out[507], out[508], out[509], out[510],
                        out[511],
                    ]);
                    if head != tail || head as u32 != flags {
                        return Err(format!(
                            "torn seqlock read: head={head}, tail={tail}, flags={flags}"
                        )
                        .into());
                    }
                    let expected_fill = (head & 0xFF) as u8;
                    if out[8..504].iter().any(|&b| b != expected_fill) {
                        return Err(format!("torn payload body at frame {head}").into());
                    }
                    consistent_reads += 1;
                }
            }
            Err(CtlError::Timeout(_)) => thread::sleep(Duration::from_micros(50)),
            Err(err) => return Err(err.into()),
        }
    }

    writer_handle
        .join()
        .map_err(|_| "writer thread panicked")?
        .map_err(|e| format!("writer thread failed: {e}"))?;

    // Final quiescent read must see iteration 2000 cleanly.
    let (final_seq, final_flags) = reader.read_slot(&mut out, 64)?;
    if final_seq != 4_000 || final_flags != 2_000 || out.len() != 512 {
        return Err(format!(
            "unexpected final shm state: seq={final_seq}, flags={final_flags}, len={}",
            out.len()
        )
        .into());
    }
    Ok(())
}
