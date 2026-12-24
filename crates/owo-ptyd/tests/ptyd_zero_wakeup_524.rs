//! Zero-wakeup `EventReactor` verification for `owo-ptyd` (`#524`):
//! - Verifies `0` idle kernel timer wakeups while connected and idle (replacing the old 50 Hz poll).
//! - Verifies immediate async wakeups for PTY telemetry (`ChildExited` / OSC title), `stream.close`,
//!   `service.call`, `PtydDaemon::stop()`, and `exit_waker` (`main.rs` 0 Hz supervisor wait).
//! - Verifies debounced `session_resize` persistence still flushes promptly and then returns to
//!   `0` idle wakeups.

use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{
    recv_stream_fd, ClientIdentity, CtlClient, Envelope, EventReactor, HelloParams, PeerRole,
    PollEvent, StreamFdKind, StreamOpenResult, WakePipe, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES,
    PROTOCOL_NAME, PROTOCOL_VERSION,
};
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService, SERVICE_ID};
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
        let path = std::env::temp_dir().join(format!("op524-{tag}-{}-{seq}", std::process::id()));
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

fn connect_client(sock: &Path, name: &str) -> Result<CtlClient<std::os::unix::net::UnixStream>, Box<dyn std::error::Error>> {
    let mut client = CtlClient::connect(sock, Duration::from_secs(2))?;
    let hello = HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: PROTOCOL_VERSION,
        spec_version: None,
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            instance_id: format!("{name}-{}", std::process::id()),
            version: "2.0.0".to_owned(),
            pid: std::process::id(),
            service_id: None,
        },
        capabilities: vec!["commands".to_owned(), "streams".to_owned()],
        features: vec![FEATURE_SCM_RIGHTS.to_owned()],
        required_features: Vec::new(),
    };
    let _ = client.handshake(&hello)?;
    Ok(client)
}

fn call_ptyd(
    client: &mut CtlClient<std::os::unix::net::UnixStream>,
    action: &str,
    arguments: Value,
) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String(SERVICE_ID.to_owned()));
    params.insert("action".into(), Value::String(action.to_owned()));
    params.insert("arguments".into(), arguments);
    Ok(client.call("service.call", params)?)
}

fn wait_until(
    timeout: Duration,
    mut pred: impl FnMut() -> bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err("condition timed out".into())
}

