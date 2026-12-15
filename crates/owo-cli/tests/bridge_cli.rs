mod common;

use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use owo_cli::bridge_cmd::{parse_bridge_stdio_args, BridgeStdioAction};
use owo_cli::{parse_route, run_cli_with_io, Route};
use owo_ctl::{
    read_wire_frame, write_wire_frame, ClientIdentity, CtlServerSession, CtlUnixListener, Envelope,
    ErrorCode, HelloParams, HelloSnapshot, InbandFrame, PeerRole, ServerConfig, ServiceCallParams,
    StreamFdKind, StreamOpenParams, StreamOpenResult, StreamTransport, ThemePreset, WireFrame,
    FEATURE_INBAND_STREAMS, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION,
    PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use serde_json::{Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static CLI_BRIDGE_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_test_socket(tag: &str) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    let seq = CLI_BRIDGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = PathBuf::from(format!("/tmp/owoclib-{tag}-{}-{seq}", nanos % 100_000));
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let sock = dir.join("owod.sock");
    Ok((dir, sock))
}

#[test]
fn bridge_stdio_route_and_arg_validation() -> TestResult {
    assert_eq!(
        parse_route(&["bridge-stdio", "--host-id", "box-b"]),
        Route::LocalBootstrap {
            command: "bridge-stdio".to_owned(),
            args: vec!["--host-id".to_owned(), "box-b".to_owned()],
        }
    );

    // Help prints usage and exits cleanly.
    let mut out = Vec::new();
    run_cli_with_io(
        &["bridge-stdio".to_owned(), "--help".to_owned()],
        Cursor::new(Vec::<u8>::new()),
        &mut out,
    )?;
    let text = String::from_utf8(out)?;
    assert!(text.contains("ssh <host> owo bridge-stdio"));
    assert!(text.contains("--require-team-id"));

    // Valid flags + env Team-ID fallback.
    let parsed = parse_bridge_stdio_args(
        &[
            "--host-id".to_owned(),
            "box-b".to_owned(),
            "--peer-host-id".to_owned(),
            "box-a".to_owned(),
            "--initial-credit-bytes".to_owned(),
            "65536".to_owned(),
        ],
        Some("TEAMOWO99"),
    )?;
    match parsed {
        BridgeStdioAction::Run { config, .. } => {
            assert_eq!(config.local_host_id, "box-b");
            assert_eq!(config.peer_host_id.as_deref(), Some("box-a"));
            assert_eq!(config.initial_credit_bytes, 65_536);
            assert!(config.auth.enforces_code_signing());
            assert_eq!(config.auth.required_team_id.as_deref(), Some("TEAMOWO99"));
        }
        BridgeStdioAction::Help => return Err("expected Run action".into()),
    }

    // Fail-closed invalid inputs (including empty env Team-ID, which must never fail open).
    assert!(parse_bridge_stdio_args(&[], Some("")).is_err());
    assert!(parse_bridge_stdio_args(&["--host-id".into(), "local".into()], None).is_err());
    assert!(parse_bridge_stdio_args(&["--host-id".into(), "all".into()], None).is_err());
    assert!(parse_bridge_stdio_args(
        &[
            "--host-id".into(),
            "box-a".into(),
            "--peer-host-id".into(),
            "box-a".into()
        ],
        None
    )
    .is_err());
    assert!(
        parse_bridge_stdio_args(&["--require-team-id".into(), "bad-team!".into()], None).is_err()
    );
    assert!(parse_bridge_stdio_args(&["--max-frame-bytes".into(), "128".into()], None).is_err());
    assert!(parse_bridge_stdio_args(&["--unknown-flag".into()], None).is_err());

    Ok(())
}

#[test]
fn real_owo_binary_bridge_stdio_relays_frames_strips_scm_rights_and_exits_cleanly() -> TestResult {
    let (dir, sock) = unique_test_socket("binrelay")?;
    let listener = CtlUnixListener::bind(&sock)?;

    let server = thread::spawn(move || -> Result<Vec<u8>, String> {
        let (stream, peer) = listener.accept_verified().map_err(|e| e.to_string())?;
        let mut session = CtlServerSession::new(stream, peer);
        let cfg = ServerConfig {
            direct_local_socket: true,
            local_host_id: Some("box-b".into()),
            ..ServerConfig::default()
        };
        let hello = session
            .accept_hello(
                &cfg,
                "ses_fedcba9876543210".into(),
                HelloSnapshot {
                    theme_preset: Some(ThemePreset::OwoBrass),
                    config_rev: 2,
                },
            )
            .map_err(|e| e.to_string())?;
        if hello.features.iter().any(|f| f == FEATURE_SCM_RIGHTS) {
            return Err("scm_rights leaked into remote owod".into());
        }

        // Expect stream.open converted to inband.
        match session.recv_wire_frame().map_err(|e| e.to_string())? {
            WireFrame::Control(Envelope::Req { id, method, params }) if method == "stream.open" => {
                let open: StreamOpenParams =
                    serde_json::from_value(Value::Object(params)).map_err(|e| e.to_string())?;
                if open.transports != vec![StreamTransport::Inband] || open.fd_kind.is_some() {
                    return Err("stream.open was not converted strictly to inband".into());
                }
                let res = StreamOpenResult {
                    stream_id: 7,
                    transport: StreamTransport::Inband,
                    fd_kind: None,
                    shm_bytes: None,
                    extra: Map::new(),
                };
                let Value::Object(res_map) =
                    serde_json::to_value(&res).map_err(|e| e.to_string())?
                else {
                    return Err("stream.open result not object".into());
                };
                session
                    .send_response_ok(id, res_map)
                    .map_err(|e| e.to_string())?;
            }
            other => return Err(format!("expected stream.open Req, got {other:?}")),
        }

        // Expect inband payload on stream 7.
        let inband_bytes = match session.recv_wire_frame().map_err(|e| e.to_string())? {
            WireFrame::Inband(frame) if frame.stream_id == 7 => frame.payload,
            other => return Err(format!("expected Inband frame on stream 7, got {other:?}")),
        };

        // Expect valid service.call stripped of bridge provenance fields (hop_count=2 never arrives).
        match session.recv_wire_frame().map_err(|e| e.to_string())? {
            WireFrame::Control(Envelope::Req { id, method, params })
                if method == "service.call" =>
            {
                let call: ServiceCallParams =
                    serde_json::from_value(Value::Object(params)).map_err(|e| e.to_string())?;
                call.validate().map_err(|e| e.to_string())?;
                let mut res = Map::new();
                res.insert("ok_host".into(), Value::String("box-b".into()));
                session
                    .send_response_ok(id, res)
                    .map_err(|e| e.to_string())?;
            }
            other => return Err(format!("expected service.call Req, got {other:?}")),
        }
        // Drop session right away to test clean ProcessStdoutWriter EOF shutdown!
        Ok(inband_bytes)
    });

    // Spawn the REAL `owo` binary in `bridge-stdio` mode (full-duplex production path).
    let owo_home = dir.join("owo-home");
    let mut child = common::sandboxed_owo_cmd(&dir, &owo_home)?
        .args([
            "bridge-stdio",
            "--host-id",
            "box-b",
            "--peer-host-id",
            "box-a",
            "--socket",
            &sock.display().to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut child_in = child.stdin.take().ok_or("missing child stdin")?;
    let mut child_out = child.stdout.take().ok_or("missing child stdout")?;

    // 1. hello (with scm_rights -> stripped; without inband_streams -> not leaked back).
    let hello = HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: "2.0.0".to_owned(),
            pid: 5555,
            instance_id: "ssh-peer-a".to_owned(),
        },
        capabilities: vec!["commands".into()],
        features: vec![FEATURE_SCM_RIGHTS.into(), FEATURE_INBAND_STREAMS.into()],
        required_features: Vec::new(),
    };
    let Value::Object(hello_map) = serde_json::to_value(&hello)? else {
        return Err("serialize hello".into());
    };
    write_wire_frame(
        &mut child_in,
        &WireFrame::Control(Envelope::Req {
            id: 1,
            method: "hello".to_owned(),
            params: hello_map,
        }),
        MAX_FRAME_BYTES,
    )?;
    match read_wire_frame(&mut child_out, MAX_FRAME_BYTES)? {
        WireFrame::Control(Envelope::ResOk { id, result }) => {
            assert_eq!(id, 1);
            let feats = result
                .get("features")
                .and_then(Value::as_array)
                .ok_or("missing hello features")?;
            assert!(!feats.iter().any(|v| v.as_str() == Some(FEATURE_SCM_RIGHTS)));
        }
        other => return Err(format!("expected hello ResOk, got {other:?}").into()),
    }

    // 2. stream.open (fd/socket -> inband) + inband payload delivery.
    let open = StreamOpenParams {
        service_id: "ptyd".to_owned(),
        purpose: "pty.io".to_owned(),
        transports: vec![StreamTransport::Fd],
        fd_kind: Some(StreamFdKind::Socket),
        max_bytes: None,
        host_id: Some("box-b".to_owned()),
        extra: Map::new(),
    };
    let Value::Object(open_map) = serde_json::to_value(&open)? else {
        return Err("serialize stream.open".into());
    };
    write_wire_frame(
        &mut child_in,
        &WireFrame::Control(Envelope::Req {
            id: 3,
            method: "stream.open".to_owned(),
            params: open_map,
        }),
        MAX_FRAME_BYTES,
    )?;
    match read_wire_frame(&mut child_out, MAX_FRAME_BYTES)? {
        WireFrame::Control(Envelope::ResOk { id, result }) => {
            assert_eq!(id, 3);
            let res: StreamOpenResult = serde_json::from_value(Value::Object(result))?;
            assert_eq!(res.stream_id, 7);
            assert_eq!(res.transport, StreamTransport::Inband);
        }
        other => return Err(format!("expected stream.open ResOk, got {other:?}").into()),
    }
    write_wire_frame(
        &mut child_in,
        &WireFrame::Inband(InbandFrame {
            stream_id: 7,
            payload: b"hello-inband".to_vec(),
        }),
        MAX_FRAME_BYTES,
    )?;

    // 3. service.call with hop_count=2 fails closed immediately with CYCLE_DETECTED.
    let mut hop2_call = Map::new();
    hop2_call.insert("service_id".into(), Value::String("ptyd".into()));
    hop2_call.insert("action".into(), Value::String("status".into()));
    hop2_call.insert("origin_host".into(), Value::String("box-c".into()));
    hop2_call.insert("hop_count".into(), Value::from(2u8));
    write_wire_frame(
        &mut child_in,
        &WireFrame::Control(Envelope::Req {
            id: 5,
            method: "service.call".to_owned(),
            params: hop2_call,
        }),
        MAX_FRAME_BYTES,
    )?;
    match read_wire_frame(&mut child_out, MAX_FRAME_BYTES)? {
        WireFrame::Control(Envelope::ResErr { id, error }) => {
            assert_eq!(id, 5);
            assert_eq!(error.code, ErrorCode::CycleDetected);
        }
        other => return Err(format!("expected ResErr(CycleDetected), got {other:?}").into()),
    }

    // 4. Valid service.call succeeds; then server closes owod.sock.
    let mut valid_call = Map::new();
    valid_call.insert("service_id".into(), Value::String("ptyd".into()));
    valid_call.insert("action".into(), Value::String("status".into()));
    valid_call.insert("origin_host".into(), Value::String("box-a".into()));
    valid_call.insert("hop_count".into(), Value::from(1u8));
    write_wire_frame(
        &mut child_in,
        &WireFrame::Control(Envelope::Req {
            id: 7,
            method: "service.call".to_owned(),
            params: valid_call,
        }),
        MAX_FRAME_BYTES,
    )?;
    match read_wire_frame(&mut child_out, MAX_FRAME_BYTES)? {
        WireFrame::Control(Envelope::ResOk { id, result }) => {
            assert_eq!(id, 7);
            assert_eq!(result.get("ok_host").and_then(Value::as_str), Some("box-b"));
        }
        other => return Err(format!("expected service.call ResOk, got {other:?}").into()),
    }

    // Verify stdout hits EOF cleanly (because ProcessStdoutWriter closed FD 1 on local disconnect),
    // then close stdin and confirm zero hang and exit status 0!
    let mut eof_probe = [0u8; 1];
    let n = std::io::Read::read(&mut child_out, &mut eof_probe)?;
    assert_eq!(n, 0, "expected stdout EOF after local owod.sock disconnect");
    drop(child_in);

    let status = child.wait()?;
    assert!(status.success(), "owo bridge-stdio exited with {status}");

    let received = server
        .join()
        .map_err(|_| "mock owod panicked")?
        .map_err(|e| format!("mock owod failed: {e}"))?;
    assert_eq!(received, b"hello-inband");

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
