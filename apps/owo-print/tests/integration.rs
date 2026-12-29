// SPDX-License-Identifier: Apache-2.0

//! Focused offline daemon lifecycle, fault-injection, and manifest integration tests:
//! - Reconnect with exponential backoff after an `owod` socket drop (fresh `instance_id`)
//! - Graceful `SIGTERM` shutdown exit (`ExitCode::SUCCESS`) of the `owo-printd` binary
//! - Offline `run_daemon_session` reactive `state.publish`, `service.call` error framing, and
//!   unsupported top-level RPC method (`METHOD_NOT_FOUND`) coverage
//! - `owo-component.json` v2 schema conformance
//!
//! Full end-to-end `owod` v2 wire protocol, CLI, MCP, `StateTable`, `SCREAMING_SNAKE_CASE` error,
//! and `stream.open` SHM conformance live in `tests/owod_conformance.rs` against real `owod`/`owo`.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

mod common;

use async_trait::async_trait;
use common::{
    accept_mock_owod_handshake, read_json_frame, valid_hello_ok_result, write_json_frame,
};
use owo_printd::core::LocalNetworkStatus;
use owo_printd::core::backend::{CameraFrameStream, PrinterBackend, ProgressCallback};
use owo_printd::core::domain::{
    GcodeState, HmsAlert, HmsSeverity, PrinterCommand, PrinterTelemetry, UploadTarget,
    UploadedProjectFile,
};
use owo_printd::core::error::PrintError;
use owo_printd::daemon::{
    BackoffConfig, DaemonConnectOptions, PermReportHandle, connect_and_run, run_daemon_session,
};
use owo_printd::models::ModelLibrary;
use owo_printd::service::{PRINT_STATUS_STATE_KEY, PrintService, PrinterEntry};
use serde_json::{Value, json};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> std::io::Result<Self> {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/{prefix}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard {
    child: Option<Child>,
    reaped: bool,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self {
            child: Some(child),
            reaped: false,
        }
    }

    fn id(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    fn take(mut self) -> Option<Child> {
        self.reaped = true;
        self.child.take()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        if let Some(mut child) = self.child.take() {
            if matches!(child.try_wait(), Ok(Some(_))) {
                self.reaped = true;
                return;
            }
            if let Ok(pid) = i32::try_from(child.id())
                && pid > 0
            {
                // SAFETY: sending SIGTERM to our own live, unreaped test child process PID.
                unsafe {
                    let _ = libc::kill(pid, libc::SIGTERM);
                }
            }
            for _ in 0..20 {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    self.reaped = true;
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            let _ = child.kill();
            let _ = child.wait();
            self.reaped = true;
        }
    }
}

struct WatchOnlyBackend {
    telem_tx: watch::Sender<Option<PrinterTelemetry>>,
}

impl WatchOnlyBackend {
    fn new(initial: PrinterTelemetry) -> Self {
        let (telem_tx, _) = watch::channel(Some(initial));
        Self { telem_tx }
    }

    fn push_telemetry(&self, telemetry: PrinterTelemetry) {
        let _ = self.telem_tx.send(Some(telemetry));
    }
}

#[async_trait]
impl PrinterBackend for WatchOnlyBackend {
    async fn connect(&self) -> Result<(), PrintError> {
        Ok(())
    }

    async fn disconnect(&self) -> Result<(), PrintError> {
        Ok(())
    }

    fn telemetry_receiver(&self) -> watch::Receiver<Option<PrinterTelemetry>> {
        self.telem_tx.subscribe()
    }

    async fn send_command(&self, _cmd: PrinterCommand) -> Result<(), PrintError> {
        Ok(())
    }

    async fn upload_3mf(
        &self,
        _file: File,
        target: UploadTarget,
        _plate_index: u32,
        _on_progress: ProgressCallback,
    ) -> Result<UploadedProjectFile, PrintError> {
        Ok(UploadedProjectFile {
            remote_path: format!("/{}", target.remote_filename),
            project_url: format!("file:///mnt/sdcard/{}", target.remote_filename),
            bytes_written: 0,
            sha256_hex: "0".repeat(64),
        })
    }

    async fn start_camera_stream(&self) -> Result<CameraFrameStream, PrintError> {
        let (_tx, rx) = mpsc::channel(1);
        Ok(rx)
    }
}

async fn accept_minimal_handshake_with_printers(
    server: &mut UnixStream,
    expected_printers: usize,
    hub_epoch: u64,
) -> Result<(Value, Vec<Value>), Box<dyn std::error::Error>> {
    accept_mock_owod_handshake(server, expected_printers, hub_epoch)
        .await
        .map_err(|e| -> Box<dyn std::error::Error> { e })
}

async fn accept_minimal_handshake(
    server: &mut UnixStream,
) -> Result<Value, Box<dyn std::error::Error>> {
    let (hello, _) = accept_minimal_handshake_with_printers(server, 0, 1).await?;
    Ok(hello)
}

#[tokio::test]
async fn daemon_reconnects_after_owod_socket_drop() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let base = TempDirGuard::new("opd-reconn")?;
    fs::set_permissions(base.path(), fs::Permissions::from_mode(0o700))?;
    let sock_path = base.path().join("owod.sock");

    let models = ModelLibrary::open(base.path().join("models"))?;
    let svc = Arc::new(PrintService::new(models));
    let listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let sock_clone = sock_path.clone();
    let svc_clone = Arc::clone(&svc);
    let cfg = BackoffConfig {
        initial_ms: 50,
        max_ms: 200,
        jitter_pct: 0,
    };
    let daemon_task = tokio::spawn(async move {
        connect_and_run(
            &sock_clone,
            svc_clone,
            DaemonConnectOptions {
                backoff: cfg,
                shutdown: Some(shutdown_rx),
                ..DaemonConnectOptions::default()
            },
        )
        .await
    });

    // Session 1: accept, handshake, then drop the socket to simulate an abrupt owod restart.
    let (mut conn1, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept()).await??;
    let hello1 = accept_minimal_handshake(&mut conn1).await?;
    drop(conn1);

    // Session 2: daemon must automatically reconnect with a fresh instance_id.
    let (mut conn2, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await??;
    let hello2 = accept_minimal_handshake(&mut conn2).await?;
    assert_ne!(
        hello1["params"]["client"]["instance_id"],
        hello2["params"]["client"]["instance_id"]
    );

    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), daemon_task).await???;
    drop(conn2);
    drop(listener);
    Ok(())
}

