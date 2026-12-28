//! End-to-end integration tests for `owo-ptyd`:
//! - Independent LaunchAgent host surviving live `owod::hub::HubServer` restarts & `Mux`
//!   viewer disconnects while preserving active macOS POSIX PTYs & scrollback rings.
//! - `stream.open` VT100 `SCM_RIGHTS` `socketpair` bidirectional byte stream handoff via `owod`.
//! - Multi-box SSH/SSM `link_state` with `3s` `CLOCK_UPTIME_RAW` wake grace boundary.
//! - `ArtifactRef` remote pull via `ssh -O check` ControlMaster probe + `(host_id, sha256)` cache.
//! - Tier 1 instant and Tier 2/3 Markdown auth handoff hook integration.

use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{
    connect_verified, read_frame, recv_stream_fd, write_frame, ArtifactKind, ArtifactRef,
    ClientIdentity, Clock, CtlClient, Envelope, ErrorCode, HelloParams, HubDrainingReason,
    PeerRole, StreamFdKind, StreamOpenResult, StreamTransport, FEATURE_INBAND_STREAMS,
    FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES, MAX_STATE_PAYLOAD_BYTES,
    PROTOCOL_NAME, PROTOCOL_VERSION,
};
use owo_ptyd::{
    build_ability_manifest, build_ssh_session_args, build_ssm_session_args,
    default_ssh_control_dir, parse_workspace_uri, sha256_bytes, validate_control_path_str,
    ArtifactStorageKind, AuthRotationHook, AuthSwitchTier, BoxLinkTracker, CommandOutput,
    CommandRunner, CreateSessionParams, LinkState, MapWorkspaceResolver, MultiBoxError, PtydConfig,
    PtydDaemon, PtydService, TransportKind, MAX_RPC_SCROLLBACK_BYTES, MAX_SSH_CONTROL_PATH_BYTES,
    SERVICE_ID, WAKE_GRACE_WINDOW_MS,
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
        let path = std::env::temp_dir().join(format!("op-{tag}-{}-{seq}", std::process::id()));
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

struct ManualClock {
    now_ms: AtomicU64,
}

impl ManualClock {
    fn new(start_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(start_ms),
        }
    }

    fn advance(&self, delta_ms: u64) {
        self.now_ms.fetch_add(delta_ms, Ordering::AcqRel);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Acquire)
    }

    fn sleep(&self, duration: Duration) {
        self.advance(u64::try_from(duration.as_millis()).unwrap_or(0));
    }
}

fn to_map(val: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match val {
        Value::Object(m) => Ok(m),
        _ => Err("expected JSON object".into()),
    }
}

fn connect_mux_client(
    sock_path: &Path,
    name: &str,
) -> Result<CtlClient<UnixStream>, Box<dyn std::error::Error>> {
    // Pre-build `HelloParams` before `connect_verified` and retry transient handshake EOF
    // (defense against Darwin `accept()` inheriting `O_NONBLOCK` on `HubServer`'s listener).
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

fn read_until_contains(
    stream: &mut UnixStream,
    needle: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    stream.set_read_timeout(Some(Duration::from_millis(100)))?;
    let mut collected = Vec::new();
    let mut buf = [0u8; 4096];
    let start = Instant::now();
    while start.elapsed() < timeout {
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
                ) =>
            {
                continue;
            }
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

fn open_pty_socketpair(
    client: CtlClient<UnixStream>,
    session_id: &str,
) -> Result<(UnixStream, UnixStream, StreamOpenResult), Box<dyn std::error::Error>> {
    let mut ctl_io = client.into_inner();
    let req = Envelope::Req {
        id: 3,
        method: "stream.open".into(),
        params: to_map(json!({
            "service_id": SERVICE_ID,
            "purpose": format!("pty.{session_id}"),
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

#[test]
fn ptyd_survives_owod_and_mux_restarts_with_live_pty_and_stream_open_socketpair() -> TestResult {
    let dir = ScratchDir::new("live-host")?;
    let sock_path = dir.path().join("owod.sock");
    let hub1_dir = dir.path().join("hub1");
    let hub2_dir = dir.path().join("hub2");
    let ptyd_dir = dir.path().join("ptyd");
    fs::create_dir_all(&hub1_dir)?;
    fs::create_dir_all(&hub2_dir)?;
    fs::create_dir_all(&ptyd_dir)?;

    // 1. Start Hub #1 (`owod`) and independent `owo-ptyd` host daemon.
    let hub1 = MicrokernelHub::open(HubConfig::in_dir(&hub1_dir))?;
    let mut server1 = HubServer::bind(&sock_path, hub1)?;

    let service = PtydService::open(PtydConfig::in_dir(&ptyd_dir))?;
    let mut daemon = PtydDaemon::start(sock_path.clone(), service)?;
    assert!(
        wait_until(Duration::from_secs(3), || daemon.is_connected()
            && daemon.registration_count() >= 1),
        "owo-ptyd failed to connect and register with owod #1 (halted={}, err={:?})",
        daemon.is_halted(),
        daemon.last_error()
    );

    // 2. Simulated Mux #1 creates a folder and a real POSIX PTY session inside that folder.
    let mut mux1 = connect_mux_client(&sock_path, "owo-mux-1")?;
    let _folder = mux1.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "folder_create",
            "arguments": { "folder_id": "proj-a", "name": "Project A" }
        }))?,
    )?;
    let created = mux1.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "s-live-1",
                "title": "shell",
                "folder_id": "proj-a",
                "program": "/bin/cat",
                "cols": 100,
                "rows": 30
            }
        }))?,
    )?;
    let original_pid = created
        .get("child_pid")
        .and_then(Value::as_u64)
        .ok_or("missing child_pid")?;
    assert_eq!(created.get("live"), Some(&Value::Bool(true)));

    // 3. Mux #1 opens a direct VT100 `socketpair` via `owod` `stream.open` and exchanges bytes.
    let (_mux1_ctl, mut pty_sock_1, _) = open_pty_socketpair(mux1, "s-live-1")?;
    pty_sock_1.write_all(b"before-restart-ping\n")?;
    let echoed1 = read_until_contains(
        &mut pty_sock_1,
        b"before-restart-ping",
        Duration::from_secs(3),
    )?;
    assert!(!echoed1.is_empty());

    // 4. Safe-ungroup folder delete over live `service.call` MUST keep live PTY intact.
    let mut mux_ops = connect_mux_client(&sock_path, "owo-mux-ops")?;
    let del_res = mux_ops.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "folder_delete",
            "arguments": { "folder_id": "proj-a" }
        }))?,
    )?;
    assert_eq!(del_res.get("deleted"), Some(&Value::Bool(true)));
    assert_eq!(
        del_res.get("ungrouped_session_ids"),
        Some(&json!(["s-live-1"]))
    );
    drop(mux_ops);

    // 5. Drop Mux #1 viewer socket AND gracefully drain + stop Hub #1 (`owod` restart!).
    drop(pty_sock_1);
    drop(_mux1_ctl);
    let _ = server1.drain_and_stop("2.0.1".into(), HubDrainingReason::SelfUpdate, 2_000, 50)?;
    drop(server1);
    let _ = fs::remove_file(&sock_path);

    // 6. Start a brand new Hub #2 (`owod`) on `owod.sock`; `owo-ptyd` MUST auto-reconnect!
    let hub2 = MicrokernelHub::open(HubConfig::in_dir(&hub2_dir))?;
    let mut server2 = HubServer::bind(&sock_path, hub2)?;
    assert!(
        wait_until(Duration::from_secs(4), || {
            daemon.is_connected() && daemon.registration_count() >= 2
        }),
        "owo-ptyd failed to reconnect and re-register after owod restart (halted={}, err={:?})",
        daemon.is_halted(),
        daemon.last_error()
    );

    // 7. Simulated Mux #2 verifies the SAME live PTY child PID survived and re-attaches via `stream.open`.
    let mut mux2 = connect_mux_client(&sock_path, "owo-mux-2")?;
    let list_res = mux2.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_list",
            "arguments": {}
        }))?,
    )?;
    let sessions = list_res
        .get("sessions")
        .and_then(Value::as_array)
        .ok_or("missing sessions array")?;
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0].get("child_pid").and_then(Value::as_u64),
        Some(original_pid)
    );
    assert_eq!(sessions[0].get("live"), Some(&Value::Bool(true)));
    assert_eq!(sessions[0].pointer("/session/folder_id"), None);

    let (_mux2_ctl, mut pty_sock_2, _) = open_pty_socketpair(mux2, "s-live-1")?;
    // Re-attach replays retained scrollback from before the owod/Mux restart!
    let replayed = read_until_contains(
        &mut pty_sock_2,
        b"before-restart-ping",
        Duration::from_secs(3),
    )?;
    assert!(!replayed.is_empty());

    // Live bidirectional VT100 I/O continues on the surviving PTY!
    pty_sock_2.write_all(b"after-restart-pong\n")?;
    let echoed2 = read_until_contains(
        &mut pty_sock_2,
        b"after-restart-pong",
        Duration::from_secs(3),
    )?;
    assert!(!echoed2.is_empty());

    drop(pty_sock_2);
    drop(_mux2_ctl);
    daemon.stop();
    server2.stop();
    Ok(())
}

#[test]
fn multibox_link_state_enforces_3s_clock_uptime_raw_wake_grace() -> TestResult {
    assert_eq!(WAKE_GRACE_WINDOW_MS, 3_000);
    let clock = Arc::new(ManualClock::new(50_000));
    let mut tracker = BoxLinkTracker::new(Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>);

    let ssh_box = tracker.register_box("mini", TransportKind::Ssh, Some("dev@mini".into()))?;
    let ssm_box =
        tracker.register_box("cloud-box", TransportKind::Ssm, Some("i-0abc123".into()))?;
    assert_eq!(ssh_box.link_state, LinkState::Connected);
    assert_eq!(ssm_box.link_state, LinkState::Connected);

    // Arm 3s wake grace on system resume (`t = 50_000ms`, grace until `53_000ms`).
    let woken = tracker.on_system_wake();
    assert_eq!(woken.len(), 2);
    for b in &woken {
        assert!(b.in_wake_grace);
        assert_eq!(b.wake_grace_remaining_ms, 3_000);
        assert_eq!(b.link_state, LinkState::Reconnecting);
    }

    // Transient probe failure at +1,000ms and +2,999ms MUST stay grace-protected (NOT disconnected/offline).
    clock.advance(1_000);
    let fail_1s =
        tracker.record_probe_failure("mini", "ControlMaster socket ECONNREFUSED", false)?;
    assert_eq!(fail_1s.link_state, LinkState::Reconnecting);
    assert!(fail_1s.in_wake_grace);
    assert_eq!(fail_1s.wake_grace_remaining_ms, 2_000);

    clock.advance(1_999);
    let fail_2999 = tracker.get("mini").ok_or("missing mini box")?;
    assert_eq!(fail_2999.link_state, LinkState::Reconnecting);
    assert!(fail_2999.in_wake_grace);
    assert_eq!(fail_2999.wake_grace_remaining_ms, 1);

    // At +3,000ms: wake grace expires and pending failure promotes cleanly to `disconnected`.
    clock.advance(1);
    let expired = tracker.get("mini").ok_or("missing mini box")?;
    assert!(!expired.in_wake_grace);
    assert_eq!(expired.wake_grace_remaining_ms, 0);
    assert_eq!(expired.link_state, LinkState::Disconnected);

    // Repeated post-grace failures promote to `offline`; 1-click reconnect + success recovers.
    let _ = tracker.record_probe_failure("mini", "timeout 2", false)?;
    let offline = tracker.record_probe_failure("mini", "timeout 3", false)?;
    assert_eq!(offline.link_state, LinkState::Offline);

    let reconnecting = tracker.begin_reconnect("mini")?;
    assert_eq!(reconnecting.link_state, LinkState::Reconnecting);
    let recovered = tracker.record_probe_success("mini")?;
    assert_eq!(recovered.link_state, LinkState::Connected);
    assert_eq!(recovered.reconnect_attempts, 0);
    assert!(recovered.last_error.is_none());

    // Verify hardened SSH/SSM command builders reject option injection.
    let ssh_args = build_ssh_session_args("dev@mini", Path::new("/tmp/cp/%C"), None)?;
    assert!(ssh_args.iter().any(|a| a == "BatchMode=yes"));
    assert!(ssh_args.iter().any(|a| a == "ForwardAgent=no"));
    assert!(build_ssh_session_args("-oProxyCommand=evil", Path::new("/tmp/cp"), None).is_err());

    let ssm_args = build_ssm_session_args("i-0abc123456")?;
    assert_eq!(
        ssm_args,
        vec!["ssm", "start-session", "--target", "i-0abc123456"]
    );
    assert!(build_ssm_session_args("--target=evil").is_err());

    Ok(())
}

struct MockRunner {
    check_ok: Mutex<bool>,
    scp_payload: Mutex<Vec<u8>>,
    calls: Mutex<Vec<(String, Vec<String>)>>,
}

