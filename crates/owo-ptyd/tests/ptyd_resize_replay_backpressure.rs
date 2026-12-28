//! Regression & Tier 5 Control parity tests for issue #345:
//! 1. Decoupled `session_resize` persistence (zero synchronous `F_FULLFSYNC` on hot path,
//!    `< 1 ms` average resize RPC, immediate in-memory view reflection, fail-closed `NotFound`,
//!    and durable SQLite flush on debounce / checkpoint / clean shutdown).
//! 2. Optional `xpixel` / `ypixel` (`#[serde(default)]`) in `ptyd.session_resize` forwarded
//!    as `ws_xpixel` / `ws_ypixel` in `TIOCSWINSZ`.
//! 3. Exact replay-end boundary on `stream.open` attach via `purpose = "pty-framed.<session_id>"`
//!    (16-byte `OWOR` header + exact `replay_bytes` historical bytes + raw live bytes) while
//!    keeping `purpose = "pty.<session_id>"` 100% raw-byte backward compatible.
//! 4. Non-blocking per-viewer bounded queue with instant stalled-viewer eviction so a stalled
//!    viewer never blocks `pty_reader_loop`, `ScrollbackRing`, or healthy sibling viewers.
//! 5. Tier 5 Control parity for `ptyd.session_resize` and `stream.open` across direct Control,
//!    `owo` CLI, and `owo mcp` against live `owod` + `owo-ptyd`.

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use owo_cli::{
    mcp::McpServer,
    rpc_client::{parse_cli_arguments, RpcClient},
};
use owo_ctl::{
    connect_verified, read_frame, recv_stream_fd, write_frame, ClientIdentity, CtlClient,
    Envelope, HelloParams, PeerRole, StreamFdKind, StreamOpenResult, StreamTransport,
    FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES,
    PROTOCOL_NAME, PROTOCOL_VERSION,
};
use owo_ptyd::pty::{decode_replay_header, PTY_REPLAY_HEADER_LEN, PTY_REPLAY_HEADER_MAGIC};
use owo_ptyd::service::PTY_FRAMED_STREAM_PURPOSE_PREFIX;
use owo_ptyd::{
    LivePtySession, PtySpawnConfig, PtydConfig, PtydDaemon, PtydService, PtydStore, SERVICE_ID,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TMP_SEQ.fetch_add(1, Ordering::AcqRel);
        let path = std::env::temp_dir().join(format!("op345-{tag}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn to_map(val: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match val {
        Value::Object(m) => Ok(m),
        _ => Err("expected JSON object".into()),
    }
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut cond: F) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if cond() {
            return true;
        }
        thread::sleep(Duration::from_millis(15));
    }
    cond()
}

