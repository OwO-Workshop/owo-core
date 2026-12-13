use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use owo_cli::bridge_cmd::{parse_bridge_stdio_args, BridgeStdioAction};
use owo_cli::{parse_route, run_cli_with_io, Route};
use owo_ctl::{
    encode_wire_frame, read_wire_frame, ClientIdentity, CtlServerSession, CtlUnixListener,
    Envelope, ErrorCode, HelloParams, HelloSnapshot, PeerRole, ServerConfig, ServiceCallParams,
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

    // Fail-closed invalid inputs.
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
fn bridge_stdio_cli_relays_frames_strips_scm_rights_and_rejects_loops() -> TestResult {
    let (dir, sock) = unique_test_socket("relay")?;
    let listener = CtlUnixListener::bind(&sock)?;

    let server = thread::spawn(move || -> Result<(), String> {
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
                    theme_preset: ThemePreset::OwoBrass,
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

        // Expect service.call stripped of bridge provenance fields.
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
        Ok(())
    });

    // Build scripted stdin containing:
    // 1. hello (with scm_rights -> stripped)
    // 2. stream.open (with fd/socket -> converted to inband)
    // 3. service.call with hop_count=2 (-> immediately rejected CYCLE_DETECTED without hitting hub)
    // 4. service.call with origin_host="box-a", hop_count=1 (-> succeeds)
    let mut stdin_bytes = Vec::new();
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
    stdin_bytes.extend_from_slice(&encode_wire_frame(
        &WireFrame::Control(Envelope::Req {
            id: 1,
            method: "hello".to_owned(),
            params: hello_map,
        }),
        MAX_FRAME_BYTES,
    )?);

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
    stdin_bytes.extend_from_slice(&encode_wire_frame(
        &WireFrame::Control(Envelope::Req {
            id: 3,
            method: "stream.open".to_owned(),
            params: open_map,
        }),
        MAX_FRAME_BYTES,
    )?);

    let mut hop2_call = Map::new();
    hop2_call.insert("service_id".into(), Value::String("ptyd".into()));
    hop2_call.insert("action".into(), Value::String("status".into()));
    hop2_call.insert("origin_host".into(), Value::String("box-c".into()));
    hop2_call.insert("hop_count".into(), Value::from(2u8));
    stdin_bytes.extend_from_slice(&encode_wire_frame(
        &WireFrame::Control(Envelope::Req {
            id: 5,
            method: "service.call".to_owned(),
            params: hop2_call,
        }),
        MAX_FRAME_BYTES,
    )?);

    let mut valid_call = Map::new();
    valid_call.insert("service_id".into(), Value::String("ptyd".into()));
    valid_call.insert("action".into(), Value::String("status".into()));
    valid_call.insert("origin_host".into(), Value::String("box-a".into()));
    valid_call.insert("hop_count".into(), Value::from(1u8));
    stdin_bytes.extend_from_slice(&encode_wire_frame(
        &WireFrame::Control(Envelope::Req {
            id: 7,
            method: "service.call".to_owned(),
            params: valid_call,
        }),
        MAX_FRAME_BYTES,
    )?);

    let mut stdout_bytes = Vec::new();
    run_cli_with_io(
        &[
            "bridge-stdio".to_owned(),
            "--host-id".to_owned(),
            "box-b".to_owned(),
            "--peer-host-id".to_owned(),
            "box-a".to_owned(),
            "--socket".to_owned(),
            sock.display().to_string(),
        ],
        Cursor::new(stdin_bytes),
        &mut stdout_bytes,
    )?;

    server
        .join()
        .map_err(|_| "mock owod panicked")?
        .map_err(|e| format!("mock owod failed: {e}"))?;

    let mut cursor = Cursor::new(stdout_bytes);
    // Reply 1: hello ResOk with scm_rights stripped.
    match read_wire_frame(&mut cursor, MAX_FRAME_BYTES)? {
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
    // Reply 2: stream.open ResOk negotiated inband.
    match read_wire_frame(&mut cursor, MAX_FRAME_BYTES)? {
        WireFrame::Control(Envelope::ResOk { id, result }) => {
            assert_eq!(id, 3);
            let res: StreamOpenResult = serde_json::from_value(Value::Object(result))?;
            assert_eq!(res.stream_id, 7);
            assert_eq!(res.transport, StreamTransport::Inband);
        }
        other => return Err(format!("expected stream.open ResOk, got {other:?}").into()),
    }
    // Reply 3: hop_count=2 rejected fail-closed with CYCLE_DETECTED.
    match read_wire_frame(&mut cursor, MAX_FRAME_BYTES)? {
        WireFrame::Control(Envelope::ResErr { id, error }) => {
            assert_eq!(id, 5);
            assert_eq!(error.code, ErrorCode::CycleDetected);
        }
        other => return Err(format!("expected ResErr(CycleDetected), got {other:?}").into()),
    }
    // Reply 4: valid hop_count=1 service.call succeeded.
    match read_wire_frame(&mut cursor, MAX_FRAME_BYTES)? {
        WireFrame::Control(Envelope::ResOk { id, result }) => {
            assert_eq!(id, 7);
            assert_eq!(result.get("ok_host").and_then(Value::as_str), Some("box-b"));
        }
        other => return Err(format!("expected service.call ResOk, got {other:?}").into()),
    }

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