impl MockRunner {
    fn new(check_ok: bool, scp_payload: Vec<u8>) -> Self {
        Self {
            check_ok: Mutex::new(check_ok),
            scp_payload: Mutex::new(scp_payload),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn set_check_ok(&self, ok: bool) {
        if let Ok(mut g) = self.check_ok.lock() {
            *g = ok;
        }
    }

    fn set_payload(&self, bytes: Vec<u8>) {
        if let Ok(mut g) = self.scp_payload.lock() {
            *g = bytes;
        }
    }

    fn call_count(&self) -> usize {
        self.calls.lock().map_or(0, |g| g.len())
    }

    fn recorded_calls(&self) -> Vec<(String, Vec<String>)> {
        self.calls.lock().map_or_else(|_| Vec::new(), |g| g.clone())
    }
}

impl CommandRunner for MockRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, MultiBoxError> {
        if let Ok(mut g) = self.calls.lock() {
            g.push((program.to_owned(), args.to_vec()));
        }
        if program == "ssh" {
            let ok = self.check_ok.lock().is_ok_and(|g| *g);
            return Ok(CommandOutput {
                status_code: if ok { 0 } else { 255 },
                stdout: Vec::new(),
                stderr: if ok {
                    b"Master running\n".to_vec()
                } else {
                    b"Control socket connect failed\n".to_vec()
                },
            });
        }
        if program == "scp" {
            let dest = args
                .last()
                .ok_or_else(|| MultiBoxError::InvalidInput("missing scp dest".into()))?;
            let payload = self
                .scp_payload
                .lock()
                .map_or_else(|_| Vec::new(), |g| g.clone());
            fs::write(dest, &payload).map_err(|source| MultiBoxError::Io {
                context: "mock scp write".into(),
                source,
            })?;
            return Ok(CommandOutput {
                status_code: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
            });
        }
        if program == "/usr/bin/open" || program == "xdg-open" {
            return Ok(CommandOutput {
                status_code: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
            });
        }
        Err(MultiBoxError::InvalidInput(format!(
            "unexpected program '{program}'"
        )))
    }
}

#[test]
fn artifact_ref_remote_pull_probes_controlmaster_verifies_sha256_and_caches() -> TestResult {
    let dir = ScratchDir::new("artifact-pull")?;
    let payload = b"# Build Report\nAll checks green.\n".to_vec();
    let expected_sha = sha256_bytes(&payload);
    // Sanity-check pure-Rust FIPS 180-4 SHA-256 against NIST empty-string & "abc" vectors.
    assert_eq!(
        sha256_bytes(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_bytes(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    let runner = Arc::new(MockRunner::new(false, payload.clone()));
    let mut cfg = PtydConfig::in_dir(dir.path());
    cfg.command_runner = Arc::clone(&runner) as Arc<dyn CommandRunner>;
    let mut svc = PtydService::open(cfg)?;
    let _ = svc
        .boxes_mut()
        .register_box("mini", TransportKind::Ssh, Some("dev@mini".into()))?;

    let art = ArtifactRef {
        artifact_id: "art_report_1".into(),
        path: "/var/tmp/report.md".into(),
        mime_type: "text/markdown".into(),
        byte_len: payload.len() as u64,
        sha256: expected_sha.clone(),
        expires_at_unix_ms: None,
        host_id: Some("mini".into()),
        kind: Some(ArtifactKind::Blob),
        extra: Map::new(),
    };

    // 1. ControlMaster check fails -> fails closed (Unavailable), zero `scp` calls.
    let err_down = svc
        .pull_artifact(&art, None)
        .err()
        .ok_or("expected ControlMasterUnavailable when ssh -O check fails")?;
    assert_eq!(err_down.error_code(), ErrorCode::Unavailable);
    let calls_after_fail = runner.recorded_calls();
    assert_eq!(calls_after_fail.len(), 1);
    assert_eq!(calls_after_fail[0].0, "ssh");
    assert!(calls_after_fail[0]
        .1
        .windows(2)
        .any(|w| w == ["-O", "check"]));

    // 2. ControlMaster succeeds, but remote bytes are tampered -> SHA-256 mismatch rejected, nothing cached.
    runner.set_check_ok(true);
    runner.set_payload(b"tampered-bytes".to_vec());
    let err_tamper = svc
        .pull_artifact(&art, None)
        .err()
        .ok_or("expected ChecksumMismatch on tampered scp output")?;
    assert_eq!(err_tamper.error_code(), ErrorCode::InvalidFrame);
    assert!(svc
        .store()
        .get_cached_artifact("mini", &expected_sha)?
        .is_none());

    // 3. Valid remote pull succeeds, writes 0600 cached file, records `(host_id, sha256)` in ptyd.db.
    runner.set_payload(payload.clone());
    let pulled = svc.pull_artifact(&art, None)?;
    assert!(!pulled.cache_hit);
    assert!(pulled.control_master_checked);
    assert_eq!(fs::read(&pulled.local_path)?, payload);
    let preview = svc.dispatch_action(
        "artifact_open",
        [("path".into(), json!(pulled.local_path))]
            .into_iter()
            .collect(),
    )?;
    assert_eq!(preview["preview"], std::str::from_utf8(&payload)?);
    let mode = fs::symlink_metadata(&pulled.local_path)?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "cached artifact file must be 0600");
    let calls_before_cache_hit = runner.call_count();

    // 4. Second pull of the same `(host_id, sha256)` serves directly from cache with ZERO ssh/scp calls.
    let cached = svc.pull_artifact(&art, None)?;
    assert!(cached.cache_hit);
    assert!(!cached.control_master_checked);
    assert_eq!(cached.local_path, pulled.local_path);
    assert_eq!(
        runner.call_count(),
        calls_before_cache_hit,
        "cache hit must NOT invoke ssh or scp"
    );

    // 5. Path traversal, shell/glob injection, unsafe ssh_target, and expired ArtifactRef fail closed.
    let mut evil = art.clone();
    evil.path = "/var/tmp/../etc/passwd".into();
    let err_trav = svc
        .pull_artifact(&evil, None)
        .err()
        .ok_or("expected InvalidParams on path traversal")?;
    assert_eq!(err_trav.error_code(), ErrorCode::InvalidParams);

    let mut glob_evil = art.clone();
    glob_evil.path = "/var/tmp/report*.md".into();
    glob_evil.sha256 = sha256_bytes(b"different-uncached");
    assert_eq!(
        svc.pull_artifact(&glob_evil, None)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );

    let mut bad_target_art = art.clone();
    bad_target_art.sha256 = sha256_bytes(b"different-uncached-2");
    assert_eq!(
        svc.pull_artifact(&bad_target_art, Some("/etc/passwd"))
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );

    let mut expired_art = art;
    expired_art.expires_at_unix_ms = Some(1);
    assert_eq!(
        svc.pull_artifact(&expired_art, None)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );
    assert_eq!(runner.call_count(), calls_before_cache_hit);

    Ok(())
}

type RotationRecord = (String, String, AuthSwitchTier, Vec<PathBuf>);

struct RecordingAuthHook {
    rotations: Mutex<Vec<RotationRecord>>,
}

impl RecordingAuthHook {
    fn new() -> Self {
        Self {
            rotations: Mutex::new(Vec::new()),
        }
    }

    fn snapshots(&self) -> Vec<RotationRecord> {
        self.rotations
            .lock()
            .map_or_else(|_| Vec::new(), |g| g.clone())
    }
}

impl AuthRotationHook for RecordingAuthHook {
    fn rotate_auth(
        &self,
        provider: &str,
        target_profile: &str,
        tier: AuthSwitchTier,
        handoff_files: &[PathBuf],
    ) -> Result<(), MultiBoxError> {
        if let Ok(mut g) = self.rotations.lock() {
            g.push((
                provider.to_owned(),
                target_profile.to_owned(),
                tier,
                handoff_files.to_vec(),
            ));
        }
        Ok(())
    }
}

#[test]
fn auth_handoff_hook_supports_tier1_instant_and_tier2_tier3_markdown_respawn() -> TestResult {
    let dir = ScratchDir::new("auth-handoff")?;
    let hook = Arc::new(RecordingAuthHook::new());
    let mut cfg = PtydConfig::in_dir(dir.path());
    cfg.auth_hook = Arc::clone(&hook) as Arc<dyn AuthRotationHook>;
    let mut svc = PtydService::open(cfg)?;

    // Spawn a Tier 1 (`gh`) session and a Tier 2 (`claude`) session inside a folder.
    let _ = svc.create_folder("agents", "Agents", 0)?;
    let gh_view = svc.create_session(CreateSessionParams {
        session_id: Some("s-gh".into()),
        title: "gh-session".into(),
        folder_id: Some("agents".into()),
        host_id: None,
        transport: None,
        ssh_target: None,
        program: "/bin/cat".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: Some("gh".into()),
        auth_profile: Some("personal".into()),
        agent_kind: None,
        auth_bindings: Vec::new(),
        spawn_pty: true,
            ..Default::default()
        })?;
    let claude_view = svc.create_session(CreateSessionParams {
        session_id: Some("s-claude".into()),
        title: "claude-session".into(),
        folder_id: Some("agents".into()),
        host_id: None,
        transport: None,
        ssh_target: None,
        program: "/bin/cat".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: Some("claude".into()),
        auth_profile: Some("personal".into()),
        agent_kind: None,
        auth_bindings: Vec::new(),
        spawn_pty: true,
            ..Default::default()
        })?;

    // Seed scrollback in `s-claude` before handoff.
    let _ = svc.send_input("s-claude", b"pre-handoff-context\n")?;
    assert!(wait_until(Duration::from_secs(2), || {
        svc.read_scrollback("s-claude", None)
            .is_ok_and(|b| b.windows(19).any(|w| w == b"pre-handoff-context"))
    }));

    // 1. Tier 1 (`gh`): instant zero-restart switch preserves exact child PID.
    let t1 = svc.execute_auth_handoff("gh", "work", None)?;
    assert_eq!(t1.tier, AuthSwitchTier::Tier1Instant);
    assert_eq!(t1.affected_sessions, vec!["s-gh"]);
    assert!(t1.restarted_sessions.is_empty());
    assert!(t1.handoff_files.is_empty());
    let gh_after = svc.session_view("s-gh")?;
    assert_eq!(gh_after.child_pid, gh_view.child_pid);
    assert_eq!(gh_after.session.auth_profile.as_deref(), Some("work"));

    // 2. Tier 2 (`claude`): prompts handoff Markdown, invokes rotation hook, respawns under new
    // profile, preserves folder + scrollback, and injects resume prompt.
    let t2 = svc.execute_auth_handoff("claude", "work", None)?;
    assert_eq!(t2.tier, AuthSwitchTier::Tier2Handoff);
    assert_eq!(t2.affected_sessions, vec!["s-claude"]);
    assert_eq!(t2.restarted_sessions, vec!["s-claude"]);
    assert_eq!(t2.handoff_files.len(), 1);
    assert!(t2.handoff_files[0].ends_with("handoff-s-claude.md"));

    let claude_after = svc.session_view("s-claude")?;
    assert!(claude_after.live);
    assert_ne!(claude_after.child_pid, claude_view.child_pid);
    assert_eq!(claude_after.session.auth_profile.as_deref(), Some("work"));
    assert_eq!(claude_after.session.folder_id.as_deref(), Some("agents"));

    // Verify both preserved scrollback and post-respawn resume prompt appear in scrollback.
    assert!(wait_until(Duration::from_secs(2), || {
        svc.read_scrollback("s-claude", None).is_ok_and(|b| {
            let s = String::from_utf8_lossy(&b);
            s.contains("pre-handoff-context") && s.contains("Auth profile switched to 'work'")
        })
    }));

    // Verify Tier 3 override invokes the hook with Tier3Handoff.
    let t3 =
        svc.execute_auth_handoff("claude", "enterprise", Some(AuthSwitchTier::Tier3Handoff))?;
    assert_eq!(t3.tier, AuthSwitchTier::Tier3Handoff);

    let recorded = hook.snapshots();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].2, AuthSwitchTier::Tier1Instant);
    assert_eq!(recorded[1].2, AuthSwitchTier::Tier2Handoff);
    assert_eq!(recorded[2].2, AuthSwitchTier::Tier3Handoff);

    // Reject newline/command injection in `target_profile` fail-closed.
    let inject_err = svc
        .execute_auth_handoff("claude", "work\nrm -rf /", None)
        .err()
        .ok_or("expected InvalidParams on newline-injected target_profile")?;
    assert_eq!(inject_err.error_code(), ErrorCode::InvalidParams);

    Ok(())
}

struct FailingAuthHook;

impl AuthRotationHook for FailingAuthHook {
    fn rotate_auth(
        &self,
        _provider: &str,
        _target_profile: &str,
        _tier: AuthSwitchTier,
        _handoff_files: &[PathBuf],
    ) -> Result<(), MultiBoxError> {
        Err(MultiBoxError::AuthHandoffFailed("keychain locked".into()))
    }
}

#[test]
fn regression_state_budget_trimmed_ids_persisted_tail_and_handoff_recovery() -> TestResult {
    let dir = ScratchDir::new("regressions")?;
    let mut cfg = PtydConfig::in_dir(dir.path());
    cfg.auth_hook = Arc::new(FailingAuthHook);
    cfg.handoff_grace_ms = 10;
    let mut svc = PtydService::open(cfg)?;

    // 1. Whitespace-padded folder_id and session_id bind cleanly with zero leaked PTYs.
    let _ = svc.create_folder(" grp-pad ", "Padded Folder", 0)?;
    let padded = svc.create_session(CreateSessionParams {
        session_id: Some(" s-pad ".into()),
        title: "padded".into(),
        folder_id: Some(" grp-pad ".into()),
        host_id: None,
        transport: None,
        ssh_target: None,
        program: "/bin/cat".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: Some("claude".into()),
        auth_profile: Some("personal".into()),
        agent_kind: None,
        auth_bindings: Vec::new(),
        spawn_pty: true,
            ..Default::default()
        })?;
    assert_eq!(padded.session.session_id, "s-pad");
    assert_eq!(padded.session.folder_id.as_deref(), Some("grp-pad"));
    assert!(padded.live);

    // 2. Failed Tier 2 rotation recovers the stopped PTY cleanly instead of leaving it dead.
    assert!(svc.execute_auth_handoff("claude", "work", None).is_err());
    let recovered = svc.session_view("s-pad")?;
    assert!(recovered.live, "failed rotate_auth must recover live PTY");
    assert_eq!(recovered.session.auth_profile.as_deref(), Some("personal"));

    // 3. Non-live persisted session honors `tail_lines` & RPC scrollback caps > 192 KiB.
    let _ = svc.create_session(CreateSessionParams {
        session_id: Some("s-detached".into()),
        title: "detached".into(),
        folder_id: None,
        host_id: None,
        transport: None,
        ssh_target: None,
        program: "/bin/sh".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: None,
        auth_bindings: Vec::new(),
        spawn_pty: false,
            ..Default::default()
        })?;
    let big_scrollback = "line-a\nline-b\nline-c\n".repeat(12_000); // ~252 KiB > 192 KiB RPC cap
    svc.store()
        .save_session_scrollback("s-detached", big_scrollback.as_bytes())?;
    let tail2 = svc.read_scrollback("s-detached", Some(2))?;
    assert_eq!(tail2, b"line-b\nline-c\n");

    let rpc_res = svc.dispatch_action(
        "session_scrollback",
        to_map(json!({ "session_id": "s-detached" }))?,
    )?;
    assert_eq!(rpc_res.get("truncated"), Some(&Value::Bool(true)));
    let returned = rpc_res
        .get("returned_bytes")
        .and_then(Value::as_u64)
        .ok_or("missing returned_bytes")?;
    assert!(returned as usize <= MAX_RPC_SCROLLBACK_BYTES);

    // 4. `build_state_projection` stays strictly <= 4 KiB even with 40 long sessions & boxes.
    for i in 0..40usize {
        let _ = svc.create_session(CreateSessionParams {
            session_id: Some(format!("long-session-identifier-number-{i:03}")),
            title: format!("Very Long Session Title Number {i:03} For Budget Enforcement"),
            folder_id: None,
            host_id: Some(format!("box-{i:02}")),
            transport: Some(TransportKind::Ssh),
            ssh_target: Some(format!("dev@box-{i:02}")),
            program: "/bin/sh".into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
            provider: None,
            auth_profile: None,
            agent_kind: None,
            auth_bindings: Vec::new(),
            spawn_pty: false,
            ..Default::default()
        })?;
    }
    let (_summary, projection) = svc.build_state_projection()?;
    let encoded_len = serde_json::to_vec(&projection)?.len();
    assert!(
        encoded_len <= MAX_STATE_PAYLOAD_BYTES,
        "StateTable projection ({encoded_len} B) exceeded {MAX_STATE_PAYLOAD_BYTES} B cap"
    );

    // 5. BoxLinkTracker rejects wildcard `all` and non-local `local`.
    assert!(svc
        .boxes_mut()
        .register_box("all", TransportKind::Ssh, None)
        .is_err());
    assert!(svc
        .boxes_mut()
        .register_box("local", TransportKind::Ssh, None)
        .is_err());

    Ok(())
}

#[test]
fn agent_profile_pty_log_capture_and_workspace_uri_end_to_end() -> TestResult {
    let scratch = ScratchDir::new("profile-log-ws")?;
    let hub_dir = scratch.path().join("hub");
    let ptyd_dir = scratch.path().join("ptyd");
    let ws_root = scratch.path().join("ws-root");
    let ws_sub = ws_root.join("sub");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&ptyd_dir)?;
    fs::create_dir_all(&ws_sub)?;
    fs::set_permissions(&hub_dir, fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(&ptyd_dir, fs::Permissions::from_mode(0o700))?;
    let sock_path = hub_dir.join("owod.sock");

    let hub_cfg = HubConfig::in_dir(&hub_dir);
    let mut server = HubServer::bind(&sock_path, MicrokernelHub::open(hub_cfg)?)?;

    let mut admin = connect_mux_client(&sock_path, "admin-ws")?;
    // Register `local:app` workspace root in `owo.db` via `config.workspace_set`.
    let _ = admin.call(
        "config.workspace_set",
        to_map(json!({
            "host_id": "local",
            "workspace_id": "app",
            "local_root_path": ws_root.display().to_string(),
        }))?,
    )?;

    let service = PtydService::open(PtydConfig::in_dir(&ptyd_dir))?;
    let mut daemon = PtydDaemon::start(sock_path.clone(), service)?;
    let reg_deadline = Instant::now() + Duration::from_secs(3);
    while !daemon.is_connected() && Instant::now() < reg_deadline {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(daemon.is_connected(), "ptyd failed to register with owod");

    // 1. AgentProfile detection on `session_create`, `session_list`, and `state.publish`.
    let claude_view = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "ses-claude",
                "title": "Claude Agent",
                "program": "/usr/local/bin/claude",
                "args": ["--resume"],
                "spawn_pty": false
            }
        }))?,
    )?;
    assert_eq!(claude_view["agent_profile"], json!("claude"));
    assert_eq!(
        claude_view["agent_capabilities"]["supports_5h_pace"],
        json!(true)
    );
    assert_eq!(
        claude_view["agent_capabilities"]["artifact_storage"],
        json!(ArtifactStorageKind::TranscriptDir)
    );

    // 2. Reject malformed & traversal workspace URIs fail-closed.
    assert!(parse_workspace_uri("local:app/../secret").is_err());
    assert!(parse_workspace_uri("BAD_HOST:app").is_err());
    assert!(parse_workspace_uri("all:app").is_err());
    let bad_uri_res = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "ses-bad-ws",
                "title": "Bad WS",
                "cwd": "local:app/../escape",
                "spawn_pty": true
            }
        }))?,
    );
    assert!(
        bad_uri_res.is_err(),
        "traversal workspace URI must fail closed"
    );

    // 3. Create live PTY with logical workspace URI `local:app/sub` -> resolves late without
    //    storing raw OS path in `SessionView.session.cwd` or leaking it to `owo-log.db`.
    let live_view = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "ses-live-log",
                "title": "Live Shell",
                "program": "/bin/sh",
                "cwd": "local:app/sub",
                "spawn_pty": true
            }
        }))?,
    )?;
    assert_eq!(live_view["agent_profile"], json!("generic_shell"));
    assert_eq!(
        live_view["agent_capabilities"]["supports_ctx"],
        json!(false)
    );
    assert_eq!(live_view["session"]["cwd"], json!("local:app/sub"));

    // Verify `session_list` and `state.get` projection include `agent_profile` & `agent_capabilities`.
    let listed = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_list",
            "arguments": {}
        }))?,
    )?;
    let sessions_arr = listed["sessions"]
        .as_array()
        .ok_or("missing sessions array")?;
    assert!(sessions_arr.iter().any(|s| {
        s["session"]["session_id"] == json!("ses-claude") && s["agent_profile"] == json!("claude")
    }));

    let state_res = admin.call(
        "state.get",
        to_map(json!({
            "service_id": SERVICE_ID,
            "key": "overview"
        }))?,
    )?;
    let state_sessions = state_res["entries"][0]["payload"]["sessions"]
        .as_array()
        .ok_or("missing state.publish sessions")?;
    assert!(state_sessions.iter().any(|s| {
        s["id"] == json!("ses-claude")
            && s["agent_profile"] == json!("claude")
            && s["agent_capabilities"]["supports_ctx"] == json!(true)
    }));

    // Verify PTY actually spawned inside `<ws_root>/sub` using `pwd`.
    let _ = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_send",
            "arguments": {
                "session_id": "ses-live-log",
                "input": "basename \"$PWD\"\n"
            }
        }))?,
    )?;

    // 4. Send input containing ANSI + simulated secrets via `session_send` and `stream.open`.
    let _ = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_send",
            "arguments": {
                "session_id": "ses-live-log",
                "input": "printf '\\033[31mOUT_MARKER Bearer tok_1234567890 sk-testsecret987654321\\033[0m\\n'\n"
            }
        }))?,
    )?;

    let mut viewer = connect_mux_client(&sock_path, "viewer-log")?;
    let open_res = viewer.call(
        "stream.open",
        to_map(json!({
            "service_id": SERVICE_ID,
            "purpose": "pty.ses-live-log",
            "transports": ["fd"],
            "fd_kind": "socket"
        }))?,
    )?;
    let stream_res: StreamOpenResult = serde_json::from_value(Value::Object(open_res))?;
    assert_eq!(stream_res.transport, StreamTransport::Fd);
    let viewer_ctl = viewer.into_inner();
    let mut tag = [0u8; 4];
    let (n, fd) = recv_stream_fd(viewer_ctl.as_raw_fd(), &mut tag, StreamFdKind::Socket)?;
    assert_eq!(n, 4);
    assert_eq!(u32::from_be_bytes(tag), stream_res.stream_id);
    let mut pty_sock = UnixStream::from(fd);
    pty_sock.set_write_timeout(Some(Duration::from_secs(2)))?;
    pty_sock.write_all(b"echo STREAM_IN_MARKER sk-viewerkey987654321\n")?;
    pty_sock.flush()?;

    // 5. Verify resolved workspace subdir via ScrollbackRing (which owns raw replay), and verify
    // `owo-log.db` receives semantic `event` records with ZERO raw `pty_out`/`pty_in` chunks or
    // secret/path leaks (#314, #315).
    let scroll_deadline = Instant::now() + Duration::from_secs(4);
    let mut saw_sub_dir = false;
    while Instant::now() < scroll_deadline && !saw_sub_dir {
        let sb = admin.call(
            "service.call",
            to_map(json!({
                "service_id": SERVICE_ID,
                "action": "session_scrollback",
                "arguments": { "session_id": "ses-live-log", "strip_ansi": true }
            }))?,
        )?;
        if sb["text"].as_str().is_some_and(|t| t.contains("sub")) {
            saw_sub_dir = true;
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    assert!(
        saw_sub_dir,
        "expected PTY to spawn inside resolved workspace subdirectory 'sub'"
    );

    let log_deadline = Instant::now() + Duration::from_secs(4);
    let mut saw_semantic_activity = false;
    let ws_root_str = ws_root.display().to_string();

    while Instant::now() < log_deadline && !saw_semantic_activity {
        let log_res = admin.call(
            "log.query",
            to_map(json!({
                "service": SERVICE_ID,
                "session_id": "ses-live-log",
                "limit": 200
            }))?,
        )?;
        if let Some(records) = log_res.get("records").and_then(Value::as_array) {
            for rec in records {
                let kind = rec["kind"].as_str().unwrap_or("");
                let msg = rec["message"].as_str().unwrap_or("");
                assert!(
                    !msg.contains("tok_1234567890")
                        && !msg.contains("sk-testsecret987654321")
                        && !msg.contains("sk-viewerkey987654321"),
                    "raw secret leaked into owo-log.db ({kind}): {msg}"
                );
                assert!(
                    !msg.contains('\x1b'),
                    "raw ANSI escape leaked into owo-log.db ({kind}): {msg:?}"
                );
                assert!(
                    !msg.contains(&ws_root_str),
                    "raw OS workspace root leaked into owo-log.db ({kind}): {msg}"
                );
                assert_ne!(kind, "pty_in", "ptyd must never log input: {msg}");
                assert_ne!(kind, "pty_out", "ptyd must never flood raw pty_out: {msg}");
                if kind == "event" && msg == "agent_state" {
                    saw_semantic_activity = true;
                }
            }
        }
        thread::sleep(Duration::from_millis(40));
    }

    assert!(
        saw_semantic_activity,
        "expected semantic agent_state event record in owo-log.db"
    );

    drop(pty_sock);
    drop(viewer_ctl);
    drop(admin);
    daemon.stop();
    server.stop();
    Ok(())
}

#[test]
fn pty_log_bounded_queue_never_blocks_when_owod_disconnected() -> TestResult {
    let scratch = ScratchDir::new("bounded-log-q")?;
    let mut resolver = MapWorkspaceResolver::new();
    resolver.insert("local", "scratch", scratch.path());

    let mut cfg = PtydConfig::in_dir(scratch.path());
    cfg.log_queue_capacity = 4;
    cfg.workspace_resolver = Arc::new(resolver);

    let mut svc = PtydService::open(cfg)?;
    let view = svc.create_session(CreateSessionParams {
        session_id: Some("ses-offline-q".into()),
        title: "Offline Queue Test".into(),
        folder_id: None,
        host_id: None,
        transport: None,
        ssh_target: None,
        program: "/bin/sh".into(),
        args: Vec::new(),
        cwd: Some("local:scratch".into()),
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: None,
        auth_bindings: Vec::new(),
        spawn_pty: true,
            ..Default::default()
        })?;
    assert!(view.live);
    assert_eq!(view.session.cwd.as_deref(), Some("local:scratch"));

    // 1. Burst 40 plain output lines: semantic event extraction must NOT flood the queue
    //    (at most 1 `agent_state` event emitted, zero raw `pty_out`).
    let started = Instant::now();
    for i in 0..40u32 {
        let line = format!("echo line-{i}\n");
        let _ = svc.send_input("ses-offline-q", line.as_bytes())?;
    }
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "PTY I/O must never block when bounded log queue is full and owod is disconnected"
    );

    assert!(wait_until(Duration::from_secs(2), || {
        svc.read_scrollback("ses-offline-q", None)
            .is_ok_and(|b| String::from_utf8_lossy(&b).contains("line-39"))
    }));
    let burst_events = svc.drain_pty_logs(16);
    assert!(
        burst_events.len() <= 1,
        "40 echo lines must emit at most 1 semantic event, got {}",
        burst_events.len()
    );
    assert!(burst_events
        .iter()
        .all(|e| e.direction.as_log_kind() == "event"));

    // 2. Overflow the capacity=4 bounded queue with >4 distinct OSC 133 command events while
    //    disconnected: PTY I/O must never block and the queue retains at most capacity=4.
    let _ = svc.send_input(
        "ses-offline-q",
        b"printf '\\033]133;D;0\\007\\033]133;D;1\\007\\033]133;D;2\\007\\033]133;D;3\\007\\033]133;D;4\\007\\033]133;D;5\\007'; echo OSC_DONE\n",
    )?;
    // The PTY echoes the input line, which already contains `OSC_DONE`. Wait for the
    // command's own `echo OSC_DONE` output so OSC 133 events have been extracted.
    assert!(wait_until(Duration::from_secs(2), || {
        svc.read_scrollback("ses-offline-q", None)
            .is_ok_and(|b| String::from_utf8_lossy(&b).matches("OSC_DONE").count() >= 2)
    }));
    let drained = svc.drain_pty_logs(16);
    assert_eq!(
        drained.len(),
        4,
        "bounded queue should retain at most capacity=4 semantic events while disconnected"
    );

    let _ = svc.close_session("ses-offline-q")?;
    Ok(())
}