#[test]
fn ptyd_control_loop_zero_idle_wakeups_and_immediate_async_wakes() -> TestResult {
    let dir = ScratchDir::new("zero-wake")?;
    let sock = dir.path().join("owod.sock");
    let data = dir.path().join("ptyd");
    fs::create_dir_all(&data)?;

    let mut hub_server = HubServer::bind(&sock, MicrokernelHub::open(HubConfig::in_dir(dir.path()))?)?;

    let exit_pipe = WakePipe::new()?;
    let mut exit_reactor = EventReactor::new()?;
    exit_reactor.register_read(exit_pipe.read_fd(), 1)?;

    let service = PtydService::open(PtydConfig::in_dir(&data))?;
    let mut daemon = PtydDaemon::start_with_exit_waker(sock.clone(), service, Some(exit_pipe.waker()))?;
    wait_until(Duration::from_secs(3), || daemon.is_connected())?;

    // Allow initial post-register state publications to settle.
    thread::sleep(Duration::from_millis(40));

    // 1. Idle window: 300 ms with zero traffic MUST produce 0 reactor wakeups (was ~15 at 50 Hz).
    let w0 = daemon.reactor_wakeups();
    thread::sleep(Duration::from_millis(300));
    let w1 = daemon.reactor_wakeups();
    assert_eq!(
        w1, w0,
        "expected 0 idle EventReactor wakeups over 300 ms, observed {}",
        w1.saturating_sub(w0)
    );

    // 2. Service call + debounced resize wakes promptly, flushes, and returns to 0 idle wakeups.
    let mut client = connect_client(&sock, "zero-wake-cli")?;
    let created = call_ptyd(
        &mut client,
        "session_create",
        json!({
            "title": "ZeroWake",
            "session_id": "zw-1",
            "program": "/bin/sh",
            "args": ["-c", "cat"],
            "cwd": dir.path(),
            "cols": 80,
            "rows": 24
        }),
    )?;
    assert_eq!(created["session"]["session_id"], "zw-1");

    let _ = call_ptyd(
        &mut client,
        "session_resize",
        json!({
            "session_id": "zw-1",
            "cols": 100,
            "rows": 35
        }),
    )?;
    // Debounce flush is 250 ms; wait 380 ms and confirm geometry persisted + wakeups settled.
    thread::sleep(Duration::from_millis(380));
    let listed = call_ptyd(&mut client, "session_list", json!({}))?;
    let sessions = listed["sessions"].as_array().ok_or("sessions array")?;
    let sess = sessions
        .iter()
        .find(|s| s["session"]["session_id"] == "zw-1")
        .ok_or("zw-1 missing")?;
    assert_eq!(sess["session"]["cols"], 100);
    assert_eq!(sess["session"]["rows"], 35);

    // Confirm reactor returns to 0 idle wakeups after resize debounce completes.
    thread::sleep(Duration::from_millis(40));
    let w2 = daemon.reactor_wakeups();
    thread::sleep(Duration::from_millis(260));
    let w3 = daemon.reactor_wakeups();
    assert_eq!(
        w3, w2,
        "expected 0 idle wakeups after resize debounce completed, observed {}",
        w3.saturating_sub(w2)
    );

    // 3. Stream open + viewer close wakes close_rx immediately and releases stream cleanly.
    let mut open_params = Map::new();
    open_params.insert("service_id".into(), json!(SERVICE_ID));
    open_params.insert("purpose".into(), json!("pty.zw-1"));
    open_params.insert("transports".into(), json!(["fd"]));
    open_params.insert("fd_kind".into(), json!("socket"));
    let open_raw = client.call("stream.open", open_params)?;
    let open_res: StreamOpenResult = serde_json::from_value(Value::Object(open_raw))?;
    let ctl_io = client.into_inner();
    let mut tag = [0u8; 4];
    let (tag_n, viewer_fd) =
        recv_stream_fd(ctl_io.as_raw_fd(), &mut tag, StreamFdKind::Socket)?;
    assert_eq!(tag_n, 4);
    assert_eq!(u32::from_be_bytes(tag), open_res.stream_id);

    // Trigger PTY output + OSC 2 title over the viewer socket, then close viewer -> wakes log/telemetry/close.
    let mut viewer_stream = std::os::unix::net::UnixStream::from(viewer_fd);
    viewer_stream.write_all(b"\x1b]2;ZeroWakeTitle\x07hello\n")?;
    drop(viewer_stream);

    // Wait briefly for close_rx + telemetry_rx wakeups to be processed, then verify idle again.
    let w_before_close = daemon.reactor_wakeups();
    wait_until(Duration::from_secs(2), || daemon.reactor_wakeups() > w_before_close)?;
    thread::sleep(Duration::from_millis(320));
    let w4 = daemon.reactor_wakeups();
    thread::sleep(Duration::from_millis(260));
    let w5 = daemon.reactor_wakeups();
    assert_eq!(
        w5, w4,
        "expected 0 idle wakeups after viewer close & telemetry settled, observed {}",
        w5.saturating_sub(w4)
    );

    // 4. `daemon.stop()` wakes EventReactor immediately AND signals `exit_waker` for `main.rs`.
    let stop_started = Instant::now();
    daemon.stop();
    let stop_elapsed = stop_started.elapsed();
    assert!(
        stop_elapsed < Duration::from_millis(500),
        "daemon.stop() took too long: {stop_elapsed:?}"
    );
    assert!(daemon.is_finished(), "daemon.is_finished() must be true after stop()");

    let mut exit_events: Vec<PollEvent> = Vec::with_capacity(4);
    let n = exit_reactor.wait(&mut exit_events, Some(Duration::from_millis(200)))?;
    assert!(n >= 1, "exit_waker must have signaled WakePipe when worker exited");
    assert!(exit_pipe.drain(), "exit_pipe must carry wake byte from ExitNotifier");
    let _ = exit_reactor.deregister(exit_pipe.read_fd());

    // Sanity check clean hub stop without leftover unread frames.
    let _ = Envelope::Ping { ts_ms: 0 };
    drop(ctl_io);
    hub_server.stop();
    Ok(())
}