#[tokio::test]
async fn daemon_binary_exits_gracefully_on_sigterm() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let base = TempDirGuard::new("opd-sigterm")?;
    fs::set_permissions(base.path(), fs::Permissions::from_mode(0o700))?;
    let sock_path = base.path().join("owod.sock");
    let listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;

    let bin_path = env!("CARGO_BIN_EXE_owo-printd");
    let child = ChildGuard::new(
        Command::new(bin_path)
            .arg("--socket")
            .arg(&sock_path)
            .env("OWO_HOME", base.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );

    let (mut conn, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept()).await??;
    let _ = accept_minimal_handshake(&mut conn).await?;

    let child_pid = i32::try_from(child.id().ok_or("missing child pid")?)?;
    assert!(child_pid > 0, "expected positive child pid");
    // SAFETY: sending SIGTERM to our own live spawned child process PID.
    let rc = unsafe { libc::kill(child_pid, libc::SIGTERM) };
    assert_eq!(rc, 0, "libc::kill(SIGTERM) failed");

    let mut raw_child = child.take().ok_or("child already taken")?;
    let status = tokio::task::spawn_blocking(move || {
        for _ in 0..60 {
            if let Some(st) = raw_child.try_wait()? {
                return Ok::<_, std::io::Error>(st);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = raw_child.kill();
        raw_child.wait()
    })
    .await??;

    assert!(
        status.success(),
        "owo-printd should exit cleanly (code 0) on SIGTERM, got: {status}"
    );

    drop(conn);
    drop(listener);
    Ok(())
}

#[tokio::test]
async fn offline_session_publishes_reactive_state_and_frames_errors()
-> Result<(), Box<dyn std::error::Error>> {
    let base = TempDirGuard::new("opd-sess")?;
    let models = ModelLibrary::open(base.path().join("models"))?;
    let backend = Arc::new(WatchOnlyBackend::new(PrinterTelemetry {
        gcode_state: GcodeState::Idle,
        ..PrinterTelemetry::default()
    }));
    let mut svc = PrintService::new(models);
    svc.register_printer(PrinterEntry {
        id: "h2c-offline".to_owned(),
        name: "Bambu H2C".to_owned(),
        model: "h2c".to_owned(),
        backend: Arc::clone(&backend) as Arc<dyn PrinterBackend>,
    });
    let svc = Arc::new(svc);

    let (mut server, client) = UnixStream::pair()?;
    let session = tokio::spawn(run_daemon_session(client, Arc::clone(&svc)));

    let (_, _) = accept_minimal_handshake_with_printers(&mut server, 1, 1).await?;

    // 1. Reactive state.publish (`print.status.h2c-offline` + `print.status` alias) + `events.emit` on backend telemetry change.
    backend.push_telemetry(PrinterTelemetry {
        gcode_state: GcodeState::Running,
        print_percent: Some(55),
        ..PrinterTelemetry::default()
    });
    let reactive_per_device =
        tokio::time::timeout(Duration::from_secs(2), read_json_frame(&mut server))
            .await??
            .ok_or("missing reactive per-device state.publish frame")?;
    assert_eq!(reactive_per_device["method"], json!("state.publish"));
    assert_eq!(
        reactive_per_device["params"]["key"],
        json!("print.status.h2c-offline")
    );
    assert_eq!(
        reactive_per_device["params"]["payload"]["state"],
        json!("printing")
    );
    assert_eq!(
        reactive_per_device["params"]["payload"]["progress_pct"],
        json!(55)
    );

    let reactive_alias = tokio::time::timeout(Duration::from_secs(2), read_json_frame(&mut server))
        .await??
        .ok_or("missing reactive default state.publish frame")?;
    assert_eq!(reactive_alias["method"], json!("state.publish"));
    assert_eq!(reactive_alias["params"]["key"], json!(PRINT_STATUS_STATE_KEY));
    assert_eq!(reactive_alias["params"]["payload"]["state"], json!("printing"));

    let transition_event =
        tokio::time::timeout(Duration::from_secs(2), read_json_frame(&mut server))
            .await??
            .ok_or("missing transition events.emit frame")?;
    assert_eq!(transition_event["method"], json!("events.emit"));
    assert_eq!(transition_event["params"]["topic"], json!(PRINT_STATUS_STATE_KEY));
    assert_eq!(
        transition_event["params"]["payload"]["previous_state"],
        json!("idle")
    );
    assert_eq!(
        transition_event["params"]["payload"]["state"],
        json!("printing")
    );

    // 2. Service error framing (`SCREAMING_SNAKE_CASE` INVALID_PARAMS).
    write_json_frame(
        &mut server,
        &json!({
            "type": "req",
            "id": 2,
            "method": "service.call",
            "params": { "action": "set_speed", "arguments": { "speed": "warp9" } },
        }),
    )
    .await?;
    let err_res = tokio::time::timeout(Duration::from_secs(2), read_json_frame(&mut server))
        .await??
        .ok_or("missing service.call error response")?;
    assert_eq!(err_res["id"], json!(2));
    assert_eq!(err_res["ok"], json!(false));
    assert_eq!(err_res["error"]["code"], json!("INVALID_PARAMS"));

    // 3. Unsupported inbound top-level RPC method -> METHOD_NOT_FOUND (unreachable via real owod).
    write_json_frame(
        &mut server,
        &json!({
            "type": "req",
            "id": 4,
            "method": "bogus.top_level_rpc",
            "params": {},
        }),
    )
    .await?;
    let method_err = tokio::time::timeout(Duration::from_secs(2), read_json_frame(&mut server))
        .await??
        .ok_or("missing top-level METHOD_NOT_FOUND response")?;
    assert_eq!(method_err["id"], json!(4));
    assert_eq!(method_err["ok"], json!(false));
    assert_eq!(method_err["error"]["code"], json!("METHOD_NOT_FOUND"));

    drop(server);
    tokio::time::timeout(Duration::from_secs(2), session).await???;
    Ok(())
}

#[test]
fn owo_component_manifest_conforms_to_v2_schema() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("owo-component.json");
    let raw = fs::read_to_string(&manifest_path)?;
    let manifest: Value = serde_json::from_str(&raw)?;

    assert_eq!(manifest["schema_version"], json!(2));
    assert_eq!(manifest["service_id"], json!("print"));
    assert_eq!(manifest["transport"], json!("owod"));
    assert_eq!(manifest["bundle_name"], json!("OwO Print.app"));
    assert_eq!(
        manifest["executable_rel"],
        json!("Contents/MacOS/owo-printd")
    );
    assert_eq!(manifest["launch"]["bundle_name"], json!("OwO Print.app"));
    assert_eq!(
        manifest["launch"]["executable_rel"],
        json!("Contents/MacOS/owo-printd")
    );
    assert_eq!(
        manifest["launch"]["keep_alive"],
        json!({ "SuccessfulExit": false })
    );
    assert_eq!(
        manifest["launch"]["associated_bundle_identifiers"],
        json!(["dev.owo.printd"]),
        "must bind LaunchAgent to OwO Print.app (dev.owo.printd), never Zone B1 dev.owo.mux"
    );

    let checks = manifest["doctor"]["checks"]
        .as_array()
        .ok_or("doctor.checks must be an array")?;
    let mode_check = checks
        .iter()
        .find(|c| c["kind"] == json!("mode_check"))
        .ok_or("missing mode_check doctor probe")?;
    assert_eq!(
        mode_check["target_rel"],
        json!("models"),
        "mode_check target_rel must be 'models' to avoid double-joining products/print"
    );

    let cmd_check = checks
        .iter()
        .find(|c| c["kind"] == json!("command"))
        .ok_or("missing kind='command' doctor probe for --doctor")?;
    assert!(cmd_check["id"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(
        manifest["doctor"]["bin_rel"],
        json!("Contents/MacOS/owo-printd")
    );
    assert_eq!(manifest["doctor"]["args"], json!(["--doctor"]));

    Ok(())
}

#[tokio::test]
async fn adversarial_connect_rejects_symlink_and_bad_modes_with_security_halt()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let base = TempDirGuard::new("opd-adv-mode")?;
    fs::set_permissions(base.path(), fs::Permissions::from_mode(0o700))?;
    let models = ModelLibrary::open(base.path().join("models"))?;
    let svc = Arc::new(PrintService::new(models));
    let cfg = BackoffConfig {
        initial_ms: 30_000,
        max_ms: 60_000,
        jitter_pct: 0,
    };

    // 1. World/group-accessible parent directory (0755) must halt immediately, not connect or retry.
    let bad_dir = base.path().join("bad-dir");
    fs::create_dir_all(&bad_dir)?;
    fs::set_permissions(&bad_dir, fs::Permissions::from_mode(0o755))?;
    let bad_dir_sock = bad_dir.join("owod.sock");
    let _bad_dir_listener = UnixListener::bind(&bad_dir_sock)?;
    fs::set_permissions(&bad_dir_sock, fs::Permissions::from_mode(0o600))?;
    let (_tx1, rx1) = watch::channel(false);
    let res_dir = tokio::time::timeout(
        Duration::from_secs(2),
        connect_and_run(
            &bad_dir_sock,
            Arc::clone(&svc),
            DaemonConnectOptions {
                backoff: cfg,
                shutdown: Some(rx1),
                ..DaemonConnectOptions::default()
            },
        ),
    )
    .await?;
    assert!(
        res_dir.as_ref().is_err_and(|e| e.is_security_halted()),
        "0755 socket parent dir must fail closed with SecurityHalted, got: {res_dir:?}"
    );

    // 2. Group/world-readable socket file (0644) in a 0700 dir must halt immediately.
    let good_dir = base.path().join("good-dir");
    fs::create_dir_all(&good_dir)?;
    fs::set_permissions(&good_dir, fs::Permissions::from_mode(0o700))?;
    let bad_sock = good_dir.join("owod.sock");
    let _bad_sock_listener = UnixListener::bind(&bad_sock)?;
    fs::set_permissions(&bad_sock, fs::Permissions::from_mode(0o644))?;
    let (_tx2, rx2) = watch::channel(false);
    let res_sock = tokio::time::timeout(
        Duration::from_secs(2),
        connect_and_run(
            &bad_sock,
            Arc::clone(&svc),
            DaemonConnectOptions {
                backoff: cfg,
                shutdown: Some(rx2),
                ..DaemonConnectOptions::default()
            },
        ),
    )
    .await?;
    assert!(
        res_sock.as_ref().is_err_and(|e| e.is_security_halted()),
        "0644 socket file must fail closed with SecurityHalted, got: {res_sock:?}"
    );

    // 3. Symlink socket path pointing to a 0600 socket must halt immediately.
    let real_sock = good_dir.join("real.sock");
    let _real_listener = UnixListener::bind(&real_sock)?;
    fs::set_permissions(&real_sock, fs::Permissions::from_mode(0o600))?;
    let sym_sock = good_dir.join("link.sock");
    symlink(&real_sock, &sym_sock)?;
    let (_tx3, rx3) = watch::channel(false);
    let res_sym = tokio::time::timeout(
        Duration::from_secs(2),
        connect_and_run(
            &sym_sock,
            Arc::clone(&svc),
            DaemonConnectOptions {
                backoff: cfg,
                shutdown: Some(rx3),
                ..DaemonConnectOptions::default()
            },
        ),
    )
    .await?;
    assert!(
        res_sym.as_ref().is_err_and(|e| e.is_security_halted()),
        "symlink socket must fail closed with SecurityHalted, got: {res_sym:?}"
    );

    // 4. Symlink parent directory must halt immediately.
    let sym_dir = base.path().join("sym-dir");
    symlink(&good_dir, &sym_dir)?;
    let sym_dir_sock = sym_dir.join("real.sock");
    let (_tx4, rx4) = watch::channel(false);
    let res_sym_dir = tokio::time::timeout(
        Duration::from_secs(2),
        connect_and_run(
            &sym_dir_sock,
            Arc::clone(&svc),
            DaemonConnectOptions {
                backoff: cfg,
                shutdown: Some(rx4),
                ..DaemonConnectOptions::default()
            },
        ),
    )
    .await?;
    assert!(
        res_sym_dir.as_ref().is_err_and(|e| e.is_security_halted()),
        "symlink parent dir must fail closed with SecurityHalted, got: {res_sym_dir:?}"
    );

    // 5. Untrusted peer (Team-ID mismatch under PeerAuthPolicy) must halt immediately.
    let untrusted_policy = owo_ctl::PeerAuthPolicy {
        verify_code_signing: true,
        required_team_id: Some("UNTRUSTED0".to_owned()),
        ..owo_ctl::PeerAuthPolicy::default()
    };
    let (_tx5, rx5) = watch::channel(false);
    let res_untrusted = tokio::time::timeout(
        Duration::from_secs(2),
        connect_and_run(
            &real_sock,
            Arc::clone(&svc),
            DaemonConnectOptions {
                backoff: cfg,
                peer_auth: Some(untrusted_policy),
                shutdown: Some(rx5),
                ..DaemonConnectOptions::default()
            },
        ),
    )
    .await?;
    assert!(
        res_untrusted
            .as_ref()
            .is_err_and(|e| e.is_security_halted()),
        "untrusted peer must fail closed with SecurityHalted, got: {res_untrusted:?}"
    );

    Ok(())
}

#[tokio::test]
async fn adversarial_framing_rejects_deep_json_and_reserved_header_bits()
-> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::AsyncWriteExt;

    // 1. JSON nesting depth > 64 (depth 65) must be rejected fail-closed by read_json_frame.
    let (mut writer, mut reader) = UnixStream::pair()?;
    let mut deep = String::new();
    for _ in 0..65 {
        deep.push('[');
    }
    for _ in 0..65 {
        deep.push(']');
    }
    let deep_bytes = deep.as_bytes();
    let len = u32::try_from(deep_bytes.len())?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(deep_bytes).await?;
    writer.flush().await?;

    let deep_res =
        tokio::time::timeout(Duration::from_secs(2), read_json_frame(&mut reader)).await?;
    assert!(
        deep_res.is_err(),
        "JSON depth 65 (> MAX_JSON_DEPTH=64) must be rejected, got: {deep_res:?}"
    );

    // 2. Reserved/non-JSON 0xC000_0000 header bits (bit 30 CBOR, bit 31 inband, both) must fail closed.
    for word in [0x4000_0002u32, 0x8000_0002u32, 0xC000_0002u32] {
        let (mut w, mut r) = UnixStream::pair()?;
        w.write_all(&word.to_be_bytes()).await?;
        w.write_all(b"{}").await?;
        w.flush().await?;
        let res = tokio::time::timeout(Duration::from_secs(2), read_json_frame(&mut r)).await?;
        assert!(
            res.is_err(),
            "frame header {word:#010x} must be rejected, got: {res:?}"
        );
    }

    // 3. Live run_daemon_session must also fail closed on overly deep inbound JSON frames.
    let base = TempDirGuard::new("opd-adv-sess")?;
    let models = ModelLibrary::open(base.path().join("models"))?;
    let svc = Arc::new(PrintService::new(models));
    let (mut server, client) = UnixStream::pair()?;
    let session = tokio::spawn(run_daemon_session(client, Arc::clone(&svc)));
    let _ = accept_minimal_handshake(&mut server).await?;

    server.write_all(&len.to_be_bytes()).await?;
    server.write_all(deep_bytes).await?;
    server.flush().await?;
    let sess_res = tokio::time::timeout(Duration::from_secs(2), session).await??;
    assert!(
        sess_res.is_err(),
        "live daemon session must reject JSON depth > 64, got: {sess_res:?}"
    );

    // 4. Live run_daemon_session must also fail closed on 0xC000_0000 reserved header words.
    let (mut server2, client2) = UnixStream::pair()?;
    let session2 = tokio::spawn(run_daemon_session(client2, svc));
    let _ = accept_minimal_handshake(&mut server2).await?;

    server2.write_all(&0xC000_0002u32.to_be_bytes()).await?;
    server2.write_all(b"{}").await?;
    server2.flush().await?;
    let sess_res2 = tokio::time::timeout(Duration::from_secs(2), session2).await??;
    assert!(
        sess_res2.is_err(),
        "live daemon session must reject 0xC000_0000 header, got: {sess_res2:?}"
    );

    Ok(())
}

#[tokio::test]
async fn adversarial_handshake_errors_halt_on_security_and_exit_cleanly_on_conflict()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let base = TempDirGuard::new("opd-adv-hs")?;
    fs::set_permissions(base.path(), fs::Permissions::from_mode(0o700))?;
    let models = ModelLibrary::open(base.path().join("models"))?;
    let svc = Arc::new(PrintService::new(models));
    let cfg = BackoffConfig {
        initial_ms: 30_000,
        max_ms: 60_000,
        jitter_pct: 0,
    };

    // 1. Invalid path (`..` traversal) fails immediately before entering reconnect loop.
    let (_tx_inv, rx_inv) = watch::channel(false);
    let inv_res = tokio::time::timeout(
        Duration::from_secs(2),
        connect_and_run(
            Path::new("/tmp/../etc/owod.sock"),
            Arc::clone(&svc),
            DaemonConnectOptions {
                backoff: cfg,
                shutdown: Some(rx_inv),
                ..DaemonConnectOptions::default()
            },
        ),
    )
    .await?;
    assert!(inv_res.is_err(), "traversal path must fail immediately");

    // 2. Handshake rejection with UNAUTHORIZED or PTY_ANCESTRY_DENIED halts with SecurityHalted.
    for code in ["UNAUTHORIZED", "PTY_ANCESTRY_DENIED"] {
        let sock_path = base.path().join(format!("{code}.sock"));
        let listener = UnixListener::bind(&sock_path)?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
        let server = tokio::spawn(async move {
            if let Ok((mut conn, _)) = listener.accept().await
                && let Ok(Some(hello)) = read_json_frame(&mut conn).await
            {
                let _ = write_json_frame(
                    &mut conn,
                    &json!({
                        "type": "res",
                        "id": hello["id"],
                        "ok": false,
                        "error": { "code": code, "message": "denied by policy" }
                    }),
                )
                .await;
            }
        });
        let (_tx, rx) = watch::channel(false);
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            connect_and_run(
                &sock_path,
                Arc::clone(&svc),
                DaemonConnectOptions {
                    backoff: cfg,
                    shutdown: Some(rx),
                    ..DaemonConnectOptions::default()
                },
            ),
        )
        .await?;
        assert!(
            res.as_ref().is_err_and(|e| e.is_security_halted()),
            "handshake {code} must trigger SecurityHalted without retry, got: {res:?}"
        );
        let _ = server.await;
    }

    // 3. service.register rejection with CONFLICT exits cleanly (Ok(()), zero retry).
    let conflict_sock = base.path().join("conflict.sock");
    let listener = UnixListener::bind(&conflict_sock)?;
    fs::set_permissions(&conflict_sock, fs::Permissions::from_mode(0o600))?;
    let server = tokio::spawn(async move {
        if let Ok((mut conn, _)) = listener.accept().await
            && let Ok(Some(hello)) = read_json_frame(&mut conn).await
        {
            let _ = write_json_frame(
                &mut conn,
                &json!({
                    "type": "res",
                    "id": hello["id"],
                    "ok": true,
                    "result": valid_hello_ok_result(1)
                }),
            )
            .await;
            if let Ok(Some(reg)) = read_json_frame(&mut conn).await {
                let _ = write_json_frame(
                    &mut conn,
                    &json!({
                        "type": "res",
                        "id": reg["id"],
                        "ok": false,
                        "error": { "code": "CONFLICT", "message": "already registered" }
                    }),
                )
                .await;
            }
        }
    });
    let (_tx_c, rx_c) = watch::channel(false);
    let conflict_res = tokio::time::timeout(
        Duration::from_secs(2),
        connect_and_run(
            &conflict_sock,
            svc,
            DaemonConnectOptions {
                backoff: cfg,
                shutdown: Some(rx_c),
                ..DaemonConnectOptions::default()
            },
        ),
    )
    .await?;
    assert!(
        conflict_res.is_ok(),
        "duplicate service CONFLICT must exit cleanly without retry, got: {conflict_res:?}"
    );
    let _ = server.await;

    Ok(())
}