#[test]
fn live_owod_ptyd_auth_handoff_auto_wires_owod_rotation_hook_and_injects_env() -> TestResult {
    let scratch = ScratchDir::new("ptyd-live-auth-hook")?;
    let sock_path = scratch.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(scratch.path()))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    // Register a mock `auth` product on `owod` serving `auth.list` with a target `config_dir`.
    let auth_list_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let auth_calls_clone = Arc::clone(&auth_list_calls);
    let auth_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let auth_stop_clone = Arc::clone(&auth_stop);
    let auth_sock = sock_path.clone();
    let target_cfg_dir = scratch.path().join("claude-work-cfg");
    let target_cfg_str = target_cfg_dir.display().to_string();
    let target_cfg_for_thread = target_cfg_str.clone();
    let auth_handle = thread::spawn(move || -> Result<(), String> {
        let mut client =
            CtlClient::connect(&auth_sock, Duration::from_secs(2)).map_err(|e| e.to_string())?;
        let hello = HelloParams {
            protocol: PROTOCOL_NAME.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: PROTOCOL_VERSION,
            spec_version: None,
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Product,
            client: ClientIdentity {
                instance_id: "mock-auth-for-ptyd".to_owned(),
                version: "2.0.0".to_owned(),
                pid: std::process::id(),
                service_id: Some("auth".to_owned()),
            },
            capabilities: vec!["state".to_owned()],
            features: Vec::new(),
            required_features: Vec::new(),
        };
        let _ = client.handshake(&hello).map_err(|e| e.to_string())?;
        let reg = json!({
            "service_id": "auth",
            "version": "2.0.0",
            "pid": std::process::id(),
            "capabilities": ["state"],
            "abilities": {
                "commands": [{
                    "name": "auth.list",
                    "description": "mock auth list",
                    "input_schema": { "type": "object" },
                    "output_schema": { "type": "object" },
                    "risk_tier": "read_only",
                    "requires_approval": false,
                    "async_job": false,
                    "idempotent": true,
                    "deprecated": false
                }],
                "events": [],
                "surfaces": [],
                "macro_layers": []
            }
        });
        let _ = client
            .call(
                "service.register",
                reg.as_object().cloned().ok_or_else(|| "reg".to_owned())?,
            )
            .map_err(|e| e.to_string())?;
        let mut s = client.into_inner();
        let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
        while !auth_stop_clone.load(std::sync::atomic::Ordering::Acquire) {
            match owo_ctl::read_frame(&mut s, MAX_FRAME_BYTES) {
                Ok(owo_ctl::Envelope::Req { id, method, params }) if method == "service.call" => {
                    if params.get("action").and_then(Value::as_str) == Some("list") {
                        auth_calls_clone.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    }
                    let res = json!({
                        "host_id": "local",
                        "enabled_providers": ["claude"],
                        "switch_confirm": true,
                        "profiles": [{
                            "host_id": "local",
                            "provider": "claude",
                            "tier": "tier2_resume",
                            "profile": "team-pro",
                            "account_label": "claude-team",
                            "status": "fresh",
                            "config_dir": target_cfg_for_thread,
                            "has_credential": true,
                            "is_active": true,
                            "updated_at_unix_ms": 1
                        }],
                        "tunnels": [],
                        "pending_handoffs": []
                    });
                    let _ = owo_ctl::write_frame(
                        &mut s,
                        &owo_ctl::Envelope::ResOk {
                            id,
                            result: res.as_object().cloned().unwrap_or_default(),
                        },
                        MAX_FRAME_BYTES,
                    );
                }
                Ok(owo_ctl::Envelope::Ping { ts_ms }) => {
                    let _ = owo_ctl::write_frame(
                        &mut s,
                        &owo_ctl::Envelope::Pong { ts_ms },
                        MAX_FRAME_BYTES,
                    );
                }
                Ok(_) => {}
                Err(_) => continue,
            }
        }
        Ok(())
    });

    thread::sleep(Duration::from_millis(80));

    // Start `PtydDaemon` with default `PtydConfig::in_dir` (`NoopAuthRotationHook`), proving
    // `PtydDaemon::start` automatically replaces it with `OwodAuthRotationHook`.
    let mut cfg = PtydConfig::in_dir(scratch.path());
    cfg.handoff_grace_ms = 20;
    let svc = PtydService::open(cfg)?;
    let mut daemon = PtydDaemon::start(sock_path.clone(), svc)?;
    assert!(wait_until(Duration::from_secs(3), || daemon.is_connected()));

    let mut admin = connect_mux_client(&sock_path, "ptyd-handoff-admin")?;
    let _ = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "s-claude-live",
                "title": "Claude Live",
                "program": "/bin/sh",
                "args": ["-c", "echo CFG=$CLAUDE_CONFIG_DIR PROF=$OWO_AUTH_PROFILE; cat"],
                "provider": "claude",
                "auth_profile": "personal",
                "spawn_pty": true
            }
        }))?,
    )?;

    // Invoke `ptyd.auth_handoff` using `owo-authd`'s `tier2_resume` wire string.
    let handoff_res = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "auth_handoff",
            "arguments": {
                "provider": "claude",
                "target_profile": "team-pro",
                "tier": "tier2_resume"
            }
        }))?,
    )?;
    assert_eq!(
        handoff_res
            .get("restarted_sessions")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    assert!(
        auth_list_calls.load(std::sync::atomic::Ordering::Acquire) >= 1,
        "OwodAuthRotationHook must query owo-authd auth.list instead of silently no-oping"
    );

    // Verify respawned PTY received `CLAUDE_CONFIG_DIR` resolved from `owo-authd` and updated `OWO_AUTH_PROFILE`.
    let expected_env = format!("CFG={target_cfg_str} PROF=team-pro");
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_env = false;
    while Instant::now() < deadline {
        let got = admin
            .call(
                "service.call",
                to_map(json!({
                    "service_id": SERVICE_ID,
                    "action": "session_scrollback",
                    "arguments": { "session_id": "s-claude-live" }
                }))
                .unwrap_or_default(),
            )
            .ok()
            .and_then(|r| r.get("text").and_then(Value::as_str).map(str::to_owned));
        if got.is_some_and(|text| text.contains(&expected_env)) {
            saw_env = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        saw_env,
        "expected respawned PTY scrollback to include '{expected_env}'"
    );

    // Verify `StateTable` projection updated cleanly.
    let state = admin.call(
        "state.get",
        to_map(json!({ "service_id": SERVICE_ID, "key": "overview" }))?,
    )?;
    assert_eq!(
        state
            .get("entries")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|e| e.get("payload"))
            .and_then(|p| p.get("live_pty_count"))
            .and_then(Value::as_u64),
        Some(1)
    );

    auth_stop.store(true, std::sync::atomic::Ordering::Release);
    daemon.stop();
    server.stop();
    let _ = auth_handle.join();
    Ok(())
}