fn connect_ctl_client(
    sock_path: &Path,
    name: &str,
) -> Result<CtlClient<UnixStream>, Box<dyn std::error::Error>> {
    let hello = HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: PROTOCOL_VERSION,
        spec_version: None,
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            instance_id: name.to_owned(),
            version: "2.0.0".to_owned(),
            pid: std::process::id(),
            service_id: None,
        },
        capabilities: vec!["streams".to_owned()],
        features: vec![
            FEATURE_SCM_RIGHTS.to_owned(),
            FEATURE_INBAND_STREAMS.to_owned(),
            FEATURE_RPC_CANCEL.to_owned(),
        ],
        required_features: Vec::new(),
    };
    let mut last_err = None;
    for _ in 0..5 {
        let (stream, peer) = connect_verified(sock_path, Duration::from_secs(2))?;
        let mut client = CtlClient::from_stream(stream, peer);
        match client.handshake(&hello) {
            Ok(_) => return Ok(client),
            Err(err) => {
                last_err = Some(err);
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
    Err(last_err
        .map_or_else(|| "handshake failed".to_owned(), |e| e.to_string())
        .into())
}

fn open_pty_stream_with_purpose(
    client: CtlClient<UnixStream>,
    purpose: &str,
) -> Result<(UnixStream, UnixStream, StreamOpenResult), Box<dyn std::error::Error>> {
    let mut ctl_io = client.into_inner();
    let req = Envelope::Req {
        id: 11,
        method: "stream.open".into(),
        params: to_map(json!({
            "service_id": SERVICE_ID,
            "purpose": purpose,
            "transports": ["fd"],
            "fd_kind": "socket"
        }))?,
    };
    write_frame(&mut ctl_io, &req, MAX_FRAME_BYTES)?;

    let res_env = read_frame(&mut ctl_io, MAX_FRAME_BYTES)?;
    let Envelope::ResOk { result, .. } = res_env else {
        return Err(format!("expected ResOk for stream.open, got {res_env:?}").into());
    };
    let opened: StreamOpenResult = serde_json::from_value(Value::Object(result))?;
    assert_eq!(opened.transport, StreamTransport::Fd);
    assert_eq!(opened.fd_kind, Some(StreamFdKind::Socket));

    let mut tag = [0u8; 4];
    let (n, fd) = recv_stream_fd(ctl_io.as_raw_fd(), &mut tag, StreamFdKind::Socket)?;
    assert_eq!(n, 4);
    assert_eq!(u32::from_be_bytes(tag), opened.stream_id);
    Ok((ctl_io, UnixStream::from(fd), opened))
}

fn read_exact_timeout(
    stream: &mut UnixStream,
    dst: &mut [u8],
    timeout: Duration,
) -> Result<(), Box<dyn std::error::Error>> {
    stream.set_read_timeout(Some(Duration::from_millis(100)))?;
    let mut off = 0usize;
    let deadline = Instant::now() + timeout;
    while off < dst.len() {
        match stream.read(&mut dst[off..]) {
            Ok(0) => {
                return Err(format!(
                    "unexpected EOF after reading {off}/{} bytes",
                    dst.len()
                )
                .into());
            }
            Ok(n) => off += n,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "timed out reading {off}/{} bytes from PTY stream",
                        dst.len()
                    )
                    .into());
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn read_until_contains(
    stream: &mut UnixStream,
    needle: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    stream.set_read_timeout(Some(Duration::from_millis(100)))?;
    let mut collected = Vec::new();
    let mut buf = [0u8; 8192];
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                collected.extend_from_slice(&buf[..n]);
                if collected.windows(needle.len()).any(|w| w == needle) {
                    return Ok(collected);
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(err) => return Err(err.into()),
        }
    }
    Err(format!(
        "timed out waiting for '{}' in '{}'",
        String::from_utf8_lossy(needle),
        String::from_utf8_lossy(&collected)
    )
    .into())
}

fn call_ptyd(
    client: &mut CtlClient<UnixStream>,
    action: &str,
    arguments: Value,
) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String(SERVICE_ID.to_owned()));
    params.insert("action".into(), Value::String(action.to_owned()));
    params.insert("arguments".into(), arguments);
    Ok(client.call("service.call", params)?)
}

