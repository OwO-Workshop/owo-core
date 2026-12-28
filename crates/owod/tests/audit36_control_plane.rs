//! Integration tests for Audit #36 (`#153`):
//! - `RLIMIT_NOFILE = 4096` startup raise (and `owod` daemon startup check)
//! - `StreamFdKind::Blob` 1-FD `SCM_RIGHTS` relay (`FD_CLOEXEC`, `0` hub FD delta, fail-closed `O_RDWR` / `>1` FDs)
//! - HFT wire replay journal (`LogKind::Rpc` with redacted secrets, `ts_mono_ns`, `config_rev`, periodic `StateTable` checkpoints)
//! - Legacy `owo.toml` import into `owo.db` (`config_kv` + `config_history` `legacy-owo-toml` tag, secret rejection)

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::mem::size_of;
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use owo_ctl::{
    read_frame, recv_stream_fd, send_stream_fd, write_frame, AbilityManifest, ClientIdentity,
    Clock, CtlClient, Envelope, ErrorCode, HelloParams, PeerRole, RegisterParams, StreamFdKind,
    StreamOpenResult, StreamTransport, FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL,
    FEATURE_SCM_RIGHTS, LEGACY_TOML_IMPORT_TAG, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION,
    PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR, REDACTED,
};
use owod::config_store::{ConfigHistoryFilter, ConfigStore};
use owod::hub::{HubConfig, HubServer, MicrokernelHub, SessionContext};
use owod::log_store::{LogKind, LogQueryFilter};
use owod::registry::OwnerIdentity;
use serde_json::{json, Map, Value};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new(tag: &str) -> TestResult<Self> {
        let base = PathBuf::from("/tmp");
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!("o36-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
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

struct FakeClock {
    now_ms: AtomicU64,
}

impl FakeClock {
    fn new(start_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(start_ms),
        }
    }

    fn advance(&self, delta_ms: u64) {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }

    fn sleep(&self, dur: Duration) {
        self.advance(u64::try_from(dur.as_millis()).unwrap_or(u64::MAX));
    }
}

fn to_map(val: Value) -> TestResult<Map<String, Value>> {
    match val {
        Value::Object(m) => Ok(m),
        other => Err(format!("expected JSON object, got {other:?}").into()),
    }
}

fn connect_client(
    sock_path: &Path,
    role: PeerRole,
    instance_id: &str,
    service_id: Option<&str>,
    scm_rights: bool,
) -> TestResult<CtlClient<std::os::unix::net::UnixStream>> {
    let mut client = CtlClient::connect(sock_path, Duration::from_secs(5))?;
    let mut features = vec![
        FEATURE_RPC_CANCEL.to_owned(),
        FEATURE_INBAND_STREAMS.to_owned(),
    ];
    if scm_rights {
        features.push(FEATURE_SCM_RIGHTS.to_owned());
    }
    let hello = HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role,
        client: ClientIdentity {
            service_id: service_id.map(str::to_owned),
            version: "2.0.0".to_owned(),
            pid: std::process::id(),
            instance_id: instance_id.to_owned(),
        },
        capabilities: vec![
            "commands".into(),
            "state.publish".into(),
            "stream.open".into(),
        ],
        features,
        required_features: Vec::new(),
    };
    let _ = client.handshake(&hello)?;
    Ok(client)
}

fn sample_register_params(service_id: &str, pid: u32) -> RegisterParams {
    RegisterParams {
        service_id: service_id.to_owned(),
        version: "2.0.0".to_owned(),
        pid,
        host_id: None,
        capabilities: vec!["commands".into(), "state".into()],
        abilities: AbilityManifest::default(),
        extra: Map::new(),
    }
}

fn count_open_fds_for_inode(dev: u64, ino: u64) -> TestResult<usize> {
    let mut matches = 0usize;
    for entry_res in fs::read_dir("/dev/fd")? {
        let Ok(entry) = entry_res else { continue };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(fd) = name.parse::<RawFd>() else {
            continue;
        };
        // SAFETY: `libc::stat` is a plain POD struct.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fstat` safely probes whether `fd` is still open and returns its (dev, ino).
        if unsafe { libc::fstat(fd, &mut st) } == 0
            && u64::try_from(st.st_dev).ok() == Some(dev)
            && st.st_ino == ino
        {
            matches += 1;
        }
    }
    Ok(matches)
}