#[test]
fn issue_150_control_path_enforces_sun_len_and_manifest_budget() -> TestResult {
    // Default SSH control dir resolves to a short hardened 0700 path under temp dir.
    let ctl_dir = default_ssh_control_dir()?;
    let meta = fs::symlink_metadata(&ctl_dir)?;
    assert!(meta.is_dir());
    assert_eq!(meta.permissions().mode() & 0o777, 0o700);
    assert!(validate_control_path_str(&ctl_dir.join("%C")).is_ok());

    // Exact SUN_LEN - 1 boundary: 62-byte dir + "/%C" => 62 + 1 + 40 = 103 bytes (allowed).
    let dir_62 = format!("/{}", "a".repeat(61));
    assert_eq!(dir_62.len(), 62);
    let ok_path = PathBuf::from(&dir_62).join("%C");
    assert!(validate_control_path_str(&ok_path).is_ok());

    // 63-byte dir + "/%C" => 63 + 1 + 40 = 104 bytes (exceeds macOS SUN_LEN - 1 = 103).
    let dir_63 = format!("/{}", "a".repeat(62));
    assert_eq!(dir_63.len(), 63);
    let too_long_path = PathBuf::from(&dir_63).join("%C");
    let err = validate_control_path_str(&too_long_path)
        .err()
        .ok_or("expected SUN_LEN rejection")?;
    assert_eq!(err.error_code(), ErrorCode::InvalidParams);

    // Literal 104-byte path (without %C) also fails closed.
    let literal_104 = PathBuf::from(format!("/{}", "b".repeat(MAX_SSH_CONTROL_PATH_BYTES)));
    assert_eq!(literal_104.to_string_lossy().len(), 104);
    assert!(validate_control_path_str(&literal_104).is_err());

    // RegisterParams with build_ability_manifest stays strictly < 8 KiB Darwin AF_UNIX sendspace.
    let manifest_bytes = serde_json::to_vec(&build_ability_manifest())?;
    assert!(
        manifest_bytes.len() < 8_192,
        "manifest bytes ({}) must stay under 8 KiB",
        manifest_bytes.len()
    );

    Ok(())
}

struct RecordingRunner {
    check_ok: Mutex<bool>,
    scp_ok: Mutex<bool>,
    calls: Mutex<Vec<(String, Vec<String>)>>,
}