fn wait_for_scrollback_contains(
    client: &mut CtlClient<UnixStream>,
    session_id: &str,
    needle: &str,
    timeout: Duration,
) -> Result<String, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + timeout;
    let mut last = String::new();
    while Instant::now() < deadline {
        let sb = call_ptyd(
            client,
            "session_scrollback",
            json!({ "session_id": session_id, "tail_lines": 100 }),
        )?;
        last = sb
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if last.contains(needle) {
            return Ok(last);
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(format!("timed out waiting for '{needle}' in scrollback:\n{last}").into())
}

#[test]
fn session_resize_decouples_fullfsync_and_persists_on_debounce_and_shutdown() -> TestResult {
    let dir = ScratchDir::new("resize-hot")?;
    let db_path = dir.path().join("ptyd.db");

    // 1. Direct in-process hot-path latency check: 50 consecutive resizes on a real
    //    `fullfsync=ON` SQLite-backed `PtydService` must average well under 1 ms each
    //    (no synchronous `F_FULLFSYNC` per call), update `session_view` immediately,
    //    fail closed on unknown sessions, and persist durably on `Drop`.
    {
        let mut svc = PtydService::open(PtydConfig::in_dir(dir.path()))?;
        let _ = svc.dispatch_action(
            "session_create",
            to_map(json!({
                "session_id": "hot-direct",
                "title": "Hot Resize",
                "program": "/bin/cat",
                "cols": 80,
                "rows": 24,
                "spawn_pty": true
            }))?,
        )?;

        let started = Instant::now();
        for i in 0u16..50 {
            let cols = 80 + i;
            let rows = 24 + (i % 30);
            let res = svc.dispatch_action(
                "session_resize",
                to_map(json!({
                    "session_id": "hot-direct",
                    "cols": cols,
                    "rows": rows,
                    "xpixel": cols * 10,
                    "ypixel": rows * 20
                }))?,
            )?;
            assert_eq!(res.get("cols"), Some(&json!(cols)));
            assert_eq!(res.get("rows"), Some(&json!(rows)));
            assert_eq!(res.get("xpixel"), Some(&json!(cols * 10)));
            assert_eq!(res.get("ypixel"), Some(&json!(rows * 20)));
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(50),
            "50 session_resize calls took {:?} (avg {:?}); expected < 1 ms/call without synchronous F_FULLFSYNC",
            elapsed,
            elapsed / 50
        );

        // `session_view` immediately reflects the latest in-memory dimensions before DB flush.
        let view = svc.session_view("hot-direct")?;
        assert_eq!(view.session.cols, 129);
        assert_eq!(view.session.rows, 43);

        // Unknown session fails closed without writing.
        let missing = svc.dispatch_action(
            "session_resize",
            to_map(json!({ "session_id": "no-such-session", "cols": 100, "rows": 30 }))?,
        );
        assert!(missing.is_err(), "expected missing session resize to fail closed");

        // Detached (`spawn_pty: false`) session resize + close before flush must not break siblings.
        let _ = svc.dispatch_action(
            "session_create",
            to_map(json!({
                "session_id": "detached-close",
                "title": "Detached Close",
                "program": "/bin/sh",
                "cols": 80,
                "rows": 24,
                "spawn_pty": false
            }))?,
        )?;
        let det_res = svc.dispatch_action(
            "session_resize",
            to_map(json!({ "session_id": "detached-close", "cols": 0, "rows": 0 }))?,
        )?;
        assert_eq!(det_res.get("cols"), Some(&json!(1)));
        assert_eq!(det_res.get("rows"), Some(&json!(1)));
        assert_eq!(svc.session_view("detached-close")?.session.cols, 1);
        let _ = svc.close_session("detached-close")?;

        // Out-of-range pixel dimensions fail closed at deserialization boundary.
        let bad_pix = svc.dispatch_action(
            "session_resize",
            to_map(json!({
                "session_id": "hot-direct",
                "cols": 80,
                "rows": 24,
                "xpixel": 70_000
            }))?,
        );
        assert!(bad_pix.is_err(), "expected xpixel > u16::MAX to fail closed");
    }

    // Reopen SQLite after `PtydService` drop and verify latest geometry persisted durably.
    {
        let (store, _) = PtydStore::open(&db_path)?;
        let rec = store
            .get_session("hot-direct")?
            .ok_or("missing hot-direct row after drop")?;
        assert_eq!(rec.cols, 129);
        assert_eq!(rec.rows, 43);
    }

    // 2. Live daemon debounce + clean shutdown persistence over `owod.sock`.
    let daemon_dir = ScratchDir::new("resize-daemon")?;
    let sock_path = daemon_dir.path().join("owod.sock");
    let hub_dir = daemon_dir.path().join("hub");
    let ptyd_dir = daemon_dir.path().join("ptyd");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&ptyd_dir)?;

    let _hub = HubServer::bind(&sock_path, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;
    let mut daemon = PtydDaemon::start(
        sock_path.clone(),
        PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
    )?;
    assert!(wait_until(Duration::from_secs(3), || daemon.is_connected()));

    let mut ctl = connect_ctl_client(&sock_path, "resize-hot-client")?;
    let _ = call_ptyd(
        &mut ctl,
        "session_create",
        json!({
            "session_id": "hot-daemon",
            "title": "Daemon Resize",
            "program": "/bin/cat",
            "cols": 80,
            "rows": 24,
            "spawn_pty": true
        }),
    )?;

    let rpc_started = Instant::now();
    for i in 0u16..30 {
        let _ = call_ptyd(
            &mut ctl,
            "session_resize",
            json!({
                "session_id": "hot-daemon",
                "cols": 90 + i,
                "rows": 25 + i,
                "xpixel": 900 + i * 10,
                "ypixel": 500 + i * 20
            }),
        )?;
    }
    let rpc_elapsed = rpc_started.elapsed();
    assert!(
        rpc_elapsed < Duration::from_millis(250),
        "30 over-socket session_resize RPCs took {:?}; expected < 250 ms without per-call F_FULLFSYNC",
        rpc_elapsed
    );

    // Wait past debounce window (~250ms) and verify SQLite has the coalesced final geometry.
    let daemon_db = ptyd_dir.join("ptyd.db");
    let (observer_store, _) = PtydStore::open_readonly(&daemon_db)?;
    let flushed = wait_until(Duration::from_secs(2), || {
        observer_store
            .get_session("hot-daemon")
            .ok()
            .flatten()
            .is_some_and(|r| r.cols == 119 && r.rows == 54)
    });
    assert!(
        flushed,
        "expected debounced resize (119x54) to flush to ptyd.db within 2s"
    );

    // Issue one final resize and immediately stop daemon (before debounce expires) to verify
    // graceful shutdown flushes dirty sizes synchronously.
    let _ = call_ptyd(
        &mut ctl,
        "session_resize",
        json!({ "session_id": "hot-daemon", "cols": 144, "rows": 48 }),
    )?;
    daemon.stop();

    let (store, _) = PtydStore::open(&daemon_db)?;
    let persisted = store
        .get_session("hot-daemon")?
        .ok_or("missing hot-daemon row after stop")?;
    assert_eq!(persisted.cols, 144);
    assert_eq!(persisted.rows, 48);
    Ok(())
}

#[test]
fn session_resize_forwards_pixel_dims_to_tiocswinsz_and_defaults_omitted_to_zero() -> TestResult {
    let dir = ScratchDir::new("pixel-winsz")?;
    let sock_path = dir.path().join("owod.sock");
    let hub_dir = dir.path().join("hub");
    let ptyd_dir = dir.path().join("ptyd");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&ptyd_dir)?;

    let _hub = HubServer::bind(&sock_path, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;
    let mut daemon = PtydDaemon::start(
        sock_path.clone(),
        PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
    )?;
    assert!(wait_until(Duration::from_secs(3), || daemon.is_connected()));

    let mut ctl = connect_ctl_client(&sock_path, "pixel-client")?;
    let py_script = concat!(
        "import fcntl, struct, sys, termios\n",
        "print('PY_READY', flush=True)\n",
        "for line in sys.stdin:\n",
        "    tag = line.strip()\n",
        "    if tag == 'QUIT': break\n",
        "    r, c, x, y = struct.unpack('HHHH', fcntl.ioctl(0, termios.TIOCGWINSZ, b'\\x00'*8))\n",
        "    print(f'WS:{tag}:{r}x{c}:{x}x{y}', flush=True)\n"
    );
    let _ = call_ptyd(
        &mut ctl,
        "session_create",
        json!({
            "session_id": "pix-1",
            "title": "Pixel Winsz",
            "program": "/usr/bin/python3",
            "args": ["-u", "-c", py_script],
            "cols": 80,
            "rows": 24,
            "spawn_pty": true
        }),
    )?;
    let _ = wait_for_scrollback_contains(&mut ctl, "pix-1", "PY_READY", Duration::from_secs(5))?;

    // 1. Explicit `xpixel` / `ypixel` forwarded to kernel `TIOCSWINSZ`.
    let res1 = call_ptyd(
        &mut ctl,
        "session_resize",
        json!({
            "session_id": "pix-1",
            "cols": 132,
            "rows": 42,
            "xpixel": 1280,
            "ypixel": 720
        }),
    )?;
    assert_eq!(res1.get("xpixel"), Some(&json!(1280)));
    assert_eq!(res1.get("ypixel"), Some(&json!(720)));
    let _ = call_ptyd(&mut ctl, "session_send", json!({ "session_id": "pix-1", "input": "P1\n" }))?;
    let out1 = wait_for_scrollback_contains(
        &mut ctl,
        "pix-1",
        "WS:P1:42x132:1280x720",
        Duration::from_secs(5),
    )?;
    assert!(out1.contains("WS:P1:42x132:1280x720"));

    // 2. Omitted `xpixel` / `ypixel` (backward-compatible callers) default cleanly to 0.
    let res2 = call_ptyd(
        &mut ctl,
        "session_resize",
        json!({ "session_id": "pix-1", "cols": 100, "rows": 30 }),
    )?;
    assert_eq!(res2.get("xpixel"), Some(&json!(0)));
    assert_eq!(res2.get("ypixel"), Some(&json!(0)));
    let _ = call_ptyd(&mut ctl, "session_send", json!({ "session_id": "pix-1", "input": "P2\n" }))?;
    let out2 = wait_for_scrollback_contains(
        &mut ctl,
        "pix-1",
        "WS:P2:30x100:0x0",
        Duration::from_secs(5),
    )?;
    assert!(out2.contains("WS:P2:30x100:0x0"));

    // 3. Explicit JSON `null` for `xpixel`/`ypixel` also defaults cleanly to 0.
    let _ = call_ptyd(
        &mut ctl,
        "session_resize",
        json!({
            "session_id": "pix-1",
            "cols": 90,
            "rows": 28,
            "xpixel": null,
            "ypixel": null
        }),
    )?;
    let _ = call_ptyd(&mut ctl, "session_send", json!({ "session_id": "pix-1", "input": "P3\n" }))?;
    let out3 = wait_for_scrollback_contains(
        &mut ctl,
        "pix-1",
        "WS:P3:28x90:0x0",
        Duration::from_secs(5),
    )?;
    assert!(out3.contains("WS:P3:28x90:0x0"));

    let _ = call_ptyd(&mut ctl, "session_send", json!({ "session_id": "pix-1", "input": "QUIT\n" }))?;
    daemon.stop();
    Ok(())
}

#[test]
fn stream_open_framed_attach_delivers_exact_replay_boundary_and_keeps_raw_compat() -> TestResult {
    let dir = ScratchDir::new("replay-frame")?;
    let sock_path = dir.path().join("owod.sock");
    let hub_dir = dir.path().join("hub");
    let ptyd_dir = dir.path().join("ptyd");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&ptyd_dir)?;

    let _hub = HubServer::bind(&sock_path, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;
    let mut daemon = PtydDaemon::start(
        sock_path.clone(),
        PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
    )?;
    assert!(wait_until(Duration::from_secs(3), || daemon.is_connected()));

    let mut ctl = connect_ctl_client(&sock_path, "replay-ctl")?;
    let _ = call_ptyd(
        &mut ctl,
        "session_create",
        json!({
            "session_id": "rf-1",
            "title": "Replay Framed",
            "program": "/bin/sh",
            "args": ["-c", "stty -echo; printf 'HIST_A\\x1b[c\\x1b[6n\\x1b]52;c;aGk=\\x07HIST_END\\n'; exec /bin/cat"],
            "cols": 80,
            "rows": 24,
            "spawn_pty": true
        }),
    )?;
    let _ = wait_for_scrollback_contains(&mut ctl, "rf-1", "HIST_END", Duration::from_secs(5))?;

    // 1. Framed attach (`pty-framed.<session_id>`) delivers exact 16-byte header + exact
    //    historical replay bytes, followed by unframed raw live bytes.
    let framed_ctl = connect_ctl_client(&sock_path, "replay-framed-viewer")?;
    let (_framed_keepalive, mut framed_stream, _) = open_pty_stream_with_purpose(
        framed_ctl,
        &format!("{PTY_FRAMED_STREAM_PURPOSE_PREFIX}rf-1"),
    )?;

    let mut hdr = [0u8; PTY_REPLAY_HEADER_LEN];
    read_exact_timeout(&mut framed_stream, &mut hdr, Duration::from_secs(3))?;
    let replay_len = decode_replay_header(&hdr)?;
    assert!(replay_len > 0, "expected non-zero replay_len for populated ring");

    let mut replay_bytes = vec![0u8; usize::try_from(replay_len)?];
    read_exact_timeout(&mut framed_stream, &mut replay_bytes, Duration::from_secs(3))?;
    let replay_text = String::from_utf8_lossy(&replay_bytes);
    assert!(
        replay_text.contains("HIST_A") && replay_text.contains("HIST_END"),
        "expected historical markers in replay phase, got: {replay_text:?}"
    );
    assert!(
        replay_bytes.windows(3).any(|w| w == b"\x1b[c"),
        "expected DA1 query preserved inside historical replay slice"
    );
    assert!(
        !replay_text.contains("LIVE_AFTER_BOUNDARY"),
        "live output must never bleed into replay slice"
    );

    // Trigger post-attach live bytes and verify they arrive purely after `replay_len` with no framing.
    framed_stream.write_all(b"LIVE_AFTER_BOUNDARY\n")?;
    let live_bytes = read_until_contains(
        &mut framed_stream,
        b"LIVE_AFTER_BOUNDARY",
        Duration::from_secs(3),
    )?;
    assert!(
        !live_bytes.starts_with(PTY_REPLAY_HEADER_MAGIC),
        "live stream must be raw VT100 bytes after replay header"
    );

    // 2. Empty scrollback ring framed attach reports exact `replay_bytes == 0` immediately.
    let _ = call_ptyd(
        &mut ctl,
        "session_create",
        json!({
            "session_id": "rf-empty",
            "title": "Empty Replay",
            "program": "/bin/sh",
            "args": ["-c", "stty -echo; exec /bin/cat"],
            "cols": 80,
            "rows": 24,
            "spawn_pty": true
        }),
    )?;
    // Give `stty -echo` a tiny moment to settle with zero stdout bytes.
    thread::sleep(Duration::from_millis(80));
    let empty_ctl = connect_ctl_client(&sock_path, "replay-empty-viewer")?;
    let (_empty_keepalive, mut empty_stream, _) = open_pty_stream_with_purpose(
        empty_ctl,
        &format!("{PTY_FRAMED_STREAM_PURPOSE_PREFIX}rf-empty"),
    )?;
    let mut empty_hdr = [0u8; PTY_REPLAY_HEADER_LEN];
    read_exact_timeout(&mut empty_stream, &mut empty_hdr, Duration::from_secs(3))?;
    assert_eq!(decode_replay_header(&empty_hdr)?, 0);
    empty_stream.write_all(b"EMPTY_LIVE_OK\n")?;
    let _ = read_until_contains(&mut empty_stream, b"EMPTY_LIVE_OK", Duration::from_secs(3))?;

    // 3. Legacy raw attach (`pty.<session_id>`) remains 100% raw bytes with no `OWOR` prefix.
    let raw_ctl = connect_ctl_client(&sock_path, "replay-raw-viewer")?;
    let (_raw_keepalive, mut raw_stream, _) = open_pty_stream_with_purpose(raw_ctl, "pty.rf-1")?;
    let raw_bytes = read_until_contains(&mut raw_stream, b"HIST_END", Duration::from_secs(3))?;
    assert!(
        !raw_bytes.starts_with(PTY_REPLAY_HEADER_MAGIC),
        "raw pty.<id> stream must stay unframed for backward compatibility"
    );

    daemon.stop();
    Ok(())
}

#[test]
fn stalled_viewer_never_blocks_pty_reader_scrollback_or_healthy_sibling() -> TestResult {
    // Emit ~5.5 MiB (`> VIEWER_QUEUE_MAX_BYTES = 4 MiB`) of numbered 64-byte lines.
    // With the old `push_blocking`, Stalled Viewer A blocks `pty_reader_loop` for 5 seconds
    // before eviction. With non-blocking bounded enqueue + instant stall eviction, Healthy
    // Viewer B receives 100% of lines well under 3s and Viewer A is evicted immediately.
    let total_lines: usize = 90_000;
    let burst_cmd = format!(
        "read -r go; awk 'BEGIN {{ for (i = 1; i <= {total_lines}; i++) {{ printf \"L%06d-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefghijkl\\n\", i }} }}'; exec /bin/cat"
    );
    let mut session = LivePtySession::spawn(
        "slow-viewer-iso",
        &PtySpawnConfig {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), burst_cmd],
            ..Default::default()
        },
    )?;

    // Viewer A: intentionally stalled (never reads a single byte from `stalled_client`).
    let (mut stalled_client, stalled_pty_end) = UnixStream::pair()?;
    stalled_client.set_read_timeout(Some(Duration::from_millis(200)))?;
    let _stalled_id = session.attach_stream(OwnedFd::from(stalled_pty_end), false)?;

    // Viewer B: healthy sibling actively draining its socketpair.
    let (mut healthy_client, healthy_pty_end) = UnixStream::pair()?;
    let _healthy_id = session.attach_stream(OwnedFd::from(healthy_pty_end), false)?;
    assert_eq!(session.metrics()?.attached_viewers, 2);

    let started = Instant::now();
    healthy_client.write_all(b"go\n")?;

    healthy_client.set_read_timeout(Some(Duration::from_millis(100)))?;
    let end_marker = format!("L{total_lines:06}-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefghijkl");
    let mut received = Vec::with_capacity(6 * 1024 * 1024);
    let mut buf = [0u8; 32 * 1024];
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        match healthy_client.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let scan_from = received.len().saturating_sub(end_marker.len());
                received.extend_from_slice(&buf[..n]);
                if received[scan_from..]
                    .windows(end_marker.len())
                    .any(|w| w == end_marker.as_bytes())
                {
                    break;
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if Instant::now() >= deadline {
                    break;
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(4),
        "healthy sibling took {:?} (> 4s): stalled viewer blocked pty_reader_loop!",
        elapsed
    );

    let text = String::from_utf8_lossy(&received);
    let mut count = 0usize;
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix('L') {
            if let Some((num_str, suffix)) = rest.split_once('-') {
                assert_eq!(
                    suffix,
                    "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefghijkl"
                );
                let num: usize = num_str.parse()?;
                count += 1;
                assert_eq!(num, count, "healthy sibling dropped or reordered line {count}");
            }
        }
    }
    assert_eq!(
        count, total_lines,
        "healthy sibling expected all {total_lines} lines losslessly, got {count}"
    );

    // ScrollbackRing retained the latest burst output unblocked.
    let ring_text = String::from_utf8_lossy(&session.scrollback_snapshot()?).into_owned();
    assert!(
        ring_text.contains(&end_marker),
        "ScrollbackRing missed final marker under stalled viewer"
    );

    // Stalled Viewer A must be evicted promptly leaving only Healthy Viewer B.
    let evicted = wait_until(Duration::from_secs(2), || {
        session
            .metrics()
            .is_ok_and(|m| m.attached_viewers == 1)
    });
    assert!(
        evicted,
        "expected stalled viewer to be evicted (attached_viewers={})",
        session.metrics()?.attached_viewers
    );

    // Evicted stalled viewer's socket must hit EOF/error once buffered kernel bytes drain.
    let mut sink = [0u8; 16 * 1024];
    let mut saw_eof_or_err = false;
    for _ in 0..256 {
        match stalled_client.read(&mut sink) {
            Ok(0) | Err(_) => {
                saw_eof_or_err = true;
                break;
            }
            Ok(_) => {}
        }
    }
    assert!(
        saw_eof_or_err,
        "expected evicted stalled viewer socket to reach EOF/disconnect"
    );

    session.terminate();
    Ok(())
}