fn send_two_fds_raw(sock_fd: RawFd, payload: &[u8], fds: [RawFd; 2]) -> TestResult<()> {
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr() as *mut libc::c_void,
        iov_len: payload.len(),
    };
    let fd_bytes = (2 * size_of::<RawFd>()) as libc::c_uint;
    // SAFETY: `CMSG_SPACE` is a pure size calculation.
    let cmsg_space = unsafe { libc::CMSG_SPACE(fd_bytes) } as usize;
    let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(size_of::<u64>())];
    // SAFETY: `msghdr` is POD and zero-initializable.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
    msg.msg_controllen = cmsg_space as _;

    // SAFETY: `cmsg_buf` is aligned and sized for 2 `RawFd` values.
    let cmsg_nn =
        NonNull::new(unsafe { libc::CMSG_FIRSTHDR(&msg) }).ok_or("CMSG_FIRSTHDR returned null")?;
    let cmsg = cmsg_nn.as_ptr();
    unsafe {
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes) as _;
        let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
        std::ptr::write_unaligned(data, fds[0]);
        std::ptr::write_unaligned(data.add(1), fds[1]);
    }
    // SAFETY: `msg`, `iov`, and `cmsg_buf` remain live for the duration of `sendmsg`.
    let rc = unsafe { libc::sendmsg(sock_fd, &msg, 0) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn is_fd_cloexec(fd: RawFd) -> TestResult<bool> {
    // SAFETY: `F_GETFD` inspects descriptor flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok((flags & libc::FD_CLOEXEC) != 0)
}

#[test]
fn rlimit_nofile_raises_soft_limit_to_at_least_4096_bounded_by_hard_limit() -> TestResult {
    let report = owod::raise_rlimit_nofile(owod::TARGET_RLIMIT_NOFILE)?;
    let expected_floor = if report.hard_limit == libc::RLIM_INFINITY {
        owod::TARGET_RLIMIT_NOFILE
    } else {
        owod::TARGET_RLIMIT_NOFILE.min(report.hard_limit)
    };
    assert!(
        report.effective_soft >= expected_floor,
        "expected soft RLIMIT_NOFILE >= {expected_floor}, got {}",
        report.effective_soft
    );

    let mut current = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `current` is a writable `libc::rlimit`.
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut current) };
    assert_eq!(rc, 0);
    assert!(current.rlim_cur >= expected_floor);
    Ok(())
}