impl RecordingRunner {
    fn new(check_ok: bool, scp_ok: bool) -> Self {
        Self {
            check_ok: Mutex::new(check_ok),
            scp_ok: Mutex::new(scp_ok),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(String, Vec<String>)> {
        self.calls.lock().map_or_else(|_| Vec::new(), |g| g.clone())
    }
}

impl CommandRunner for RecordingRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, MultiBoxError> {
        if let Ok(mut g) = self.calls.lock() {
            g.push((program.to_owned(), args.to_vec()));
        }
        if program == "ssh" && args.iter().any(|a| a == "check") {
            let ok = self.check_ok.lock().is_ok_and(|g| *g);
            return Ok(CommandOutput {
                status_code: if ok { 0 } else { 255 },
                stdout: Vec::new(),
                stderr: if ok {
                    Vec::new()
                } else {
                    b"Control socket connect failed".to_vec()
                },
            });
        }
        if program == "ssh" && args.iter().any(|a| a == "exit") {
            return Ok(CommandOutput {
                status_code: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
            });
        }
        if program == "scp" {
            let ok = self.scp_ok.lock().is_ok_and(|g| *g);
            return Ok(CommandOutput {
                status_code: if ok { 0 } else { 1 },
                stdout: Vec::new(),
                stderr: if ok {
                    Vec::new()
                } else {
                    b"scp transfer failed".to_vec()
                },
            });
        }
        Ok(CommandOutput {
            status_code: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }
}

#[test]
fn issue_150_reconnect_clears_stale_controlmaster_and_handles_ssm() -> TestResult {
    let dir = ScratchDir::new("reconn150")?;
    let ctl_dir = PathBuf::from(format!("/tmp/oc150r-{}", std::process::id()));
    let _ = fs::remove_dir_all(&ctl_dir);
    fs::create_dir_all(&ctl_dir)?;
    fs::set_permissions(&ctl_dir, fs::Permissions::from_mode(0o700))?;

    // Plant a dead/stale Unix socket inside `ctl_dir` (bound then listener dropped -> ECONNREFUSED).
    let stale_sock = ctl_dir.join("stale-dead-ctl");
    {
        let _listener = UnixListener::bind(&stale_sock)?;
    }
    assert!(stale_sock.exists());

    let runner = Arc::new(RecordingRunner::new(false, true));
    let mut cfg = PtydConfig::in_dir(dir.path());
    cfg.ssh_control_dir = ctl_dir.clone();
    cfg.command_runner = Arc::clone(&runner) as Arc<dyn CommandRunner>;
    let mut svc = PtydService::open(cfg)?;

    let _ = svc
        .boxes_mut()
        .register_box("mini", TransportKind::Ssh, Some("dev@mini".into()))?;

    // 1. Failing SSH reconnect runs `ssh -O check`, then `ssh -O exit`, removes stale socket, and marks Disconnected.
    let snap = svc.reconnect_box("mini")?;
    assert_eq!(snap.link_state, LinkState::Disconnected);
    assert!(
        !stale_sock.exists(),
        "stale unconnectable ControlMaster socket must be removed on failed reconnect"
    );
    let calls = runner.calls();
    assert_eq!(calls.len(), 2, "expected check + exit calls");
    assert_eq!(calls[0].0, "ssh");
    assert!(calls[0].1.windows(2).any(|w| w == ["-O", "check"]));
    assert_eq!(calls[1].0, "ssh");
    assert!(calls[1].1.windows(2).any(|w| w == ["-O", "exit"]));
    assert!(calls[1].1.iter().any(|a| a == "dev@mini"));

    // 2. SSM box with no live PTY transitions cleanly out of Reconnecting -> Disconnected (never stuck).
    let _ = svc.boxes_mut().register_box(
        "ssm-box",
        TransportKind::Ssm,
        Some("i-0123456789abcdef0".into()),
    )?;
    let ssm_disconnected = svc.reconnect_box("ssm-box")?;
    assert_eq!(ssm_disconnected.link_state, LinkState::Disconnected);

    // 3. SSM box with a live PTY session transitions cleanly out of Reconnecting -> Connected.
    let _ = svc.create_session(CreateSessionParams {
        session_id: Some("ssm-live".into()),
        title: "SSM Shell".into(),
        folder_id: None,
        host_id: Some("ssm-box".into()),
        transport: Some(TransportKind::Ssm),
        ssh_target: Some("i-0123456789abcdef0".into()),
        program: "/bin/cat".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: None,
        auth_bindings: Vec::new(),
        spawn_pty: true,
            ..Default::default()
        })?;
    let ssm_connected = svc.reconnect_box("ssm-box")?;
    assert_eq!(ssm_connected.link_state, LinkState::Connected);

    let _ = fs::remove_dir_all(&ctl_dir);
    Ok(())
}

#[test]
fn issue_150_file_push_probes_controlmaster_runs_hardened_scp_and_rejects_unsafe_inputs(
) -> TestResult {
    let dir = ScratchDir::new("push150")?;
    let ctl_dir = PathBuf::from(format!("/tmp/oc150p-{}", std::process::id()));
    let _ = fs::remove_dir_all(&ctl_dir);
    fs::create_dir_all(&ctl_dir)?;
    fs::set_permissions(&ctl_dir, fs::Permissions::from_mode(0o700))?;

    let runner = Arc::new(RecordingRunner::new(true, true));
    let mut cfg = PtydConfig::in_dir(dir.path());
    cfg.ssh_control_dir = ctl_dir.clone();
    cfg.command_runner = Arc::clone(&runner) as Arc<dyn CommandRunner>;
    let mut svc = PtydService::open(cfg)?;
    let _ = svc
        .boxes_mut()
        .register_box("mini", TransportKind::Ssh, Some("dev@mini".into()))?;

    // Valid local regular file with spaces/special chars in filename.
    let upload_file = dir.path().join("my report (1).txt");
    fs::write(&upload_file, b"hello remote box")?;

    let out = svc.dispatch_action(
        "file_push",
        to_map(json!({
            "host_id": "mini",
            "local_path": upload_file.to_string_lossy(),
        }))?,
    )?;
    assert_eq!(
        out.get("remote_path").and_then(Value::as_str),
        Some("/tmp/my_report__1_.txt")
    );
    assert_eq!(out.get("byte_len").and_then(Value::as_u64), Some(16));
    assert_eq!(
        out.get("control_master_checked").and_then(Value::as_bool),
        Some(true)
    );

    let calls = runner.calls();
    assert_eq!(calls.len(), 2, "expected ssh -O check followed by scp");
    assert_eq!(calls[0].0, "ssh");
    assert!(calls[0].1.windows(2).any(|w| w == ["-O", "check"]));
    assert_eq!(calls[1].0, "scp");
    let scp_args = &calls[1].1;
    assert!(scp_args.iter().any(|a| a == "-s"));
    assert!(scp_args.iter().any(|a| a == "ControlMaster=no"));
    assert!(scp_args.iter().any(|a| a == "BatchMode=yes"));
    assert!(scp_args.iter().any(|a| a == "ForwardAgent=no"));
    assert!(scp_args
        .iter()
        .any(|a| a == &format!("ControlPath={}/%C", ctl_dir.display())));
    let sep_pos = scp_args
        .iter()
        .position(|a| a == "--")
        .ok_or("missing -- separator in scp argv")?;
    assert_eq!(scp_args[sep_pos + 1], upload_file.to_string_lossy());
    assert_eq!(scp_args[sep_pos + 2], "dev@mini:/tmp/my_report__1_.txt");

    let count_after_ok = runner.calls().len();

    // Fail-closed security checks: symlink, directory, traversal, relative path, remote traversal, local host.
    let link_path = dir.path().join("evil-link.txt");
    symlink(&upload_file, &link_path)?;
    assert!(svc.push_file("mini", &link_path, None, None).is_err());

    assert!(svc.push_file("mini", dir.path(), None, None).is_err());

    let traversal_local = dir.path().join("..").join("my report (1).txt");
    assert!(svc.push_file("mini", &traversal_local, None, None).is_err());

    assert!(svc
        .push_file("mini", Path::new("relative/file.txt"), None, None)
        .is_err());

    assert!(svc
        .push_file("mini", &upload_file, Some("/tmp/../etc/passwd"), None)
        .is_err());

    assert!(svc
        .push_file("mini", &upload_file, Some("/tmp/bad;rm -rf /"), None)
        .is_err());

    assert!(svc.push_file("local", &upload_file, None, None).is_err());

    assert_eq!(
        runner.calls().len(),
        count_after_ok,
        "fail-closed rejections must never invoke ssh or scp"
    );

    let _ = fs::remove_dir_all(&ctl_dir);
    Ok(())
}

#[test]
fn ticket_243_scrollback_strip_ansi_overview_folders_auto_folder_id_and_manifest_budget(
) -> TestResult {
    let dir = ScratchDir::new("t243")?;
    let mut svc = PtydService::open(PtydConfig::in_dir(dir.path()))?;

    // 1. Auto-generated folder_id when omitted (including collision avoidance on duplicate names).
    let f1 = svc.dispatch_action(
        "folder_create",
        to_map(json!({ "name": "Backend Ops", "sort_order": 1 }))?,
    )?;
    let f1_id = f1
        .get("folder_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("missing auto-generated folder_id for first folder")?
        .to_owned();
    assert_eq!(f1.get("name").and_then(Value::as_str), Some("Backend Ops"));
    assert_eq!(f1.get("sort_order").and_then(Value::as_i64), Some(1));

    let f2 = svc.dispatch_action(
        "folder_create",
        to_map(json!({ "name": "Backend Ops", "sort_order": 2 }))?,
    )?;
    let f2_id = f2
        .get("folder_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("missing auto-generated folder_id for second folder")?
        .to_owned();
    assert_ne!(f1_id, f2_id, "auto-generated folder IDs must be unique");

    // 2. `build_state_projection` includes bounded `folders: [{ folder_id, name, sort_order }]`.
    let (_summary, overview) = svc.build_state_projection()?;
    let overview_bytes = serde_json::to_vec(&overview)?;
    assert!(overview_bytes.len() <= owo_ctl::MAX_STATE_PAYLOAD_BYTES);
    let folders_arr = overview
        .get("folders")
        .and_then(Value::as_array)
        .ok_or("overview projection must include folders array")?;
    assert_eq!(folders_arr.len(), 2);
    assert_eq!(
        folders_arr[0].get("folder_id").and_then(Value::as_str),
        Some(f1_id.as_str())
    );
    assert_eq!(
        folders_arr[0].get("name").and_then(Value::as_str),
        Some("Backend Ops")
    );
    assert_eq!(
        folders_arr[0].get("sort_order").and_then(Value::as_i64),
        Some(1)
    );

    // 3. `session_scrollback` supports optional `strip_ansi` (default false).
    let _ = svc.dispatch_action(
        "session_create",
        to_map(json!({
            "session_id": "s-ansi",
            "title": "ansi-check",
            "folder_id": f1_id,
            "spawn_pty": false
        }))?,
    )?;
    let raw_ansi = "\x1b[32;1mPASS\x1b[0m \x1b]0;Window Title\x07hello plain\n";
    svc.store()
        .save_session_scrollback("s-ansi", raw_ansi.as_bytes())?;

    let raw_res = svc.dispatch_action(
        "session_scrollback",
        to_map(json!({ "session_id": "s-ansi" }))?,
    )?;
    assert_eq!(raw_res.get("text").and_then(Value::as_str), Some(raw_ansi));

    let clean_res = svc.dispatch_action(
        "session_scrollback",
        to_map(json!({ "session_id": "s-ansi", "strip_ansi": true }))?,
    )?;
    assert_eq!(
        clean_res.get("text").and_then(Value::as_str),
        Some("PASS hello plain\n")
    );

    // 4. Manifest exposes `strip_ansi`, `cwd`/`args`/`spawn_pty`, optional `folder_id`,
    //    and the full `service.register` frame stays strictly < 8 KiB.
    let manifest = build_ability_manifest();
    let create_cmd = manifest
        .commands
        .iter()
        .find(|c| c.name == "ptyd.session_create")
        .ok_or("missing ptyd.session_create")?;
    let create_props = create_cmd
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
        .ok_or("missing session_create properties")?;
    assert!(create_props.contains_key("cwd"));
    assert!(create_props.contains_key("args"));
    assert!(create_props.contains_key("spawn_pty"));

    let scroll_cmd = manifest
        .commands
        .iter()
        .find(|c| c.name == "ptyd.session_scrollback")
        .ok_or("missing ptyd.session_scrollback")?;
    let scroll_props = scroll_cmd
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
        .ok_or("missing session_scrollback properties")?;
    assert!(scroll_props.contains_key("strip_ansi"));

    let folder_cmd = manifest
        .commands
        .iter()
        .find(|c| c.name == "ptyd.folder_create")
        .ok_or("missing ptyd.folder_create")?;
    let folder_req = folder_cmd
        .input_schema
        .get("required")
        .and_then(Value::as_array)
        .ok_or("missing folder_create required")?;
    assert_eq!(folder_req, &vec![Value::String("name".to_owned())]);

    let reg = owo_ctl::RegisterParams {
        service_id: "ptyd".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        pid: std::process::id(),
        host_id: None,
        capabilities: vec!["state".to_owned(), "streams".to_owned()],
        abilities: manifest,
        extra: Map::new(),
    };
    let reg_map = match serde_json::to_value(&reg)? {
        Value::Object(m) => m,
        _ => return Err("register params must serialize as object".into()),
    };
    let reg_env = owo_ctl::Envelope::Req {
        id: 1,
        method: "service.register".to_owned(),
        params: reg_map,
    };
    let reg_frame_len = serde_json::to_vec(&reg_env)?.len() + owo_ctl::FRAME_HEADER_LEN;
    assert!(
        reg_frame_len < 8_192,
        "full service.register wire frame ({reg_frame_len} B) must stay strictly < 8 KiB"
    );

    // 5. Many long folders still stay bounded <= MAX_STATE_PAYLOAD_BYTES.
    for idx in 0..80 {
        let _ = svc.dispatch_action(
            "folder_create",
            to_map(json!({
                "name": format!("Long Folder Name Number {idx} With Extra Padding"),
                "sort_order": idx
            }))?,
        )?;
    }
    let (_summary2, bounded_overview) = svc.build_state_projection()?;
    let bounded_len = serde_json::to_vec(&bounded_overview)?.len();
    assert!(
        bounded_len <= owo_ctl::MAX_STATE_PAYLOAD_BYTES,
        "bounded overview ({bounded_len} B) exceeded MAX_STATE_PAYLOAD_BYTES"
    );
    Ok(())
}

#[test]
fn session_preset_owner_round_trip() -> TestResult {
    let dir = ScratchDir::new("presets")?;
    let mut svc = PtydService::open(PtydConfig::in_dir(dir.path()))?;
    let call = |svc: &mut PtydService, args: Value| {
        svc.dispatch_action("preset", args.as_object().cloned().unwrap_or_default())
    };
    let mut preset = json!({"name":"Review","id":"review","command":"/bin/echo","args":["hello world","two"],
        "workspace_mode":{"new_folder":{"parent_dir":dir.path(),"prefix":"review"}}});
    assert_eq!(call(&mut svc, json!({"op":"list"}))?["presets"], json!([]));
    call(&mut svc, json!({"op":"upsert","preset":preset}))?;
    preset["name"] = json!("Review 2");
    call(&mut svc, json!({"op":"upsert","preset":preset}))?;
    let mut bad = preset.clone();
    bad["command"] = json!("");
    assert!(call(&mut svc, json!({"op":"upsert","preset":bad})).is_err());
    drop(svc);
    let mut svc = PtydService::open(PtydConfig::in_dir(dir.path()))?;
    assert_eq!(
        call(&mut svc, json!({"op":"get","id":"review"}))?["preset"]["name"],
        "Review 2"
    );
    let count = || -> std::io::Result<usize> {
        Ok(std::fs::read_dir(dir.path())?
            .filter_map(Result::ok)
            .filter(|p| p.file_name().to_string_lossy().starts_with("review-"))
            .count())
    };
    assert_eq!(count()?, 0);
    let create = to_map(
        json!({"session_id":"review-session","title":"Review 2","preset_id":"review","spawn_pty":false}),
    )?;
    svc.dispatch_action("session_create", create.clone())?;
    assert_eq!(count()?, 1);
    assert!(svc.dispatch_action("session_create", create).is_err());
    assert_eq!(count()?, 1);
    call(&mut svc, json!({"op":"remove","id":"review"}))?;
    assert!(call(&mut svc, json!({"op":"get","id":"review"})).is_err());
    assert!(
        build_ability_manifest()
            .commands
            .iter()
            .any(|c| c.name == "ptyd.preset")
    );
    Ok(())
}

#[test]
fn session_preset_cli_mcp_live_parity() -> TestResult {
    use owo_cli::{
        mcp::McpServer,
        rpc_client::{RpcClient, parse_cli_arguments},
    };
    let dir = ScratchDir::new("preset-rpc")?;
    let socket = dir.path().join("owod.sock");
    let data = dir.path().join("ptyd");
    let hub = dir.path().join("hub");
    fs::create_dir_all(&data)?;
    fs::create_dir_all(&hub)?;
    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&hub))?)?;
    let mut daemon = PtydDaemon::start(
        socket.clone(),
        PtydService::open(PtydConfig::in_dir(&data))?,
    )?;
    assert!(
        wait_until(Duration::from_secs(3), || daemon.is_connected()),
        "{:?}",
        daemon.last_error()
    );
    let mut cli = RpcClient::connect(&socket, Duration::from_secs(2))?;
    let mut mcp = McpServer::new(RpcClient::connect(&socket, Duration::from_secs(2))?);
    let saved = json!({"op":"upsert","preset":{"id":"example","name":"Sample","command":"/bin/sh","args":["-c", "printf '%s' \"$1\" > result; exec /bin/cat", "sample", "hello world"]}});
    let args = parse_cli_arguments(&["--json".to_owned(), saved.to_string()])?;
    let stored = cli.dispatch_dynamic("ptyd", "preset", args, None)?;
    assert_eq!(stored["presets"][0]["name"], "Sample");
    let reply = mcp.handle_json_rpc(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"owo_ptyd_session_create","arguments":{"preset_id":"example","title":"Example","cwd":data,"session_id":"one-launch"}}})).ok_or("MCP response missing")?;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert!(wait_until(Duration::from_secs(3), || fs::read_to_string(
        data.join("result")
    )
    .is_ok_and(|s| s == "hello world")));
    let sessions = cli.dispatch_dynamic("ptyd", "session_list", Map::new(), None)?;
    assert_eq!(sessions["sessions"].as_array().ok_or("sessions")?.len(), 1);
    let reply = mcp
        .handle_json_rpc(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"owo_ptyd_preset","arguments":{"op":"remove","id":"example"}}}))
        .ok_or("MCP response missing")?;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let listed = cli.dispatch_dynamic("ptyd", "preset", to_map(json!({"op":"list"}))?, None)?;
    assert_eq!(listed["presets"], json!([]));
    cli.dispatch_dynamic(
        "ptyd",
        "session_close",
        to_map(json!({"session_id":"one-launch"}))?,
        None,
    )?;
    daemon.stop();
    Ok(())
}