#[tokio::test]
async fn get_status_and_state_publish_surface_print_error_and_hms_alerts()
-> Result<(), Box<dyn std::error::Error>> {
    let base = TempDirGuard::new("owo-print-status-err")?;
    let models = ModelLibrary::open(base.path().join("models"))?;
    let mut service = PrintService::new(models);
    let backend = Arc::new(WatchOnlyBackend::new(PrinterTelemetry {
        gcode_state: GcodeState::Pause,
        print_error: Some(0x0500_8051),
        hms_alerts: vec![HmsAlert {
            attr: 0x0500_0500,
            code: 0x0002_0051,
            severity: HmsSeverity::Serious,
            message: Some("Build plate mismatch".to_owned()),
        }],
        ..PrinterTelemetry::default()
    }));
    service.register_printer(PrinterEntry {
        id: "h2c-main".to_owned(),
        name: "Bambu H2C".to_owned(),
        model: "h2c".to_owned(),
        backend: Arc::clone(&backend) as Arc<dyn PrinterBackend>,
    });

    let (mut hub, daemon_sock) = UnixStream::pair()?;
    let daemon = tokio::spawn(run_daemon_session(daemon_sock, Arc::new(service)));

    // Complete hello + service.register handshake and verify initial state.publish frames.
    let (_, initial_pubs) = accept_minimal_handshake_with_printers(&mut hub, 1, 1).await?;
    let initial_pub = &initial_pubs[0];
    assert_eq!(initial_pub["method"], json!("state.publish"));
    assert_eq!(initial_pub["params"]["key"], json!(PRINT_STATUS_STATE_KEY));
    let init_payload = &initial_pub["params"]["payload"];
    assert_eq!(init_payload["state"], json!("paused"));
    assert_eq!(init_payload["print_error"], json!("05008051"));
    assert_eq!(
        init_payload["hms_alerts"][0]["code"],
        json!("0500-0500-0002-0051")
    );
    assert_eq!(init_payload["hms_alerts"][0]["severity"], json!("serious"));
    assert_eq!(
        init_payload["hms_alerts"][0]["message"],
        json!("Build plate mismatch")
    );
    assert_eq!(
        initial_pubs[1]["params"]["key"],
        json!("print.status.h2c-main")
    );

    // Invoke print.get_status via service.call over the live daemon session.
    write_json_frame(
        &mut hub,
        &json!({
            "type": "req",
            "id": 2,
            "method": "service.call",
            "params": { "action": "print.get_status", "arguments": {} }
        }),
    )
    .await?;
    let status_res = read_json_frame(&mut hub)
        .await?
        .ok_or("missing get_status response")?;
    assert_eq!(status_res["ok"], json!(true));
    assert_eq!(status_res["result"]["print_error"], json!("05008051"));
    assert_eq!(
        status_res["result"]["hms_alerts"][0]["code"],
        json!("0500-0500-0002-0051")
    );

    // Clearing print_error to 0 and hms_alerts to empty emits reactive per-device + default state.publish + events.emit.
    backend.push_telemetry(PrinterTelemetry {
        gcode_state: GcodeState::Running,
        print_error: Some(0),
        hms_alerts: Vec::new(),
        ..PrinterTelemetry::default()
    });
    let cleared_pub = tokio::time::timeout(Duration::from_secs(2), read_json_frame(&mut hub))
        .await??
        .ok_or("missing cleared state.publish")?;
    assert_eq!(cleared_pub["method"], json!("state.publish"));
    let cleared_payload = &cleared_pub["params"]["payload"];
    assert_eq!(cleared_payload["state"], json!("printing"));
    assert!(cleared_payload.get("print_error").is_none());
    assert!(cleared_payload.get("hms_alerts").is_none());

    drop(hub);
    tokio::time::timeout(Duration::from_secs(2), daemon).await???;
    Ok(())
}