#[test]
fn stream_open_blob_relays_readonly_fd_drops_hub_copy_and_rejects_bad_fds() -> TestResult {
    let tmp = ScratchDir::new("blob-relay")?;
    let sock_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp.path().join("data")))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let mut svc_client = connect_client(
        &sock_path,
        PeerRole::Product,
        "svc-blob",
        Some("blobd"),
        true,
    )?;
    let _ = svc_client.call(
        "service.register",
        to_map(serde_json::to_value(sample_register_params(
            "blobd",
            std::process::id(),
        ))?)?,
    )?;
    let mut svc_io = svc_client.into_inner();

    let caller = connect_client(&sock_path, PeerRole::Client, "cli-blob", None, true)?;
    let mut caller_io = caller.into_inner();

    let blob_path = tmp.path().join("sample-blob.bin");
    let expected_bytes = b"owo-v2-blob-payload-readonly-verified-1234567890";
    fs::write(&blob_path, expected_bytes)?;
    let blob_meta = fs::metadata(&blob_path)?;
    let (blob_dev, blob_ino) = (blob_meta.dev(), blob_meta.ino());
    assert_eq!(count_open_fds_for_inode(blob_dev, blob_ino)?, 0);

    // 1. Valid `O_RDONLY` regular file FD over `stream.open` (`transport: "fd", fd_kind: "blob"`).
    {
        let ro_file = File::open(&blob_path)?;
        let req = Envelope::Req {
            id: 3,
            method: "stream.open".into(),
            params: to_map(json!({
                "service_id": "blobd",
                "purpose": "artifact.upload",
                "transports": ["fd"],
                "fd_kind": "blob"
            }))?,
        };
        write_frame(&mut caller_io, &req, MAX_FRAME_BYTES)?;
        send_stream_fd(caller_io.as_raw_fd(), b"BLOB", ro_file.as_fd())?;
        drop(ro_file);

        let res = read_frame(&mut caller_io, MAX_FRAME_BYTES)?;
        let Envelope::ResOk { id, result } = res else {
            return Err(format!("expected ResOk for blob stream.open, got {res:?}").into());
        };
        assert_eq!(id, 3);
        let opened: StreamOpenResult = serde_json::from_value(Value::Object(result))?;
        assert_eq!(opened.transport, StreamTransport::Fd);
        assert_eq!(opened.fd_kind, Some(StreamFdKind::Blob));

        let notify = read_frame(&mut svc_io, MAX_FRAME_BYTES)?;
        match notify {
            Envelope::Notify { method, params, .. } => {
                assert_eq!(method, "stream.open");
                assert_eq!(params.get("fd_kind"), Some(&Value::String("blob".into())));
                assert_eq!(
                    params.get("stream_id"),
                    Some(&Value::from(opened.stream_id))
                );
            }
            other => return Err(format!("expected stream.open notify, got {other:?}").into()),
        }

        let mut tag = [0u8; 4];
        let (n, rx_blob_fd) = recv_stream_fd(svc_io.as_raw_fd(), &mut tag, StreamFdKind::Blob)?;
        assert_eq!(n, 4);
        assert_eq!(u32::from_be_bytes(tag), opened.stream_id);
        assert!(
            is_fd_cloexec(rx_blob_fd.as_raw_fd())?,
            "relayed blob FD must have FD_CLOEXEC set"
        );

        let mut received_file = File::from(rx_blob_fd);
        let mut got_bytes = Vec::new();
        received_file.read_to_end(&mut got_bytes)?;
        assert_eq!(got_bytes.as_slice(), expected_bytes);
        drop(received_file);
    }

    // Verify `owod` dropped its relayed copy cleanly (zero open FDs remain for the blob inode).
    assert_eq!(
        count_open_fds_for_inode(blob_dev, blob_ino)?,
        0,
        "owod retained an open FD for the relayed blob file"
    );

    // 2. Writable `O_RDWR` regular file MUST fail closed with `INVALID_FRAME`.
    {
        let rw_file = OpenOptions::new().read(true).write(true).open(&blob_path)?;
        let req = Envelope::Req {
            id: 5,
            method: "stream.open".into(),
            params: to_map(json!({
                "service_id": "blobd",
                "purpose": "artifact.bad_rw",
                "transports": ["fd"],
                "fd_kind": "blob"
            }))?,
        };
        write_frame(&mut caller_io, &req, MAX_FRAME_BYTES)?;
        send_stream_fd(caller_io.as_raw_fd(), b"BLOB", rw_file.as_fd())?;
        drop(rw_file);

        let res = read_frame(&mut caller_io, MAX_FRAME_BYTES)?;
        match res {
            Envelope::ResErr { id, error } => {
                assert_eq!(id, 5);
                assert_eq!(error.code, ErrorCode::InvalidFrame);
            }
            other => {
                return Err(format!("expected INVALID_FRAME for O_RDWR blob, got {other:?}").into())
            }
        }
    }

    // 3. Sending `> 1` FDs (2 FDs in one `SCM_RIGHTS` cmsg) MUST fail closed with `INVALID_FRAME`
    //    and leak zero FDs.
    {
        let f1 = File::open(&blob_path)?;
        let f2 = File::open(&blob_path)?;
        let req = Envelope::Req {
            id: 7,
            method: "stream.open".into(),
            params: to_map(json!({
                "service_id": "blobd",
                "purpose": "artifact.two_fds",
                "transports": ["fd"],
                "fd_kind": "blob"
            }))?,
        };
        write_frame(&mut caller_io, &req, MAX_FRAME_BYTES)?;
        send_two_fds_raw(
            caller_io.as_raw_fd(),
            b"BLOB",
            [f1.as_raw_fd(), f2.as_raw_fd()],
        )?;
        drop(f1);
        drop(f2);

        let res = read_frame(&mut caller_io, MAX_FRAME_BYTES)?;
        match res {
            Envelope::ResErr { id, error } => {
                assert_eq!(id, 7);
                assert_eq!(error.code, ErrorCode::InvalidFrame);
            }
            other => {
                return Err(
                    format!("expected INVALID_FRAME for >1 blob FDs, got {other:?}").into(),
                );
            }
        }
    }

    // 4. Sending `0` FDs (plain bytes without `SCM_RIGHTS`) MUST fail closed with `INVALID_FRAME`.
    {
        let req = Envelope::Req {
            id: 9,
            method: "stream.open".into(),
            params: to_map(json!({
                "service_id": "blobd",
                "purpose": "artifact.zero_fds",
                "transports": ["fd"],
                "fd_kind": "blob"
            }))?,
        };
        write_frame(&mut caller_io, &req, MAX_FRAME_BYTES)?;
        caller_io.write_all(b"NOFD")?;
        caller_io.flush()?;

        let res = read_frame(&mut caller_io, MAX_FRAME_BYTES)?;
        match res {
            Envelope::ResErr { id, error } => {
                assert_eq!(id, 9);
                assert_eq!(error.code, ErrorCode::InvalidFrame);
            }
            other => {
                return Err(format!("expected INVALID_FRAME for 0 blob FDs, got {other:?}").into())
            }
        }
    }

    assert_eq!(
        count_open_fds_for_inode(blob_dev, blob_ino)?,
        0,
        "owod leaked an FD on rejected blob handoffs"
    );

    server.stop();
    Ok(())
}