#[test]
fn artifact_owner_limits_scope_and_opens_text() -> TestResult {
    let root = ScratchDir::new("artifact-owner")?;
    let mut svc = PtydService::open(PtydConfig::in_dir(root.path()))?;
    let dir = root.path().join("artifacts");
    std::fs::create_dir(&dir)?;
    let file = dir.join("test.md");
    std::fs::write(&file, "on device")?;
    let alias = dir.join("alias.md");
    std::os::unix::fs::symlink(&file, &alias)?;
    let files = svc.dispatch_action("artifact_list", Default::default())?;
    assert_eq!(files["files"].as_array().ok_or("files")?.len(), 1);
    assert_eq!(files["files"][0]["path"], json!(file));
    let open = |svc: &mut PtydService, path: Value| {
        svc.dispatch_action(
            "artifact_open",
            [("path".into(), path)].into_iter().collect(),
        )
    };
    let reply = open(&mut svc, json!(file))?;
    assert_eq!(reply["preview"], "on device");
    assert_eq!(reply["opened"], false);
    for path in [
        json!(alias),
        json!("relative.md"),
        json!(root.path().join("ptyd.db")),
        json!(dir.join("../artifacts/test.md")),
    ] {
        assert!(open(&mut svc, path).is_err());
    }
    assert!(svc
        .dispatch_action(
            "artifact_list",
            [("session_id".into(), json!("../test"))]
                .into_iter()
                .collect()
        )
        .is_err());
    Ok(())
}

/// Issue #314: a password typed at a `read -s` prompt, through either ptyd input path
/// (`session_send` and the `stream.open` viewer socket), never reaches `owo-log.db`.
#[test]
fn issue_314_typed_password_never_reaches_owo_log() -> TestResult {
    use owo_cli::{execute_log_cmd, rpc_client::RpcClient};

    let scratch = ScratchDir::new("no-keylog")?;
    let hub_dir = scratch.path().join("hub");
    let ptyd_dir = scratch.path().join("ptyd");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&ptyd_dir)?;
    let sock_path = scratch.path().join("owod.sock");
    let mut server = HubServer::bind(
        &sock_path,
        MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?,
    )?;
    let mut daemon = PtydDaemon::start(
        sock_path.clone(),
        PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
    )?;
    assert!(
        wait_until(Duration::from_secs(3), || daemon.is_connected()),
        "ptyd failed to register: {:?}",
        daemon.last_error()
    );

    let mut admin = connect_mux_client(&sock_path, "admin-keylog")?;
    let send = |admin: &mut CtlClient<UnixStream>, input: &str| -> TestResult {
        admin.call(
            "service.call",
            to_map(json!({
                "service_id": SERVICE_ID,
                "action": "session_send",
                "arguments": { "session_id": "ses-keylog", "input": input }
            }))?,
        )?;
        Ok(())
    };
    admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "ses-keylog",
                "title": "Keylog",
                "program": "/bin/bash",
                "args": ["--noprofile", "--norc"],
                "spawn_pty": true
            }
        }))?,
    )?;
    let viewer = connect_mux_client(&sock_path, "viewer-keylog")?;
    let (viewer_ctl, mut pty, _) = open_pty_socketpair(viewer, "ses-keylog")?;
    pty.set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| format!("viewer set_write_timeout: {e}"))?;

    // Obvious test fixtures with distinct lengths so each `GOT_<len>` marker is unambiguous.
    let sent_secret = format!("{}{}", "FixturePw314", "Send");
    let streamed_secret = format!("{}{}", "FixturePw314", "Streamed");
    // Kernel echo off first so no typed byte can come back as `pty_out`; markers are computed
    // by the shell so the echoed command line never matches them.
    send(&mut admin, "stty -echo; echo ARMED_$((40+2))\n")?;
    read_until_contains(&mut pty, b"ARMED_42", Duration::from_secs(5))
        .map_err(|e| format!("wait ARMED_42: {e}"))?;

    send(
        &mut admin,
        "read -s -p ASK_$((1+1)): pw; echo; echo GOT_${#pw}\n",
    )?;
    read_until_contains(&mut pty, b"ASK_2:", Duration::from_secs(5))
        .map_err(|e| format!("wait ASK_2: {e}"))?;
    send(&mut admin, &format!("{sent_secret}\n"))?;
    let sent_marker = format!("GOT_{}", sent_secret.len());
    read_until_contains(&mut pty, sent_marker.as_bytes(), Duration::from_secs(5))
        .map_err(|e| format!("wait sent marker: {e}"))?;

    pty.write_all(b"read -s -p ASK_$((2+1)): pw; echo; echo GOT_${#pw}\n")
        .map_err(|e| format!("viewer write read -s: {e}"))?;
    read_until_contains(&mut pty, b"ASK_3:", Duration::from_secs(5))
        .map_err(|e| format!("wait ASK_3: {e}"))?;
    pty.write_all(format!("{streamed_secret}\n").as_bytes())
        .map_err(|e| format!("viewer write secret: {e}"))?;
    let streamed_marker = format!("GOT_{}", streamed_secret.len());
    read_until_contains(&mut pty, streamed_marker.as_bytes(), Duration::from_secs(5))
        .map_err(|e| format!("wait streamed marker: {e}"))?;

    // Emit an OSC 133 command_finished sentinel as an ordering barrier in `owo-log.db`:
    // once it is queryable, any earlier log records would also have landed.
    pty.write_all(b"printf '\\033]133;D;0\\007'\n")
        .map_err(|e| format!("viewer write osc sentinel: {e}"))?;
    let query = to_map(json!({"session_id": "ses-keylog", "kind": "event", "limit": 1000}))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let res = admin.call("log.query", query.clone())?;
        let seen = res["records"].as_array().is_some_and(|recs| {
            recs.iter()
                .any(|r| r["message"].as_str() == Some("command_finished"))
        });
        if seen {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "semantic command_finished sentinel never reached owo-log.db"
        );
        thread::sleep(Duration::from_millis(40));
    }

    let pty_in = admin.call(
        "log.query",
        to_map(json!({"session_id": "ses-keylog", "kind": "pty_in", "limit": 1000}))?,
    )?;
    assert_eq!(pty_in["records"], json!([]), "ptyd must not log input");

    let pty_out = admin.call(
        "log.query",
        to_map(json!({"session_id": "ses-keylog", "kind": "pty_out", "limit": 1000}))?,
    )?;
    assert_eq!(
        pty_out["records"],
        json!([]),
        "ptyd must not flood raw pty_out chunks into owo-log.db"
    );

    let mut rpc = RpcClient::connect(&sock_path, Duration::from_secs(2))?;
    for secret in [&sent_secret, &streamed_secret] {
        let mut out = Vec::new();
        execute_log_cmd(&mut rpc, "search", std::slice::from_ref(secret), &mut out)?;
        let found: Value = serde_json::from_slice(&out)?;
        assert_eq!(
            found["records"],
            json!([]),
            "`owo log search` found the typed secret"
        );
    }

    drop(rpc);
    drop(pty);
    drop(viewer_ctl);
    drop(admin);
    daemon.stop();
    server.stop();

    // Rows, the FTS index and the WAL all live in these files.
    for suffix in ["", "-wal", "-shm"] {
        let path = hub_dir.join(format!("owo-log.db{suffix}"));
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(format!("read {}: {err}", path.display()).into()),
        };
        for secret in [&sent_secret, &streamed_secret] {
            assert!(
                // Case-insensitive: the unicode61 FTS tokenizer stores tokens lowercased.
                !bytes
                    .windows(secret.len())
                    .any(|w| w.eq_ignore_ascii_case(secret.as_bytes())),
                "typed secret found in {}",
                path.display()
            );
        }
    }
    Ok(())
}

/// Issue #315 / A7.1: running `false` emits one `command_finished` with `exit_code: 1`,
/// while a spinner redrawing 50 times emits zero `pty_out` rows and no extra `agent_state`
/// events after the first transition.
#[test]
fn issue_315_semantic_events_emit_command_finished_and_suppress_spinner_flood() -> TestResult {
    let scratch = ScratchDir::new("issue-315-sem")?;
    let hub_dir = scratch.path().join("hub");
    let ptyd_dir = scratch.path().join("ptyd");
    let sock_path = scratch.path().join("owod.sock");

    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?;
    let mut server = HubServer::bind(&sock_path, hub)?;
    let mut daemon = PtydDaemon::start(
        sock_path.clone(),
        PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
    )?;
    assert!(wait_until(Duration::from_secs(3), || daemon.is_connected()));

    let mut admin = connect_mux_client(&sock_path, "admin-315")?;
    let _ = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "ses-315",
                "title": "Semantic Events",
                "program": "/bin/sh",
                "spawn_pty": true
            }
        }))?,
    )?;

    // Run `false` with OSC 133 shell integration markers and then 50 spinner redraws.
    let script = concat!(
        "printf '\\033]133;C\\007'; false; rc=$?; printf '\\033]133;D;%d\\007' \"$rc\"; ",
        "i=1; while [ \"$i\" -le 50 ]; do printf '\\r.%d Thinking...' \"$i\"; i=$((i+1)); done; ",
        "printf '\\nSPIN_DONE\\n'\n"
    );
    let _ = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_send",
            "arguments": { "session_id": "ses-315", "input": script }
        }))?,
    )?;

    // Wait for spinner output to complete in ScrollbackRing.
    assert!(wait_until(Duration::from_secs(5), || {
        admin
            .call(
                "service.call",
                to_map(json!({
                    "service_id": SERVICE_ID,
                    "action": "session_scrollback",
                    "arguments": { "session_id": "ses-315", "strip_ansi": true }
                }))
                .unwrap_or_default(),
            )
            .ok()
            .and_then(|m| m["text"].as_str().map(|t| t.contains("SPIN_DONE")))
            .unwrap_or(false)
    }));

    // Wait for `command_finished` with `exit_code == 1` to land in `owo-log.db`.
    let mut records = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        let res = admin.call(
            "log.query",
            to_map(json!({ "service": SERVICE_ID, "session_id": "ses-315", "limit": 200 }))?,
        )?;
        records = res["records"].as_array().cloned().unwrap_or_default();
        let has_cmd_finished = records.iter().any(|r| {
            r["kind"].as_str() == Some("event")
                && r["message"].as_str() == Some("command_finished")
                && r["payload"]["exit_code"].as_i64() == Some(1)
        });
        if has_cmd_finished {
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }

    assert!(
        records.iter().all(|r| r["kind"].as_str() != Some("pty_out")),
        "zero raw pty_out rows may be emitted: {records:?}"
    );
    let finished: Vec<&Value> = records
        .iter()
        .filter(|r| r["message"].as_str() == Some("command_finished"))
        .collect();
    assert_eq!(finished.len(), 1, "expected exactly one command_finished");
    assert_eq!(finished[0]["payload"]["exit_code"].as_i64(), Some(1));

    let busy_states: Vec<&Value> = records
        .iter()
        .filter(|r| {
            r["message"].as_str() == Some("agent_state")
                && r["payload"]["state"].as_str() == Some("busy")
        })
        .collect();
    assert!(
        busy_states.len() <= 1,
        "50 spinner redraws must emit at most one busy agent_state, got {}",
        busy_states.len()
    );

    drop(admin);
    daemon.stop();
    server.stop();
    Ok(())
}