#[tokio::test]
async fn multi_printer_publishes_per_device_status_without_default_change()
-> Result<(), Box<dyn std::error::Error>> {
    let base = TempDirGuard::new("opd-multi-pub")?;
    let models = ModelLibrary::open(base.path().join("models"))?;
    let desk = Arc::new(WatchOnlyBackend::new(PrinterTelemetry {
        gcode_state: GcodeState::Idle,
        ..PrinterTelemetry::default()
    }));
    let lab = Arc::new(WatchOnlyBackend::new(PrinterTelemetry {
        gcode_state: GcodeState::Idle,
        ..PrinterTelemetry::default()
    }));

    let mut svc = PrintService::new(models);
    svc.register_printer(PrinterEntry {
        id: "h2c-desk".to_owned(),
        name: "Desk H2C".to_owned(),
        model: "h2c".to_owned(),
        backend: Arc::clone(&desk) as Arc<dyn PrinterBackend>,
    });
    svc.register_printer(PrinterEntry {
        id: "x1c-lab".to_owned(),
        name: "Lab X1C".to_owned(),
        model: "x1c".to_owned(),
        backend: Arc::clone(&lab) as Arc<dyn PrinterBackend>,
    });

    let (mut hub, client) = UnixStream::pair()?;
    let session = tokio::spawn(run_daemon_session(client, Arc::new(svc)));

    // Complete handshake and verify initial default + both per-printer state.publish frames.
    let (_, initial_pubs) = accept_minimal_handshake_with_printers(&mut hub, 2, 1).await?;
    let initial_keys: Vec<&str> = initial_pubs
        .iter()
        .filter_map(|f| f["params"]["key"].as_str())
        .collect();
    assert_eq!(
        initial_keys,
        vec![
            PRINT_STATUS_STATE_KEY,
            "print.status.h2c-desk",
            "print.status.x1c-lab"
        ]
    );

    // Update ONLY secondary printer x1c-lab while h2c-desk stays idle.
    lab.push_telemetry(PrinterTelemetry {
        gcode_state: GcodeState::Running,
        print_percent: Some(42),
        ..PrinterTelemetry::default()
    });

    let deadline = tokio::time::Instant::now() + Duration::from_millis(150);
    let mut saw_x1c_publish = false;
    let mut saw_transition_event = false;
    while tokio::time::Instant::now() < deadline && !(saw_x1c_publish && saw_transition_event) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, read_json_frame(&mut hub)).await {
            Ok(Ok(Some(frame))) if frame["method"] == json!("state.publish") => {
                assert_ne!(
                    frame["params"]["key"],
                    json!(PRINT_STATUS_STATE_KEY),
                    "secondary printer update must not overwrite default print.status alias"
                );
                assert_eq!(frame["params"]["key"], json!("print.status.x1c-lab"));
                assert_eq!(frame["params"]["payload"]["state"], json!("printing"));
                assert_eq!(frame["params"]["payload"]["progress_pct"], json!(42));
                saw_x1c_publish = true;
            }
            Ok(Ok(Some(frame))) if frame["method"] == json!("events.emit") => {
                assert_eq!(frame["params"]["topic"], json!(PRINT_STATUS_STATE_KEY));
                assert_eq!(frame["params"]["payload"]["device_id"], json!("x1c-lab"));
                assert_eq!(frame["params"]["payload"]["previous_state"], json!("idle"));
                assert_eq!(frame["params"]["payload"]["state"], json!("printing"));
                saw_transition_event = true;
            }
            Ok(Ok(Some(_))) => continue,
            _ => break,
        }
    }
    assert!(
        saw_x1c_publish,
        "secondary printer x1c-lab update must publish print.status.x1c-lab within 150ms"
    );
    assert!(
        saw_transition_event,
        "secondary printer coarse state transition must emit events.emit"
    );

    drop(hub);
    tokio::time::timeout(Duration::from_secs(2), session).await???;
    Ok(())
}