#[test]
fn tier5_control_parity_session_resize_and_stream_open() -> TestResult {
    let dir = ScratchDir::new("tier5-parity")?;
    let sock_path = dir.path().join("owod.sock");
    let hub_dir = dir.path().join("hub");
    let ptyd_dir = dir.path().join("ptyd");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&ptyd_dir)?;

    let _hub = HubServer::bind(&sock_path, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;
    let mut daemon = PtydDaemon::start(
        sock_path.clone(),
        PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
    )?;
    assert!(wait_until(Duration::from_secs(3), || daemon.is_connected()));

    let mut ctl = connect_ctl_client(&sock_path, "parity-ctl")?;
    let mut cli = RpcClient::connect(&sock_path, Duration::from_secs(2))?;
    let mut mcp = McpServer::new(RpcClient::connect(&sock_path, Duration::from_secs(2))?);

    let py_script = concat!(
        "import fcntl, struct, sys, termios\n",
        "print('PARITY_READY', flush=True)\n",
        "for line in sys.stdin:\n",
        "    tag = line.strip()\n",
        "    if tag == 'QUIT': break\n",
        "    r, c, x, y = struct.unpack('HHHH', fcntl.ioctl(0, termios.TIOCGWINSZ, b'\\x00'*8))\n",
        "    print(f'PWS:{tag}:{r}x{c}:{x}x{y}', flush=True)\n"
    );
    let _ = call_ptyd(
        &mut ctl,
        "session_create",
        json!({
            "session_id": "p5-1",
            "title": "Parity Session",
            "program": "/usr/bin/python3",
            "args": ["-u", "-c", py_script],
            "cols": 80,
            "rows": 24,
            "spawn_pty": true
        }),
    )?;
    let _ = wait_for_scrollback_contains(&mut ctl, "p5-1", "PARITY_READY", Duration::from_secs(5))?;

    // 1. Direct Control entry point (`service.call`)
    let ctl_res = call_ptyd(
        &mut ctl,
        "session_resize",
        json!({ "session_id": "p5-1", "cols": 100, "rows": 32, "xpixel": 1000, "ypixel": 640 }),
    )?;
    assert_eq!(ctl_res.get("cols"), Some(&json!(100)));
    assert_eq!(ctl_res.get("rows"), Some(&json!(32)));
    assert_eq!(ctl_res.get("xpixel"), Some(&json!(1000)));
    assert_eq!(ctl_res.get("ypixel"), Some(&json!(640)));
    let _ = call_ptyd(&mut ctl, "session_send", json!({ "session_id": "p5-1", "input": "CTL\n" }))?;
    let _ = wait_for_scrollback_contains(&mut ctl, "p5-1", "PWS:CTL:32x100:1000x640", Duration::from_secs(5))?;

    // 2. `owo` CLI dynamic dispatcher entry point (`owo ptyd session_resize ...`)
    let cli_args = parse_cli_arguments(&[
        "--session_id".to_owned(),
        "p5-1".to_owned(),
        "--cols".to_owned(),
        "110".to_owned(),
        "--rows".to_owned(),
        "36".to_owned(),
        "--xpixel".to_owned(),
        "1100".to_owned(),
        "--ypixel".to_owned(),
        "720".to_owned(),
    ])?;
    let cli_res = cli.dispatch_dynamic("ptyd", "session_resize", cli_args, None)?;
    assert_eq!(cli_res["cols"], json!(110));
    assert_eq!(cli_res["rows"], json!(36));
    assert_eq!(cli_res["xpixel"], json!(1100));
    assert_eq!(cli_res["ypixel"], json!(720));
    let _ = call_ptyd(&mut ctl, "session_send", json!({ "session_id": "p5-1", "input": "CLI\n" }))?;
    let _ = wait_for_scrollback_contains(&mut ctl, "p5-1", "PWS:CLI:36x110:1100x720", Duration::from_secs(5))?;

    // 3. `owo mcp` JSON-RPC tool entry point (`owo_ptyd_session_resize`)
    let mcp_reply = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "tools/call",
            "params": {
                "name": "owo_ptyd_session_resize",
                "arguments": {
                    "session_id": "p5-1",
                    "cols": 120,
                    "rows": 40,
                    "xpixel": 1200,
                    "ypixel": 800
                }
            }
        }))
        .ok_or("missing MCP reply")?;
    assert_eq!(mcp_reply["result"]["isError"], json!(false), "{mcp_reply}");
    let mcp_text = mcp_reply["result"]["content"][0]["text"]
        .as_str()
        .ok_or("missing MCP tool text payload")?;
    let mcp_json: Value = serde_json::from_str(mcp_text)?;
    assert_eq!(mcp_json["session_id"], json!("p5-1"));
    assert_eq!(mcp_json["cols"], json!(120));
    assert_eq!(mcp_json["rows"], json!(40));
    assert_eq!(mcp_json["xpixel"], json!(1200));
    assert_eq!(mcp_json["ypixel"], json!(800));
    let _ = call_ptyd(&mut ctl, "session_send", json!({ "session_id": "p5-1", "input": "MCP\n" }))?;
    let _ = wait_for_scrollback_contains(&mut ctl, "p5-1", "PWS:MCP:40x120:1200x800", Duration::from_secs(5))?;

    // 4. Fail-closed parity on unknown session across Control, CLI, and MCP + zero state mutation
    let ctl_err = call_ptyd(
        &mut ctl,
        "session_resize",
        json!({ "session_id": "ghost-session", "cols": 80, "rows": 24 }),
    );
    let ctl_err_msg = ctl_err.err().ok_or("Control must fail closed on unknown session")?.to_string();
    assert!(ctl_err_msg.contains("not found"), "unexpected Control err: {ctl_err_msg}");

    let cli_err = cli.dispatch_dynamic(
        "ptyd",
        "session_resize",
        to_map(json!({ "session_id": "ghost-session", "cols": 80, "rows": 24 }))?,
        None,
    );
    let cli_err_msg = cli_err.err().ok_or("CLI must fail closed on unknown session")?.to_string();
    assert!(cli_err_msg.contains("not found"), "unexpected CLI err: {cli_err_msg}");

    let mcp_err = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 43,
            "method": "tools/call",
            "params": {
                "name": "owo_ptyd_session_resize",
                "arguments": { "session_id": "ghost-session", "cols": 80, "rows": 24 }
            }
        }))
        .ok_or("missing MCP error reply")?;
    assert_eq!(mcp_err["result"]["isError"], json!(true), "{mcp_err}");
    let mcp_err_text = mcp_err["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(mcp_err_text.contains("not found"), "unexpected MCP err: {mcp_err_text}");

    // Verify rejected resizes caused zero mutation to existing session geometry.
    let after_err_list = call_ptyd(&mut ctl, "session_list", json!({}))?;
    let sessions = after_err_list["sessions"].as_array().ok_or("missing sessions")?;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["session"]["cols"], json!(120));
    assert_eq!(sessions[0]["session"]["rows"], json!(40));

    // 5. `stream.open` parity: framed + raw attach over live `owod`
    let f_ctl = connect_ctl_client(&sock_path, "parity-framed")?;
    let (_f_keep, mut f_stream, _) = open_pty_stream_with_purpose(
        f_ctl,
        &format!("{PTY_FRAMED_STREAM_PURPOSE_PREFIX}p5-1"),
    )?;
    let mut f_hdr = [0u8; PTY_REPLAY_HEADER_LEN];
    read_exact_timeout(&mut f_stream, &mut f_hdr, Duration::from_secs(3))?;
    let f_replay_len = decode_replay_header(&f_hdr)?;
    let mut f_replay = vec![0u8; usize::try_from(f_replay_len)?];
    read_exact_timeout(&mut f_stream, &mut f_replay, Duration::from_secs(3))?;
    assert!(
        String::from_utf8_lossy(&f_replay).contains("PWS:MCP:40x120:1200x800"),
        "framed replay must contain prior MCP resize output"
    );
    drop(f_stream);

    let r_ctl = connect_ctl_client(&sock_path, "parity-raw")?;
    let (_r_keep, mut r_stream, _) = open_pty_stream_with_purpose(r_ctl, "pty.p5-1")?;
    let r_data = read_until_contains(&mut r_stream, b"PWS:MCP:40x120:1200x800", Duration::from_secs(3))?;
    assert!(!r_data.starts_with(PTY_REPLAY_HEADER_MAGIC));
    drop(r_stream);

    let _ = call_ptyd(&mut ctl, "session_send", json!({ "session_id": "p5-1", "input": "QUIT\n" }))?;
    daemon.stop();
    Ok(())
}