/// A8.1: `owo-ptyd` persists `ssh_target` + structured `program`/`args_json`, checkpoints live
/// scrollbacks in `PtydDaemon::stop`, restores remote boxes as `Disconnected`, and respawns
/// sessions across `auth_handoff` and `reconnect` after a daemon restart.
#[test]
fn a8_1_ptyd_restart_persists_spawn_metadata_disconnects_boxes_and_checkpoints_scrollback(
) -> TestResult {
    let scratch = ScratchDir::new("a81-restart")?;
    let hub_dir = scratch.path().join("hub");
    let ptyd_dir = scratch.path().join("ptyd");
    let sock_path = scratch.path().join("owod.sock");

    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?;
    let mut server = HubServer::bind(&sock_path, hub)?;
    let mut daemon = PtydDaemon::start(
        sock_path.clone(),
        PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
    )?;
    assert!(wait_until(Duration::from_secs(3), || daemon.is_connected()));

    let mut admin = connect_mux_client(&sock_path, "admin-a81")?;
    let _ = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "ses-claude-restart",
                "title": "Claude Restart",
                "program": "/bin/sh",
                "args": ["-c", "echo RESTART_MARKER_A81; exec /bin/cat"],
                "provider": "claude",
                "auth_profile": "personal",
                "spawn_pty": true
            }
        }))?,
    )?;
    let _ = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "ses-remote-restart",
                "title": "Remote Box",
                "host_id": "gpu-box",
                "transport": "ssh",
                "ssh_target": "dev@gpu-box.local",
                "program": "/bin/cat",
                "args": [],
                "spawn_pty": true
            }
        }))?,
    )?;

    assert!(wait_until(Duration::from_secs(3), || {
        admin
            .call(
                "service.call",
                to_map(json!({
                    "service_id": SERVICE_ID,
                    "action": "session_scrollback",
                    "arguments": { "session_id": "ses-claude-restart" }
                }))
                .unwrap_or_default(),
            )
            .ok()
            .and_then(|m| m["text"].as_str().map(|t| t.contains("RESTART_MARKER_A81")))
            .unwrap_or(false)
    }));

    // Stopping daemon must checkpoint live scrollbacks into `ptyd.db` before terminating PTYs.
    drop(admin);
    daemon.stop();
    server.stop();

    // Restart `PtydService` with empty in-memory `spawn_configs` and a mocked SSH runner.
    let runner = Arc::new(RecordingRunner::new(true, true));
    let mut cfg = PtydConfig::in_dir(&ptyd_dir);
    cfg.command_runner = Arc::clone(&runner) as Arc<dyn CommandRunner>;
    let mut restarted = PtydService::open(cfg)?;

    // 1. Scrollback checkpoint survived restart.
    let saved_sb = String::from_utf8_lossy(&restarted.read_scrollback("ses-claude-restart", None)?)
        .into_owned();
    assert!(
        saved_sb.contains("RESTART_MARKER_A81"),
        "expected checkpointed scrollback after PtydDaemon::stop, got: {saved_sb:?}"
    );

    // 2. Restored remote box initializes as Disconnected (not Connected with 0 live PTYs)
    //    and preserves its persisted `ssh_target`.
    let gpu_snap = restarted
        .boxes_mut()
        .get("gpu-box")
        .ok_or("restored gpu-box missing")?;
    assert_eq!(gpu_snap.link_state, LinkState::Disconnected);
    assert_eq!(gpu_snap.ssh_target.as_deref(), Some("dev@gpu-box.local"));

    // 3. `auth_handoff` after restart reconstructs `PtySpawnConfig` from `ptyd.db` and respawns.
    let handoff = restarted.execute_auth_handoff("claude", "work", None)?;
    assert_eq!(handoff.restarted_sessions, vec!["ses-claude-restart"]);
    let claude_view = restarted.session_view("ses-claude-restart")?;
    assert!(claude_view.live);
    assert_eq!(claude_view.session.auth_profile.as_deref(), Some("work"));

    // 4. `reconnect_box` after restart reconstructs `PtySpawnConfig` and respawns the remote PTY.
    let reconn = restarted.reconnect_box("gpu-box")?;
    assert_eq!(reconn.link_state, LinkState::Connected);
    let remote_view = restarted.session_view("ses-remote-restart")?;
    assert!(remote_view.live);

    Ok(())
}

struct FlakyCheckRunner {
    fail_first_n_checks: std::sync::atomic::AtomicUsize,
    check_calls: std::sync::atomic::AtomicUsize,
}

impl CommandRunner for FlakyCheckRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, MultiBoxError> {
        if program == "ssh" && args.windows(2).any(|w| w == ["-O", "check"]) {
            let n = self.check_calls.fetch_add(1, Ordering::AcqRel);
            let fail_n = self.fail_first_n_checks.load(Ordering::Acquire);
            let ok = n >= fail_n;
            return Ok(CommandOutput {
                status_code: if ok { 0 } else { 255 },
                stdout: Vec::new(),
                stderr: if ok {
                    Vec::new()
                } else {
                    b"Control socket connect: No such file or directory\n".to_vec()
                },
            });
        }
        Ok(CommandOutput {
            status_code: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }
}

/// A8.2 & A8.4: `SystemCommandRunner` enforces a bounded timeout + `killpg(SIGKILL)` on hung
/// subprocess trees, and `reconnect_box` terminates stale live SSH PTYs and polls `ssh -O check`
/// until the respawned ControlMaster comes up.
#[test]
fn a8_2_and_a8_4_command_timeout_killpg_and_reconnect_polls_and_replaces_stale_ssh_pty(
) -> TestResult {
    // 1. Bounded subprocess timeout kills child + grandchild process group promptly.
    let started = Instant::now();
    let err = owo_ptyd::SystemCommandRunner::run_with_timeout(
        "/bin/sh",
        &["-c".into(), "sleep 30 & wait".into()],
        Duration::from_millis(150),
    )
    .err()
    .ok_or("expected hung command to time out")?;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "timed-out subprocess took too long: {:?}",
        started.elapsed()
    );
    assert!(matches!(
        err,
        MultiBoxError::Io { ref source, .. } if source.kind() == std::io::ErrorKind::TimedOut
    ));

    // 2. `reconnect_box` terminates stale live SSH PTY and polls `ssh -O check` until ready.
    let dir = ScratchDir::new("a84-reconn")?;
    // Fail initial check (call 0) + first 2 post-respawn polls (calls 1, 2), succeed on call 3.
    let runner = Arc::new(FlakyCheckRunner {
        fail_first_n_checks: std::sync::atomic::AtomicUsize::new(3),
        check_calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut cfg = PtydConfig::in_dir(dir.path());
    cfg.command_runner = Arc::clone(&runner) as Arc<dyn CommandRunner>;
    cfg.ssh_reconnect_timeout_ms = 2_000;
    let mut svc = PtydService::open(cfg)?;

    let before = svc.create_session(CreateSessionParams {
        session_id: Some("ssh-stale".into()),
        title: "Stale SSH".into(),
        folder_id: None,
        host_id: Some("mini".into()),
        transport: Some(TransportKind::Ssh),
        ssh_target: Some("dev@mini".into()),
        program: "/bin/cat".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: None,
        auth_bindings: Vec::new(),
        spawn_pty: true,
            ..Default::default()
        })?;
    assert!(before.live);
    let old_pid = before.child_pid;

    let snap = svc.reconnect_box("mini")?;
    assert_eq!(snap.link_state, LinkState::Connected);
    assert!(
        runner.check_calls.load(Ordering::Acquire) >= 4,
        "expected initial check + bounded polling until ControlMaster succeeded"
    );
    let after = svc.session_view("ssh-stale")?;
    assert!(after.live);
    assert_ne!(
        after.child_pid, old_pid,
        "stale SSH PTY attached to dead ControlMaster must be replaced with a fresh PID"
    );

    Ok(())
}

/// A8.5: pulled remote `.html`/`.pdf`/`.png` artifacts preserve validated lowercase extensions
/// in the local cache so `ptyd.artifact_open` opens them externally via `/usr/bin/open`.
#[test]
fn a8_5_pulled_remote_html_preserves_extension_and_opens_externally() -> TestResult {
    let dir = ScratchDir::new("a85-art")?;
    let payload = b"<html><body><h1>Report</h1></body></html>".to_vec();
    let expected_sha = sha256_bytes(&payload);

    let runner = Arc::new(MockRunner::new(true, payload.clone()));
    let mut cfg = PtydConfig::in_dir(dir.path());
    cfg.command_runner = Arc::clone(&runner) as Arc<dyn CommandRunner>;
    let mut svc = PtydService::open(cfg)?;
    let _ = svc
        .boxes_mut()
        .register_box("mini", TransportKind::Ssh, Some("dev@mini".into()))?;

    let art = ArtifactRef {
        artifact_id: "art_html_1".into(),
        path: "/var/tmp/REPORT.HTML".into(),
        mime_type: "text/html".into(),
        byte_len: payload.len() as u64,
        sha256: expected_sha.clone(),
        expires_at_unix_ms: None,
        host_id: Some("mini".into()),
        kind: Some(ArtifactKind::Blob),
        extra: Map::new(),
    };

    let pulled = svc.pull_artifact(&art, None)?;
    assert_eq!(
        pulled.local_path.extension().and_then(|e| e.to_str()),
        Some("html"),
        "cached remote artifact must preserve validated lowercase extension: {:?}",
        pulled.local_path
    );

    let open_res = svc.dispatch_action(
        "artifact_open",
        to_map(json!({ "path": pulled.local_path }))?,
    )?;
    assert_eq!(open_res["opened"], json!(true));
    let calls = runner.recorded_calls();
    assert!(
        calls
            .iter()
            .any(|(prog, args)| prog == "/usr/bin/open" && args.iter().any(|a| a.ends_with(".html"))),
        "expected /usr/bin/open invocation for pulled .html artifact, got: {calls:?}"
    );
    Ok(())
}

/// A8.6: `session_create` accepts `"preset_id": null` and empty `session_id` cleanly,
/// canonicalizes symlinked `NewFolder.parent_dir` (e.g. macOS `/tmp`), and joins
/// `setup_commands` with `&&` so failing setup aborts before subsequent commands or `exec`.
#[test]
fn a8_6_presets_null_preset_id_empty_session_id_symlink_parent_and_setup_and_chain() -> TestResult {
    let dir = ScratchDir::new("a86-presets")?;
    let mut svc = PtydService::open(PtydConfig::in_dir(dir.path()))?;

    // 1. `"preset_id": null` is accepted cleanly.
    let null_res = svc.dispatch_action(
        "session_create",
        to_map(json!({
            "title": "Null Preset",
            "preset_id": null,
            "spawn_pty": false
        }))?,
    )?;
    assert_eq!(null_res["session"]["title"], json!("Null Preset"));

    // 2. Symlinked parent_dir (modeling macOS `/tmp` -> `/private/tmp`) canonicalizes cleanly,
    //    empty `session_id` auto-generates an ID, and `setup_commands` join with `&&`.
    let real_parent = dir.path().join("real-workspaces");
    fs::create_dir_all(&real_parent)?;
    let link_parent = dir.path().join("link-workspaces");
    symlink(&real_parent, &link_parent)?;

    let marker = dir.path().join("should-not-exist");
    let preset = json!({
        "id": "chain-check",
        "name": "Chain Check",
        "command": "/bin/sh",
        "args": ["-c", format!("touch '{}'", marker.display())],
        "setup_commands": ["false", format!("touch '{}'", marker.display())],
        "workspace_mode": {
            "new_folder": {
                "parent_dir": link_parent,
                "prefix": "ws"
            }
        }
    });
    svc.dispatch_action("preset", to_map(json!({"op": "upsert", "preset": preset}))?)?;

    let created = svc.dispatch_action(
        "session_create",
        to_map(json!({
            "session_id": "",
            "title": "Chain Check",
            "preset_id": "chain-check",
            "spawn_pty": true
        }))?,
    )?;
    let generated_id = created["session"]["session_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("expected auto-generated session_id for empty session_id with preset")?
        .to_owned();
    let cwd_str = created["session"]["cwd"]
        .as_str()
        .ok_or("expected created workspace cwd")?;
    assert!(
        Path::new(cwd_str).starts_with(fs::canonicalize(&real_parent)?),
        "workspace dir should resolve inside canonical parent: {cwd_str}"
    );
    let cmd = created["session"]["command"].as_str().unwrap_or("");
    assert!(
        cmd.contains("false && touch") && cmd.contains("&& exec '/bin/sh'"),
        "setup_commands must join with &&, got: {cmd}"
    );

    // Wait for the failing setup shell to exit and confirm the second command never ran.
    assert!(wait_until(Duration::from_secs(3), || {
        svc.session_view(&generated_id)
            .is_ok_and(|v| !v.live)
    }));
    assert!(
        !marker.exists(),
        "failing first setup command must prevent subsequent setup commands and exec from running"
    );

    Ok(())
}

/// A2.2: when a viewer PTY socketpair closes, `owo-ptyd` emits `stream.close` to `owod`,
/// releasing the per-peer 32-stream quota so >32 sequential streams succeed on one control peer.
#[test]
fn a2_2_ptyd_emits_stream_close_on_viewer_disconnect_releasing_hub_quota() -> TestResult {
    let scratch = ScratchDir::new("a2-2-stream-close")?;
    let hub_dir = scratch.path().join("hub");
    let ptyd_dir = scratch.path().join("ptyd");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&ptyd_dir)?;
    let sock_path = scratch.path().join("owod.sock");

    let mut server = HubServer::bind(
        &sock_path,
        MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?,
    )?;
    let mut daemon = PtydDaemon::start(
        sock_path.clone(),
        PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
    )?;
    assert!(
        wait_until(Duration::from_secs(3), || daemon.is_connected()),
        "ptyd failed to register: {:?}",
        daemon.last_error()
    );

    let mut admin = connect_mux_client(&sock_path, "admin-a22")?;
    admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "ses-a22",
                "title": "Quota",
                "program": "/bin/sh",
                "args": ["-c", "sleep 30"],
                "spawn_pty": true
            }
        }))?,
    )?;

    // Reuse a SINGLE persistent viewer control connection across 35 sequential stream.open cycles
    // (> MAX_OPEN_STREAMS_PER_PEER = 32). If ptyd leaked streams without sending `stream.close`,
    // stream #33 would fail with RESOURCE_EXHAUSTED.
    let mut viewer_io = connect_mux_client(&sock_path, "viewer-a22")?.into_inner();
    viewer_io.set_read_timeout(Some(Duration::from_secs(3)))?;
    viewer_io.set_write_timeout(Some(Duration::from_secs(3)))?;
    let mut close_notifies_seen = 0u32;
    for idx in 0..35u64 {
        let req_id = 101 + idx * 2;
        write_frame(
            &mut viewer_io,
            &Envelope::Req {
                id: req_id,
                method: "stream.open".into(),
                params: to_map(json!({
                    "service_id": SERVICE_ID,
                    "purpose": "pty.ses-a22",
                    "transports": ["fd"],
                    "fd_kind": "socket"
                }))?,
            },
            MAX_FRAME_BYTES,
        )?;
        let opened: StreamOpenResult = loop {
            match read_frame(&mut viewer_io, MAX_FRAME_BYTES)? {
                Envelope::Notify { method, .. } if method == "stream.close" => {
                    close_notifies_seen += 1;
                }
                Envelope::Notify { .. } => {}
                Envelope::ResOk { id, result } if id == req_id => {
                    break serde_json::from_value(Value::Object(result))?;
                }
                other => {
                    return Err(format!("stream.open #{idx} unexpected reply: {other:?}").into());
                }
            }
        };
        let mut tag = [0u8; 4];
        let (n, fd) = recv_stream_fd(viewer_io.as_raw_fd(), &mut tag, StreamFdKind::Socket)?;
        assert_eq!(n, 4);
        assert_eq!(u32::from_be_bytes(tag), opened.stream_id);
        let data_sock = UnixStream::from(fd);
        drop(data_sock);
        // Yield briefly so ptyd's viewer thread observes EOF and flushes `stream.close` to owod.
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        close_notifies_seen >= 3,
        "expected viewer to receive stream.close notifications from ptyd via owod (got {close_notifies_seen})"
    );

    drop(viewer_io);
    drop(admin);
    daemon.stop();
    server.stop();
    Ok(())
}