#[test]
fn wire_replay_journal_records_mutating_rpcs_with_redacted_secrets_and_checkpoints() -> TestResult {
    let tmp = ScratchDir::new("wire-replay")?;
    let sock_path = tmp.path().join("owod.sock");
    let clock = Arc::new(FakeClock::new(10_000));
    let hub = MicrokernelHub::open_with_clock(
        HubConfig::in_dir(&tmp.path().join("data")),
        clock.clone(),
    )?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    // Register a target product service to receive `service.call` and publish state.
    let mut svc = connect_client(
        &sock_path,
        PeerRole::Product,
        "svc-echo",
        Some("echo"),
        false,
    )?;
    let _ = svc.call(
        "service.register",
        to_map(serde_json::to_value(sample_register_params(
            "echo",
            std::process::id(),
        ))?)?,
    )?;

    let mut cli = connect_client(&sock_path, PeerRole::Client, "cli-replay", None, false)?;

    // 1. `config.set` (normal display.biome change)
    clock.advance(50);
    let _ = cli.call(
        "config.set",
        to_map(json!({
            "entries": [{ "key": "display.biome", "value": "ancient-temple" }]
        }))?,
    )?;

    // 2. `state.publish` from registered service
    clock.advance(50);
    let _ = svc.call(
        "state.publish",
        to_map(json!({
            "service_id": "echo",
            "key": "status",
            "summary_state": "working",
            "payload": { "ok": true, "token": "ghp_supersecret1234567890" }
        }))?,
    )?;

    // 3. `service.call` with a sensitive field in arguments — answer from a background thread.
    clock.advance(50);
    let mut svc_io = svc.into_inner();
    let responder = std::thread::spawn(move || -> Result<(), String> {
        let env = read_frame(&mut svc_io, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;
        if let Envelope::Req { id, method, .. } = env {
            if method != "service.call" {
                return Err(format!("expected service.call, got {method}"));
            }
            let mut res = Map::new();
            res.insert("pong".into(), Value::Bool(true));
            write_frame(
                &mut svc_io,
                &Envelope::ResOk { id, result: res },
                MAX_FRAME_BYTES,
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(())
    });

    let call_res = cli.call(
        "service.call",
        to_map(json!({
            "service_id": "echo",
            "action": "ping",
            "arguments": { "api_key": "sk-ant-topsecret-value", "note": "hello" }
        }))?,
    )?;
    assert_eq!(call_res.get("pong"), Some(&Value::Bool(true)));
    responder
        .join()
        .map_err(|_| "responder thread panicked")?
        .map_err(std::io::Error::other)?;

    // 4. Query `owo-log.db` via `log.query` (`kind: "rpc"`) and verify all 6 wire-replay fields.
    let queried = cli.call(
        "log.query",
        to_map(json!({
            "kind": "rpc",
            "limit": 50
        }))?,
    )?;
    let records = queried
        .get("records")
        .and_then(Value::as_array)
        .ok_or("log.query response missing records array")?;
    assert_eq!(
        records.len(),
        4,
        "expected 4 RPC replay records (config.set, state.publish, service.call, service.call.ok), got {records:?}"
    );

    let methods: Vec<&str> = records
        .iter()
        .filter_map(|r| r.get("message").and_then(Value::as_str))
        .collect();
    assert_eq!(
        methods,
        vec![
            "config.set",
            "state.publish",
            "service.call",
            "service.call.ok"
        ]
    );

    for rec in records {
        assert_eq!(rec.get("kind"), Some(&Value::String("rpc".into())));
        let seq = rec.get("seq").and_then(Value::as_u64).unwrap_or(0);
        assert!(seq >= 1, "seq must be >= 1");
        let ts_mono_ns = rec.get("ts_mono_ns").and_then(Value::as_u64).unwrap_or(0);
        assert!(ts_mono_ns >= 10_000_000_000, "ts_mono_ns missing or zero");
        let payload = rec
            .get("payload")
            .and_then(Value::as_object)
            .ok_or("missing payload object")?;
        assert!(payload.get("actor").and_then(Value::as_str).is_some());
        assert!(payload.get("method").and_then(Value::as_str).is_some());
        assert!(payload
            .get("params_redacted")
            .and_then(Value::as_object)
            .is_some());
        assert!(
            payload
                .get("config_rev")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                >= 1,
            "config_rev must reflect post-config.set rev >= 1"
        );
    }

    // Verify raw secrets were scrubbed completely across all recorded wire-replay entries.
    let serialized = serde_json::to_string(records)?;
    assert!(!serialized.contains("ghp_supersecret"));
    assert!(!serialized.contains("sk-ant-topsecret"));
    assert!(serialized.contains(REDACTED));

    // 5. Verify periodic compact `StateTable` checkpoint fires at 64 mutating RPCs.
    {
        let hub_handle = server.hub_handle().ok_or("hub handle missing")?;
        let mut guard = hub_handle.lock().map_err(|_| "hub lock poisoned")?;
        let mut ctx = SessionContext {
            session_id: "ses_checkpoint_test".into(),
            client_id: "checkpoint-client".into(),
            subscriber_id: 99,
            role: PeerRole::Client,
            service_id: None,
            owner: OwnerIdentity::new(std::process::id() as i32, 1),
            direct_local_socket: true,
            negotiated_features: Vec::new(),
            peer_code_signing: None,
            protocol_version: None,
            negotiated_protocol_version: None,
            protocol_compat: None,
        };
        for idx in 0..64 {
            let biome = if idx % 2 == 0 {
                "slate-dark"
            } else {
                "ancient-temple"
            };
            let _ = guard.dispatch_request(
                &mut ctx,
                "config.set",
                to_map(json!({
                    "entries": [{ "key": "display.biome", "value": biome }]
                }))?,
            )?;
        }
    }

    let state_logs = cli.call(
        "log.query",
        to_map(json!({
            "kind": "state",
            "limit": 20
        }))?,
    )?;
    let state_records = state_logs
        .get("records")
        .and_then(Value::as_array)
        .ok_or("missing state records")?;
    assert!(
        state_records
            .iter()
            .any(|r| r.get("message") == Some(&Value::String("state.checkpoint".into()))),
        "expected periodic state.checkpoint record after 64 mutating RPCs"
    );

    let _ = LogKind::Rpc;
    let _ = LogQueryFilter::default();
    server.stop();
    Ok(())
}

#[test]
fn config_store_imports_legacy_owo_toml_and_rejects_plaintext_secrets() -> TestResult {
    let tmp = ScratchDir::new("legacy-toml")?;
    let db_path = tmp.path().join("owo.db");
    let mut store = ConfigStore::open(&db_path)?;

    let legacy_toml = r#"
[display]
mode = "fun"
audio = true

[auth]
api_key = "sk-ant-never-store-in-db"
oauth_token = "keychain://owo.auth/primary"
"#;

    let report = store.import_legacy_owo_toml(legacy_toml, "owo-doctor", Some("cli".into()))?;
    assert_eq!(
        report.imported_keys,
        vec![
            "display.mode".to_owned(),
            "display.audio".to_owned(),
            "auth.oauth_token".to_owned(),
        ]
    );
    assert_eq!(report.rejected_secrets.len(), 1);
    assert_eq!(report.rejected_secrets[0].key, "auth.api_key");
    let outcome = report.outcome.ok_or("expected ConfigWriteOutcome")?;
    assert!(outcome.config_rev >= 1);

    // Non-secret keys and keychain ref landed in `config_kv`; plaintext secret did NOT.
    assert_eq!(
        store.get("display.mode")?.map(|s| s.value),
        Some(Value::String("fun".into()))
    );
    assert_eq!(
        store.get("display.audio")?.map(|s| s.value),
        Some(Value::Bool(true))
    );
    assert_eq!(
        store.get("auth.oauth_token")?.map(|s| s.value),
        Some(Value::String("keychain://owo.auth/primary".into()))
    );
    assert!(store.get("auth.api_key")?.is_none());

    // `config_history` stamped with `legacy-owo-toml` tag.
    let history = store.history(&ConfigHistoryFilter::default())?;
    assert!(
        history
            .iter()
            .any(|row| row.tag.as_deref() == Some(LEGACY_TOML_IMPORT_TAG)),
        "expected config_history tag '{LEGACY_TOML_IMPORT_TAG}', got {history:?}"
    );
    Ok(())
}

#[test]
fn hw_draw_and_asset_upload_calls_do_not_flood_log_db_or_fts() -> TestResult {
    let tmp = ScratchDir::new("hw-draw-journal")?;
    let sock_path = tmp.path().join("owod.sock");
    let clock = Arc::new(FakeClock::new(20_000));
    let data_dir = tmp.path().join("data");
    let components_dir = data_dir.join("components");
    fs::create_dir_all(&components_dir)?;
    fs::set_permissions(&components_dir, fs::Permissions::from_mode(0o700))?;
    // Isolated hubs scan only `{data}/components`. Journal skip is declared on the hw
    // component manifest (`kernel.commands.draw` / `asset_upload`), not hardcoded in owod.
    let manifest_path = components_dir.join("hw.json");
    fs::write(
        &manifest_path,
        include_str!("../../owo-hw-broker/owo-component.json"),
    )?;
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600))?;
    let hub = MicrokernelHub::open_with_clock(HubConfig::in_dir(&data_dir), clock.clone())?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    // Register a mock `hw` service that answers 71 forwarded `service.call` RPCs.
    let mut hw_svc = connect_client(&sock_path, PeerRole::Product, "svc-hw", Some("hw"), false)?;
    let _ = hw_svc.call(
        "service.register",
        to_map(serde_json::to_value(sample_register_params(
            "hw",
            std::process::id(),
        ))?)?,
    )?;

    let mut hw_io = hw_svc.into_inner();
    let total_calls = 71usize;
    let responder = std::thread::spawn(move || -> Result<usize, String> {
        let mut handled = 0usize;
        while handled < total_calls {
            let env = read_frame(&mut hw_io, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;
            if let Envelope::Req { id, method, .. } = env {
                if method != "service.call" {
                    return Err(format!("expected service.call, got {method}"));
                }
                let mut res = Map::new();
                res.insert("ok".into(), Value::Bool(true));
                write_frame(
                    &mut hw_io,
                    &Envelope::ResOk { id, result: res },
                    MAX_FRAME_BYTES,
                )
                .map_err(|e| e.to_string())?;
                handled += 1;
            }
        }
        Ok(handled)
    });

    let mut cli = connect_client(&sock_path, PeerRole::Client, "cli-hw-log", None, false)?;

    // 1. Control RPC: `hw.lease_acquire` (MUST still be journaled).
    let res = cli.call(
        "service.call",
        to_map(json!({
            "service_id": "hw",
            "action": "lease_acquire",
            "arguments": { "tier": 1, "owner_id": "buddy" }
        }))?,
    )?;
    assert_eq!(res.get("ok"), Some(&Value::Bool(true)));

    // 2. Bulk asset upload: `hw.asset_upload` (MUST be forwarded, MUST NOT journal pixels).
    let res = cli.call(
        "service.call",
        to_map(json!({
            "service_id": "hw",
            "action": "asset_upload",
            "arguments": {
                "width": 16,
                "height": 16,
                "pixels_rgb565": vec![0x1234u16; 256]
            }
        }))?,
    )?;
    assert_eq!(res.get("ok"), Some(&Value::Bool(true)));

    // 3. 68 bulk `hw.draw` frames each with 25 draw commands (below 4 KiB raw JSON size!).
    let mut commands = Vec::with_capacity(25);
    commands.push(json!({ "op": "clear", "color_rgb565": 4164 }));
    for idx in 0..23 {
        commands.push(json!({
            "op": "draw_text",
            "x": 16,
            "y": 16 + idx * 14,
            "text": format!("sentinel_draw_token_xyz_{idx}"),
            "color_rgb565": 65535,
            "scale": 1
        }));
    }
    commands.push(json!({ "op": "present" }));
    for _ in 0..68 {
        let res = cli.call(
            "service.call",
            to_map(json!({
                "service_id": "hw",
                "action": "draw",
                "arguments": {
                    "lease_id": "lease_t1_000001",
                    "commands": commands
                }
            }))?,
        )?;
        assert_eq!(res.get("ok"), Some(&Value::Bool(true)));
    }

    // 4. Control RPC: `hw.lease_release` (MUST still be journaled).
    let res = cli.call(
        "service.call",
        to_map(json!({
            "service_id": "hw",
            "action": "lease_release",
            "arguments": { "lease_id": "lease_t1_000001", "owner_id": "buddy" }
        }))?,
    )?;
    assert_eq!(res.get("ok"), Some(&Value::Bool(true)));

    let handled = responder
        .join()
        .map_err(|_| "hw responder panicked")?
        .map_err(std::io::Error::other)?;
    assert_eq!(handled, total_calls);

    // Verify `owo-log.db` recorded ONLY the 2 control RPCs (zero `hw.draw` / `hw.asset_upload`).
    let rpc_res = cli.call(
        "log.query",
        to_map(json!({
            "kind": "rpc",
            "limit": 100
        }))?,
    )?;
    let rpc_records = rpc_res
        .get("records")
        .and_then(Value::as_array)
        .ok_or("missing rpc records")?;
    let actions: Vec<&str> = rpc_records
        .iter()
        .filter_map(|r| {
            r.get("payload")
                .and_then(|p| p.get("params_redacted"))
                .and_then(|pr| pr.get("action"))
                .and_then(Value::as_str)
        })
        .collect();
    assert_eq!(
        actions,
        vec!["lease_acquire", "lease_release"],
        "expected only control RPCs in owo-log.db, got {rpc_records:?}"
    );

    // Verify `logs_fts` contains zero tokens from `hw.draw` command arrays.
    let fts_res = cli.call(
        "log.query",
        to_map(json!({
            "fts_query": "sentinel_draw_token_xyz_0",
            "limit": 20
        }))?,
    )?;
    let fts_records = fts_res
        .get("records")
        .and_then(Value::as_array)
        .ok_or("missing fts records")?;
    assert!(
        fts_records.is_empty(),
        "hw.draw command text must not enter logs_fts; got {fts_records:?}"
    );

    // Verify 68 `hw.draw` calls did not advance `rpc_journal_count` to trigger a `state.checkpoint`.
    let state_res = cli.call(
        "log.query",
        to_map(json!({
            "kind": "state",
            "limit": 20
        }))?,
    )?;
    let state_records = state_res
        .get("records")
        .and_then(Value::as_array)
        .ok_or("missing state records")?;
    assert!(
        state_records.is_empty(),
        "skipped hw.draw calls must not trigger periodic state.checkpoint dumps; got {state_records:?}"
    );

    server.stop();
    Ok(())
}