#[tokio::test]
async fn single_socket_perm_report_delivers_transitions_and_replays_after_reconnect()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let base = TempDirGuard::new("opd-perm-replay")?;
    fs::set_permissions(base.path(), fs::Permissions::from_mode(0o700))?;
    let sock_path = base.path().join("owod.sock");
    let listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;

    let models = ModelLibrary::open(base.path().join("models"))?;
    let svc = Arc::new(PrintService::new(models));
    let perm_reports = PermReportHandle::new();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let sock_clone = sock_path.clone();
    let perm_clone = perm_reports.clone();
    let daemon_task = tokio::spawn(async move {
        connect_and_run(
            &sock_clone,
            svc,
            DaemonConnectOptions {
                backoff: BackoffConfig {
                    initial_ms: 40,
                    max_ms: 100,
                    jitter_pct: 0,
                },
                shutdown: Some(shutdown_rx),
                perm_reports: Some(perm_clone),
                ..DaemonConnectOptions::default()
            },
        )
        .await
    });

    // Epoch 1: single AF_UNIX connection delivers `denied`, then `granted` (even when `granted`
    // arrives while `denied` is still in flight!).
    let (mut conn1, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept()).await??;
    let (hello1, _) = accept_minimal_handshake_with_printers(&mut conn1, 0, 1).await?;
    assert_eq!(hello1["params"]["role"], json!("product"));

    perm_reports.report(LocalNetworkStatus::Denied);
    let denied_req = tokio::time::timeout(Duration::from_secs(2), read_json_frame(&mut conn1))
        .await??
        .ok_or("missing denied auth.perm_report")?;
    assert_eq!(denied_req["method"], json!("service.call"));
    assert_eq!(denied_req["params"]["service_id"], json!("auth"));
    assert_eq!(denied_req["params"]["action"], json!("perm_report"));
    assert_eq!(
        denied_req["params"]["arguments"]["bundle_id"],
        json!("dev.owo.print")
    );
    assert_eq!(
        denied_req["params"]["arguments"]["status"],
        json!("denied")
    );

    // Report `Granted` BEFORE replying to `denied` so the in-flight flush path is exercised!
    perm_reports.report(LocalNetworkStatus::Granted);
    write_json_frame(
        &mut conn1,
        &json!({ "type": "res", "id": denied_req["id"], "ok": true, "result": {} }),
    )
    .await?;

    let granted_req = tokio::time::timeout(Duration::from_secs(2), read_json_frame(&mut conn1))
        .await??
        .ok_or("missing granted auth.perm_report after in-flight transition")?;
    assert_eq!(
        granted_req["params"]["arguments"]["status"],
        json!("granted")
    );
    write_json_frame(
        &mut conn1,
        &json!({ "type": "res", "id": granted_req["id"], "ok": true, "result": {} }),
    )
    .await?;

    // Strictly zero auxiliary second connections opened during epoch 1.
    assert!(
        tokio::time::timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err(),
        "daemon must not open any auxiliary print-perm-<pid> socket"
    );

    // Simulate owod restart (`hub_epoch` 1 -> 2): drop epoch-1 socket.
    drop(conn1);

    // Epoch 2: daemon reconnects once and automatically replays latched `granted` status!
    let (mut conn2, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept()).await??;
    let (hello2, _) = accept_minimal_handshake_with_printers(&mut conn2, 0, 2).await?;
    assert_eq!(hello2["params"]["role"], json!("product"));

    let replayed_req = tokio::time::timeout(Duration::from_secs(2), read_json_frame(&mut conn2))
        .await??
        .ok_or("missing replayed auth.perm_report after owod reconnect")?;
    assert_eq!(replayed_req["method"], json!("service.call"));
    assert_eq!(replayed_req["params"]["service_id"], json!("auth"));
    assert_eq!(replayed_req["params"]["action"], json!("perm_report"));
    assert_eq!(
        replayed_req["params"]["arguments"]["status"],
        json!("granted")
    );
    write_json_frame(
        &mut conn2,
        &json!({ "type": "res", "id": replayed_req["id"], "ok": true, "result": {} }),
    )
    .await?;

    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), daemon_task).await???;
    Ok(())
}