/// Issue #476: `ptyd.agent` CRUD (`0600` atomic writes), manifest-aware `session_create --preset-id`,
/// custom-overrides-manifest precedence, and 4-step open `agent_profile` projection.
#[test]
fn issue_476_agent_crud_manifest_session_create_and_open_agent_profile_projection() -> TestResult {
    let scratch = ScratchDir::new("t476-agent")?;
    let hub_dir = scratch.path().join("hub");
    let ptyd_dir = scratch.path().join("ptyd");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&ptyd_dir)?;
    let sock_path = scratch.path().join("owod.sock");

    let mut server = HubServer::bind(
        &sock_path,
        MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?,
    )?;
    let mut daemon = PtydDaemon::start(
        sock_path.clone(),
        PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
    )?;
    assert!(
        wait_until(Duration::from_secs(3), || daemon.is_connected()),
        "ptyd failed to register: {:?}",
        daemon.last_error()
    );

    let mut admin = connect_mux_client(&sock_path, "admin-476")?;

    // 1. Register `pi` via `ptyd.agent --op upsert` and confirm 0600 disk permissions.
    let pi_manifest = json!({
        "schema_version": 1,
        "id": "pi",
        "name": "Pi Coding Agent",
        "short_label": "Pi",
        "monogram": "PI",
        "command": "/bin/sh",
        "args": ["-c", "echo FROM_MANIFEST; exec /bin/cat"],
        "process_aliases": ["pi", "pi-coding-agent", "@mariozechner/pi-coding-agent"],
        "icon": "helper",
        "show_in_picker": true
    });
    let upserted = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "agent",
            "arguments": { "op": "upsert", "agent": pi_manifest }
        }))?,
    )?;
    assert_eq!(upserted["agent"]["id"], json!("pi"));
    assert_eq!(
        upserted["agents"].as_array().map(Vec::len),
        Some(10),
        "expected 9 built-ins + pi"
    );

    let pi_file = ptyd_dir.join("agents/pi.json");
    assert_eq!(fs::metadata(&pi_file)?.permissions().mode() & 0o777, 0o600);

    // 2. Launch via `--preset-id pi` with NO custom preset: resolves registered `AgentManifest`.
    let from_manifest = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "ses-pi-manifest",
                "title": "Pi From Manifest",
                "preset_id": "pi",
                "spawn_pty": true
            }
        }))?,
    )?;
    assert_eq!(from_manifest["agent_profile"], json!("pi"));
    assert_eq!(from_manifest["session"]["provider"], json!("pi"));
    assert!(wait_until(Duration::from_secs(3), || {
        admin
            .call(
                "service.call",
                to_map(json!({
                    "service_id": SERVICE_ID,
                    "action": "session_scrollback",
                    "arguments": { "session_id": "ses-pi-manifest" }
                }))
                .unwrap_or_default(),
            )
            .ok()
            .and_then(|r| r["text"].as_str().map(|t| t.contains("FROM_MANIFEST")))
            .unwrap_or(false)
    }));

    // 3. Upsert a custom preset with id="pi" and agent_kind="pi": overrides manifest on launch.
    let _ = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "preset",
            "arguments": {
                "op": "upsert",
                "preset": {
                    "id": "pi",
                    "name": "Custom Pi Preset",
                    "agent_kind": "pi",
                    "command": "/bin/sh",
                    "args": ["-c", "echo FROM_CUSTOM_PRESET; exec /bin/cat"]
                }
            }
        }))?,
    )?;
    let from_custom = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "ses-pi-custom",
                "title": "Pi From Custom Preset",
                "preset_id": "pi",
                "spawn_pty": true
            }
        }))?,
    )?;
    assert_eq!(from_custom["agent_profile"], json!("pi"));
    assert!(wait_until(Duration::from_secs(3), || {
        admin
            .call(
                "service.call",
                to_map(json!({
                    "service_id": SERVICE_ID,
                    "action": "session_scrollback",
                    "arguments": { "session_id": "ses-pi-custom" }
                }))
                .unwrap_or_default(),
            )
            .ok()
            .and_then(|r| r["text"].as_str().map(|t| t.contains("FROM_CUSTOM_PRESET")))
            .unwrap_or(false)
    }));

    // 4. Open `agent_profile` projection precedence:
    //    (1) built-in detect_agent_profile > (2) AgentRegistry::match_process > (3) record.provider > (4) generic_shell.
    let _ = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "ses-builtin-wins",
                "title": "Built-in Wins",
                "program": "claude",
                "provider": "pi",
                "spawn_pty": false
            }
        }))?,
    )?;
    let _ = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "ses-match-process",
                "title": "Match Process",
                "program": "node",
                "args": ["/opt/node_modules/@mariozechner/pi-coding-agent/cli.js"],
                "spawn_pty": false
            }
        }))?,
    )?;
    let _ = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "ses-invalid-provider",
                "title": "Invalid Provider Fallback",
                "program": "/bin/zsh",
                "provider": "INVALID/SLUG",
                "spawn_pty": false
            }
        }))?,
    )?;
    let _ = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_create",
            "arguments": {
                "session_id": "ses-shell-provider",
                "title": "Shell Provider Fallback",
                "program": "/bin/zsh",
                "provider": "shell",
                "spawn_pty": false
            }
        }))?,
    )?;

    let listed = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "session_list",
            "arguments": {}
        }))?,
    )?;
    let sessions = listed["sessions"].as_array().ok_or("sessions array")?;
    let profile_of = |sid: &str| -> Option<String> {
        sessions
            .iter()
            .find(|s| s["session"]["session_id"].as_str() == Some(sid))
            .and_then(|s| s["agent_profile"].as_str())
            .map(str::to_owned)
    };
    assert_eq!(profile_of("ses-pi-manifest").as_deref(), Some("pi"));
    assert_eq!(profile_of("ses-pi-custom").as_deref(), Some("pi"));
    assert_eq!(profile_of("ses-builtin-wins").as_deref(), Some("claude"));
    assert_eq!(profile_of("ses-match-process").as_deref(), Some("pi"));
    assert_eq!(
        profile_of("ses-invalid-provider").as_deref(),
        Some("generic_shell")
    );
    assert_eq!(
        profile_of("ses-shell-provider").as_deref(),
        Some("generic_shell")
    );

    // 5. Remove `pi` manifest cleanly via `ptyd.agent --op remove`.
    let removed = admin.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "agent",
            "arguments": { "op": "remove", "id": "pi" }
        }))?,
    )?;
    assert_eq!(removed["removed"], json!("pi"));
    assert!(!pi_file.exists());

    drop(admin);
    daemon.stop();
    server.stop();
    Ok(())
}

/// Issue #476 Tier 5: Exercise `ptyd.agent`, `ptyd.preset`, and `ptyd.session_create --preset-id pi`
/// through raw `owod` RPC, `owo ptyd` CLI, and `owo mcp` (`owo_ptyd_agent`, `owo_ptyd_preset`,
/// `owo_ptyd_session_create`).
#[test]
fn issue_476_agent_and_preset_tier5_rpc_cli_mcp_parity() -> TestResult {
    use owo_cli::{
        mcp::McpServer,
        rpc_client::{parse_cli_arguments, RpcClient},
    };

    let dir = ScratchDir::new("t476-tier5")?;
    let socket = dir.path().join("owod.sock");
    let data = dir.path().join("ptyd");
    let hub = dir.path().join("hub");
    fs::create_dir_all(&data)?;
    fs::create_dir_all(&hub)?;
    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&hub))?)?;
    let mut daemon = PtydDaemon::start(
        socket.clone(),
        PtydService::open(PtydConfig::in_dir(&data))?,
    )?;
    assert!(
        wait_until(Duration::from_secs(3), || daemon.is_connected()),
        "{:?}",
        daemon.last_error()
    );

    let mut raw_rpc = connect_mux_client(&socket, "raw-476")?;
    let mut cli = RpcClient::connect(&socket, Duration::from_secs(2))?;
    let mut mcp = McpServer::new(RpcClient::connect(&socket, Duration::from_secs(2))?);

    // Confirm `owo_ptyd_agent` is advertised in MCP `tools/list`.
    let tools_list = mcp
        .handle_json_rpc(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .ok_or("missing MCP tools/list reply")?;
    let tool_names: Vec<&str> = tools_list["result"]["tools"]
        .as_array()
        .ok_or("missing tools array")?
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(tool_names.contains(&"owo_ptyd_agent"), "{tool_names:?}");
    assert!(tool_names.contains(&"owo_ptyd_preset"), "{tool_names:?}");
    assert!(
        tool_names.contains(&"owo_ptyd_session_create"),
        "{tool_names:?}"
    );

    // 1. CLI upserts `pi` agent manifest (`owo ptyd agent --json ...`).
    let pi_upsert = json!({
        "op": "upsert",
        "agent": {
            "schema_version": 1,
            "id": "pi",
            "name": "Pi Coding Agent",
            "short_label": "Pi",
            "monogram": "PI",
            "command": "/bin/sh",
            "args": ["-c", "echo MANIFEST_PI > manifest_ok; exec /bin/cat"],
            "process_aliases": ["pi", "pi-coding-agent"],
            "icon": "helper",
            "show_in_picker": true
        }
    });
    let cli_args = parse_cli_arguments(&["--json".to_owned(), pi_upsert.to_string()])?;
    let cli_upserted = cli.dispatch_dynamic("ptyd", "agent", cli_args, None)?;
    assert_eq!(cli_upserted["agent"]["id"], json!("pi"));

    // 2. Raw RPC verifies `ptyd.agent --op get --id pi`.
    let raw_got = raw_rpc.call(
        "service.call",
        to_map(json!({
            "service_id": SERVICE_ID,
            "action": "agent",
            "arguments": { "op": "get", "id": "pi" }
        }))?,
    )?;
    assert_eq!(raw_got["agent"]["monogram"], json!("PI"));

    // 3. MCP launches `owo_ptyd_session_create` with `preset_id: "pi"` (resolving manifest).
    let mcp_create = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "owo_ptyd_session_create",
                "arguments": {
                    "session_id": "tier5-pi-manifest",
                    "title": "Pi Manifest",
                    "preset_id": "pi",
                    "cwd": data
                }
            }
        }))
        .ok_or("missing MCP create reply")?;
    assert_eq!(mcp_create["result"]["isError"], json!(false), "{mcp_create}");
    assert!(wait_until(Duration::from_secs(3), || {
        fs::read_to_string(data.join("manifest_ok"))
            .is_ok_and(|s| s.trim() == "MANIFEST_PI")
    }));

    // 4. MCP upserts a custom `pi` preset (`owo_ptyd_preset`), then CLI launches `--preset-id pi`.
    let mcp_preset = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "owo_ptyd_preset",
                "arguments": {
                    "op": "upsert",
                    "preset": {
                        "id": "pi",
                        "name": "Pi Override",
                        "agent_kind": "pi",
                        "command": "/bin/sh",
                        "args": ["-c", "echo CUSTOM_PI > custom_ok; exec /bin/cat"]
                    }
                }
            }
        }))
        .ok_or("missing MCP preset reply")?;
    assert_eq!(mcp_preset["result"]["isError"], json!(false), "{mcp_preset}");

    let cli_create_args = parse_cli_arguments(&[
        "--session-id".to_owned(),
        "tier5-pi-custom".to_owned(),
        "--title".to_owned(),
        "Pi Custom".to_owned(),
        "--preset-id".to_owned(),
        "pi".to_owned(),
        "--cwd".to_owned(),
        data.to_string_lossy().into_owned(),
    ])?;
    let cli_created = cli.dispatch_dynamic("ptyd", "session_create", cli_create_args, None)?;
    assert_eq!(cli_created["agent_profile"], json!("pi"));
    assert!(wait_until(Duration::from_secs(3), || {
        fs::read_to_string(data.join("custom_ok"))
            .is_ok_and(|s| s.trim() == "CUSTOM_PI")
    }));

    // 5. MCP removes `pi` agent (`owo_ptyd_agent`), CLI verifies `list` back to 9 built-ins.
    let mcp_rm = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "owo_ptyd_agent",
                "arguments": { "op": "remove", "id": "pi" }
            }
        }))
        .ok_or("missing MCP remove reply")?;
    assert_eq!(mcp_rm["result"]["isError"], json!(false), "{mcp_rm}");

    let cli_listed = cli.dispatch_dynamic(
        "ptyd",
        "agent",
        parse_cli_arguments(&["--op".to_owned(), "list".to_owned()])?,
        None,
    )?;
    assert_eq!(cli_listed["agents"].as_array().map(Vec::len), Some(9));

    daemon.stop();
    Ok(())
}