#[test]
fn control_loop_stays_responsive_during_blocking_slice_and_slow_ftps_upload()
-> Result<(), Box<dyn std::error::Error>> {
    use owo_printd::slicer::{
        ModelInfo, SliceOutput, SliceRequest, SlicedArchiveManifest, SlicerBackend, SlicerError,
        SlicerKind, SlicerProbe,
    };
    use std::io::Write;
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    struct BlockingSlicerBackend {
        sleep_duration: Duration,
        entered: Arc<AtomicBool>,
        finished: Arc<AtomicBool>,
    }

    impl SlicerBackend for BlockingSlicerBackend {
        fn probe(&self) -> Result<SlicerProbe, SlicerError> {
            Ok(SlicerProbe {
                kind: SlicerKind::OrcaSlicer,
                binary_path: PathBuf::from("/usr/bin/true"),
                version: "2.3.0-blocking-test".to_owned(),
            })
        }

        fn slice(&self, req: &SliceRequest) -> Result<SliceOutput, SlicerError> {
            self.entered.store(true, Ordering::SeqCst);
            std::thread::sleep(self.sleep_duration);
            self.finished.store(true, Ordering::SeqCst);
            Ok(SliceOutput {
                output_path: req.output_path.clone(),
                duration_ms: u64::try_from(self.sleep_duration.as_millis()).unwrap_or(0),
                slicer_kind: SlicerKind::OrcaSlicer,
                manifest: SlicedArchiveManifest::default(),
            })
        }

        fn inspect_model(&self, path: &Path) -> Result<ModelInfo, SlicerError> {
            Ok(ModelInfo {
                input_path: path.to_path_buf(),
                raw_output: String::new(),
                bounding_box_mm: None,
                volume_cm3: None,
                triangle_count: None,
                manifold: None,
            })
        }
    }

    struct SlowUploadBackend {
        telem_tx: watch::Sender<Option<PrinterTelemetry>>,
        upload_delay: Duration,
        upload_entered: Arc<AtomicBool>,
        upload_finished: Arc<AtomicBool>,
        cancels: Arc<AtomicU64>,
    }

    #[async_trait]
    impl PrinterBackend for SlowUploadBackend {
        async fn connect(&self) -> Result<(), PrintError> {
            Ok(())
        }
        async fn disconnect(&self) -> Result<(), PrintError> {
            Ok(())
        }
        fn telemetry_receiver(&self) -> watch::Receiver<Option<PrinterTelemetry>> {
            self.telem_tx.subscribe()
        }
        async fn send_command(&self, cmd: PrinterCommand) -> Result<(), PrintError> {
            if matches!(cmd, PrinterCommand::Stop) {
                self.cancels.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }
        async fn upload_3mf(
            &self,
            _file: File,
            target: UploadTarget,
            _plate_index: u32,
            _on_progress: ProgressCallback,
        ) -> Result<UploadedProjectFile, PrintError> {
            self.upload_entered.store(true, Ordering::SeqCst);
            tokio::time::sleep(self.upload_delay).await;
            self.upload_finished.store(true, Ordering::SeqCst);
            Ok(UploadedProjectFile {
                remote_path: format!("/{}", target.remote_filename),
                project_url: format!("file:///mnt/sdcard/{}", target.remote_filename),
                bytes_written: 128,
                sha256_hex: "0".repeat(64),
            })
        }
        async fn start_camera_stream(&self) -> Result<CameraFrameStream, PrintError> {
            let (_tx, rx) = mpsc::channel(1);
            Ok(rx)
        }
    }

    let base = TempDirGuard::new("opd-hol")?;
    let models = ModelLibrary::open(base.path().join("models"))?;
    let job_file = base.path().join("slow-job.gcode.3mf");
    {
        let file = File::create(&job_file)?;
        let mut zip = ZipWriter::new(file);
        zip.start_file(
            "Metadata/plate_1.gcode",
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )?;
        zip.write_all(b"M104 S210\nG28\nG1 X10 Y10 F1200\nM104 S0\n")?;
        zip.finish()?;
    }

    let (telem_tx, _) = watch::channel(Some(PrinterTelemetry {
        gcode_state: GcodeState::Idle,
        ..PrinterTelemetry::default()
    }));
    let slice_entered = Arc::new(AtomicBool::new(false));
    let slice_finished = Arc::new(AtomicBool::new(false));
    let upload_entered = Arc::new(AtomicBool::new(false));
    let upload_finished = Arc::new(AtomicBool::new(false));
    let cancels = Arc::new(AtomicU64::new(0));

    let backend = Arc::new(SlowUploadBackend {
        telem_tx,
        upload_delay: Duration::from_secs(2),
        upload_entered: Arc::clone(&upload_entered),
        upload_finished: Arc::clone(&upload_finished),
        cancels: Arc::clone(&cancels),
    });
    let mut svc = PrintService::new(models);
    svc.set_slicer(Arc::new(BlockingSlicerBackend {
        sleep_duration: Duration::from_secs(2),
        entered: Arc::clone(&slice_entered),
        finished: Arc::clone(&slice_finished),
    }));
    svc.register_printer(PrinterEntry {
        id: "h2c-hol".to_owned(),
        name: "H2C HOL".to_owned(),
        model: "h2c".to_owned(),
        backend: backend as Arc<dyn PrinterBackend>,
    });
    let svc = Arc::new(svc);

    type DaemonThreadPair = (
        std::os::unix::net::UnixStream,
        std::thread::JoinHandle<Result<(), String>>,
    );

    // Helper: spawns `run_daemon_session` on its OWN dedicated `current_thread` Tokio runtime
    // (identical to `owo-printd`'s production runtime) so the mock hub thread measures real wall
    // latency independently without sharing the daemon's event-loop thread.
    let spawn_single_thread_daemon =
        |svc: Arc<PrintService>| -> Result<DaemonThreadPair, Box<dyn std::error::Error>> {
        let (hub_std, daemon_std) = std::os::unix::net::UnixStream::pair()?;
        hub_std.set_nonblocking(true)?;
        daemon_std.set_nonblocking(true)?;
        let handle = std::thread::spawn(move || -> Result<(), String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            let res = rt.block_on(async move {
                let daemon_stream = UnixStream::from_std(daemon_std).map_err(|e| e.to_string())?;
                run_daemon_session(daemon_stream, svc)
                    .await
                    .map_err(|e| e.to_string())
            });
            rt.shutdown_timeout(Duration::from_millis(150));
            res
        });
        Ok((hub_std, handle))
    };

    let hub_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    // Subcase A: 2s synchronous print.slice on `current_thread` runtime must NOT stall ping/pong,
    // print.cancel_job, or lifecycle.quit.
    {
        let (hub_std, daemon_thread) = spawn_single_thread_daemon(Arc::clone(&svc))?;
        hub_rt.block_on(async {
            let mut hub = UnixStream::from_std(hub_std)?;
            let (_, _) = accept_minimal_handshake_with_printers(&mut hub, 1, 1).await?;

            write_json_frame(
                &mut hub,
                &json!({
                    "type": "req",
                    "id": 10,
                    "method": "service.call",
                    "params": { "action": "print.slice", "arguments": { "model": "3DBenchy.stl" } }
                }),
            )
            .await?;

            let enter_deadline = Instant::now() + Duration::from_secs(1);
            while !slice_entered.load(Ordering::SeqCst) {
                assert!(
                    Instant::now() < enter_deadline,
                    "print.slice never entered BlockingSlicerBackend::slice"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(
                !slice_finished.load(Ordering::SeqCst),
                "slice finished before responsiveness probe started"
            );

            let probe_started = Instant::now();
            write_json_frame(&mut hub, &json!({ "type": "ping", "ts_ms": 9001 })).await?;
            write_json_frame(
                &mut hub,
                &json!({
                    "type": "req",
                    "id": 12,
                    "method": "service.call",
                    "params": { "action": "print.cancel_job", "arguments": { "printer_id": "h2c-hol" } }
                }),
            )
            .await?;

            let mut got_pong = false;
            let mut got_cancel = false;
            while !(got_pong && got_cancel) {
                let frame =
                    tokio::time::timeout(Duration::from_millis(200), read_json_frame(&mut hub))
                        .await
                        .map_err(|_| "ping/cancel_job stalled behind blocking print.slice")??
                        .ok_or("EOF waiting for ping/cancel_job")?;
                if frame["type"] == json!("pong") && frame["ts_ms"] == json!(9001) {
                    got_pong = true;
                } else if frame["type"] == json!("res") && frame["id"] == json!(12) {
                    assert_eq!(frame["ok"], json!(true));
                    got_cancel = true;
                }
            }
            assert!(
                probe_started.elapsed() < Duration::from_millis(200),
                "ping + cancel_job took {:?} during 2s slice",
                probe_started.elapsed()
            );
            assert!(
                !slice_finished.load(Ordering::SeqCst),
                "ping + cancel_job must complete while 2s slice is still in flight"
            );

            let quit_started = Instant::now();
            write_json_frame(
                &mut hub,
                &json!({ "type": "notify", "method": "lifecycle.quit", "params": {} }),
            )
            .await?;
            // Wait for daemon socket EOF (proving session exited cleanly without waiting for 2s slice).
            let eof = tokio::time::timeout(Duration::from_millis(200), read_json_frame(&mut hub))
                .await
                .map_err(|_| "lifecycle.quit waited for blocking print.slice")??;
            assert!(eof.is_none(), "expected clean EOF after lifecycle.quit");
            assert!(quit_started.elapsed() < Duration::from_millis(200));
            assert!(
                !slice_finished.load(Ordering::SeqCst),
                "lifecycle.quit must exit before 2s slice finishes"
            );
            Ok::<(), Box<dyn std::error::Error>>(())
        })?;
        daemon_thread
            .join()
            .map_err(|_| "daemon thread panicked")??;
    }

    // Subcase B: 2s async FTPS upload inside print.start_job must NOT stall ping/pong or print.get_status.
    {
        let (hub_std, daemon_thread) = spawn_single_thread_daemon(Arc::clone(&svc))?;
        hub_rt.block_on(async {
            let mut hub = UnixStream::from_std(hub_std)?;
            let (_, _) = accept_minimal_handshake_with_printers(&mut hub, 1, 1).await?;

            write_json_frame(
                &mut hub,
                &json!({
                    "type": "req",
                    "id": 20,
                    "method": "service.call",
                    "params": {
                        "action": "print.start_job",
                        "arguments": {
                            "printer_id": "h2c-hol",
                            "file": job_file.to_string_lossy(),
                            "use_ams": false
                        }
                    }
                }),
            )
            .await?;

            let enter_deadline = Instant::now() + Duration::from_secs(1);
            while !upload_entered.load(Ordering::SeqCst) {
                assert!(
                    Instant::now() < enter_deadline,
                    "print.start_job never entered SlowUploadBackend::upload_3mf"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(!upload_finished.load(Ordering::SeqCst));

            let probe_started = Instant::now();
            write_json_frame(&mut hub, &json!({ "type": "ping", "ts_ms": 9002 })).await?;
            write_json_frame(
                &mut hub,
                &json!({
                    "type": "req",
                    "id": 22,
                    "method": "service.call",
                    "params": { "action": "print.get_status", "arguments": { "printer_id": "h2c-hol" } }
                }),
            )
            .await?;

            let mut got_pong = false;
            let mut got_status = false;
            while !(got_pong && got_status) {
                let frame =
                    tokio::time::timeout(Duration::from_millis(200), read_json_frame(&mut hub))
                        .await
                        .map_err(|_| "ping/get_status stalled behind slow FTPS start_job")??
                        .ok_or("EOF waiting for ping/get_status")?;
                if frame["type"] == json!("pong") && frame["ts_ms"] == json!(9002) {
                    got_pong = true;
                } else if frame["type"] == json!("res") && frame["id"] == json!(22) {
                    assert_eq!(frame["ok"], json!(true));
                    got_status = true;
                }
            }
            assert!(
                probe_started.elapsed() < Duration::from_millis(200),
                "ping + get_status took {:?} during 2s FTPS upload",
                probe_started.elapsed()
            );
            assert!(
                !upload_finished.load(Ordering::SeqCst),
                "ping + get_status must complete while 2s FTPS upload is still in flight"
            );

            write_json_frame(
                &mut hub,
                &json!({ "type": "notify", "method": "lifecycle.quit", "params": {} }),
            )
            .await?;
            let eof = tokio::time::timeout(Duration::from_millis(200), read_json_frame(&mut hub))
                .await
                .map_err(|_| "lifecycle.quit waited for slow FTPS start_job")??;
            assert!(eof.is_none());
            Ok::<(), Box<dyn std::error::Error>>(())
        })?;
        daemon_thread
            .join()
            .map_err(|_| "daemon thread panicked")??;
    }

    assert_eq!(cancels.load(Ordering::SeqCst), 1);

    // Subcase C: Immediately after Subcase B aborted mid-upload on `lifecycle.quit`, the
    // per-printer `StartJobReservations` lock must already be released (never left wedged).
    let (hub_std, daemon_thread) = spawn_single_thread_daemon(Arc::clone(&svc))?;
    hub_rt.block_on(async {
        let mut hub = UnixStream::from_std(hub_std)?;
        let (_, _) = accept_minimal_handshake_with_printers(&mut hub, 1, 1).await?;
        write_json_frame(
            &mut hub,
            &json!({
                "type": "req",
                "id": 30,
                "method": "service.call",
                "params": {
                    "action": "print.start_job",
                    "arguments": {
                        "printer_id": "h2c-hol",
                        "file": "ftp:///sdcard/quick-check.gcode.3mf",
                        "use_ams": false
                    }
                }
            }),
        )
        .await?;
        let resp = tokio::time::timeout(Duration::from_millis(500), read_json_frame(&mut hub))
            .await??
            .ok_or("missing post-abort start_job response")?;
        assert_eq!(
            resp["ok"],
            json!(true),
            "StartJobReservations must be released deterministically after prior session abort: {resp}"
        );
        write_json_frame(
            &mut hub,
            &json!({ "type": "notify", "method": "lifecycle.quit", "params": {} }),
        )
        .await?;
        let _ = tokio::time::timeout(Duration::from_millis(500), read_json_frame(&mut hub)).await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    })?;
    daemon_thread
        .join()
        .map_err(|_| "daemon thread panicked")??;
    Ok(())
}

#[tokio::test]
async fn identical_stamped_heartbeats_emit_zero_duplicate_state_publishes()
-> Result<(), Box<dyn std::error::Error>> {
    let base = TempDirGuard::new("opd-dedup-hb")?;
    let models = ModelLibrary::open(base.path().join("models"))?;
    let mut initial = PrinterTelemetry {
        gcode_state: GcodeState::Idle,
        bed_temp_c: Some(25.0),
        ..PrinterTelemetry::default()
    };
    initial.stamp_received();
    let backend = Arc::new(WatchOnlyBackend::new(initial.clone()));
    let mut svc = PrintService::new(models);
    svc.register_printer(PrinterEntry {
        id: "h2c-idle".to_owned(),
        name: "Idle H2C".to_owned(),
        model: "h2c".to_owned(),
        backend: Arc::clone(&backend) as Arc<dyn PrinterBackend>,
    });

    let (mut hub, client) = UnixStream::pair()?;
    let session = tokio::spawn(run_daemon_session(client, Arc::new(svc)));
    let (_, initial_pubs) = accept_minimal_handshake_with_printers(&mut hub, 1, 1).await?;
    assert_eq!(
        initial_pubs[0]["params"]["payload"]["telemetry_stale"],
        json!(false)
    );

    // Push two consecutive stamped heartbeats with identical projected fields (simulating 1-2 Hz idle MQTT).
    for _ in 0..2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut hb = initial.clone();
        hb.stamp_received();
        backend.push_telemetry(hb);
    }

    // Send a ping barrier; the very next frame MUST be the pong with zero duplicate state.publish frames ahead of it.
    tokio::time::sleep(Duration::from_millis(30)).await;
    write_json_frame(&mut hub, &json!({ "type": "ping", "ts_ms": 7777 })).await?;
    let next = tokio::time::timeout(Duration::from_secs(1), read_json_frame(&mut hub))
        .await??
        .ok_or("missing pong")?;
    assert_eq!(
        next,
        json!({ "type": "pong", "ts_ms": 7777 }),
        "idle stamped heartbeats must not emit duplicate state.publish frames, saw: {next}"
    );

    drop(hub);
    tokio::time::timeout(Duration::from_secs(2), session).await???;
    Ok(())
}

#[tokio::test]
async fn max_inflight_requests_returns_too_many_inflight_and_recovers()
-> Result<(), Box<dyn std::error::Error>> {
    use tokio::sync::Notify;

    struct BarrierBackend {
        telem_tx: watch::Sender<Option<PrinterTelemetry>>,
        entered: Arc<AtomicU64>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl PrinterBackend for BarrierBackend {
        async fn connect(&self) -> Result<(), PrintError> {
            Ok(())
        }
        async fn disconnect(&self) -> Result<(), PrintError> {
            Ok(())
        }
        fn telemetry_receiver(&self) -> watch::Receiver<Option<PrinterTelemetry>> {
            self.telem_tx.subscribe()
        }
        async fn send_command(&self, _cmd: PrinterCommand) -> Result<(), PrintError> {
            self.entered.fetch_add(1, Ordering::SeqCst);
            self.release.notified().await;
            Ok(())
        }
        async fn upload_3mf(
            &self,
            _file: File,
            target: UploadTarget,
            _plate_index: u32,
            _on_progress: ProgressCallback,
        ) -> Result<UploadedProjectFile, PrintError> {
            Ok(UploadedProjectFile {
                remote_path: format!("/{}", target.remote_filename),
                project_url: format!("file:///mnt/sdcard/{}", target.remote_filename),
                bytes_written: 0,
                sha256_hex: "0".repeat(64),
            })
        }
        async fn start_camera_stream(&self) -> Result<CameraFrameStream, PrintError> {
            let (_tx, rx) = mpsc::channel(1);
            Ok(rx)
        }
    }

    let base = TempDirGuard::new("opd-max-inflight")?;
    let models = ModelLibrary::open(base.path().join("models"))?;
    let (telem_tx, _) = watch::channel(Some(PrinterTelemetry {
        gcode_state: GcodeState::Idle,
        ..PrinterTelemetry::default()
    }));
    let entered = Arc::new(AtomicU64::new(0));
    let release = Arc::new(Notify::new());
    let backend = Arc::new(BarrierBackend {
        telem_tx,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    let mut svc = PrintService::new(models);
    svc.register_printer(PrinterEntry {
        id: "h2c-cap".to_owned(),
        name: "H2C Cap".to_owned(),
        model: "h2c".to_owned(),
        backend: backend as Arc<dyn PrinterBackend>,
    });

    let (mut hub, client) = UnixStream::pair()?;
    let session = tokio::spawn(run_daemon_session(client, Arc::new(svc)));
    let (_, _) = accept_minimal_handshake_with_printers(&mut hub, 1, 1).await?;

    let limit = owo_ctl::MAX_INFLIGHT_REQUESTS;
    for i in 0..limit {
        let req_id = u64::try_from(100 + i * 2)?;
        write_json_frame(
            &mut hub,
            &json!({
                "type": "req",
                "id": req_id,
                "method": "service.call",
                "params": { "action": "print.pause_job", "arguments": { "printer_id": "h2c-cap" } }
            }),
        )
        .await?;
    }

    let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while entered.load(Ordering::SeqCst) < u64::try_from(limit)? {
        assert!(
            tokio::time::Instant::now() < wait_deadline,
            "all {limit} requests must occupy permits concurrently"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Request #(limit + 1) must be rejected immediately with TOO_MANY_INFLIGHT while ping still works.
    let overflow_id = u64::try_from(100 + limit * 2)?;
    write_json_frame(
        &mut hub,
        &json!({
            "type": "req",
            "id": overflow_id,
            "method": "service.call",
            "params": { "action": "print.pause_job", "arguments": { "printer_id": "h2c-cap" } }
        }),
    )
    .await?;
    write_json_frame(&mut hub, &json!({ "type": "ping", "ts_ms": 4242 })).await?;

    let overflow_res = tokio::time::timeout(Duration::from_millis(500), read_json_frame(&mut hub))
        .await??
        .ok_or("missing TOO_MANY_INFLIGHT reply")?;
    assert_eq!(overflow_res["id"], json!(overflow_id));
    assert_eq!(overflow_res["ok"], json!(false));
    assert_eq!(overflow_res["error"]["code"], json!("TOO_MANY_INFLIGHT"));

    let pong = tokio::time::timeout(Duration::from_millis(500), read_json_frame(&mut hub))
        .await??
        .ok_or("missing pong at inflight saturation")?;
    assert_eq!(pong, json!({ "type": "pong", "ts_ms": 4242 }));

    // Release all 32 tasks, drain all 32 OK replies, then confirm permit recovery on a new call.
    release.notify_waiters();
    for _ in 0..limit {
        let ok_res = tokio::time::timeout(Duration::from_secs(2), read_json_frame(&mut hub))
            .await??
            .ok_or("missing drained inflight reply")?;
        assert_eq!(ok_res["ok"], json!(true));
    }

    let recovery_id = overflow_id + 2;
    write_json_frame(
        &mut hub,
        &json!({
            "type": "req",
            "id": recovery_id,
            "method": "service.call",
            "params": { "action": "print.get_status", "arguments": { "printer_id": "h2c-cap" } }
        }),
    )
    .await?;
    let recovered = tokio::time::timeout(Duration::from_millis(500), read_json_frame(&mut hub))
        .await??
        .ok_or("missing permit recovery reply")?;
    assert_eq!(recovered["id"], json!(recovery_id));
    assert_eq!(recovered["ok"], json!(true));

    drop(hub);
    tokio::time::timeout(Duration::from_secs(2), session).await???;
    Ok(())
}
