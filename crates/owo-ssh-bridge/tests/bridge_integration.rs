use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_ctl::{
    read_wire_frame, write_wire_frame, AuditToken, CallerOrigin, CtlServerSession, CtlUnixListener,
    Envelope, ErrorCode, HelloParams, HelloResult, HelloSnapshot, InbandFrame, PeerAuthPolicy,
    PeerCodeSigningIdentity, PeerRole, ServerConfig, ServiceCallParams, StreamFdKind,
    StreamOpenParams, StreamOpenResult, StreamTransport, ThemePreset, VerifiedPeer, WireFrame,
    FEATURE_INBAND_STREAMS, FEATURE_SCM_RIGHTS, INVALID_AUDIT_TOKEN, MAX_FRAME_BYTES,
    MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owo_ssh_bridge::{
    build_ssh_bridge_args, connect_authenticated_owod, pump_fd_stream_to_inband, run_stdio_bridge,
    run_stdio_bridge_on_socket, sanitize_host_id_slug, spawn_and_run_bridge_command,
    verify_bridge_peer, verify_post_launchd_peer, BridgeAuthConfig, BridgeConfig, BridgeEngine,
    BridgeError, CreditFlowController, SshBridgeSpec, StreamCreditParams, DEFAULT_CONNECT_TIMEOUT,
    FEATURE_STREAM_CREDIT, METHOD_STREAM_CLOSE, METHOD_STREAM_CREDIT,
};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TEST_SOCK_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_test_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let seq = TEST_SOCK_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = PathBuf::from(format!("/tmp/owobridge-{tag}-{}-{seq}", nanos % 100_000));
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

fn valid_audit_token(euid: u32, egid: u32, pid: i32, pidversion: i32) -> AuditToken {
    let mut tok = [0u32; 8];
    tok[0] = euid;
    tok[1] = euid;
    tok[2] = egid;
    tok[3] = euid;
    tok[4] = egid;
    tok[5] = pid as u32;
    tok[6] = 1;
    tok[7] = pidversion as u32;
    tok
}

fn sample_peer(
    euid: u32,
    egid: u32,
    pid: i32,
    code_signing: Option<PeerCodeSigningIdentity>,
) -> VerifiedPeer {
    VerifiedPeer {
        euid,
        egid,
        pid,
        pidversion: 17,
        audit_token: valid_audit_token(euid, egid, pid, 17),
        code_signing,
        origin: CallerOrigin::LocalCli,
    }
}

fn dev_id_sig(id: &str, team: &str) -> PeerCodeSigningIdentity {
    PeerCodeSigningIdentity {
        signing_identifier: Some(id.to_owned()),
        team_identifier: Some(team.to_owned()),
        is_adhoc: false,
        is_valid: true,
    }
}

fn sample_hello_req(
    id: u64,
    features: Vec<&str>,
    required_features: Vec<&str>,
) -> Result<Envelope, Box<dyn std::error::Error>> {
    let params = HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: owo_ctl::ClientIdentity {
            service_id: None,
            version: "2.0.0".to_owned(),
            pid: 4242,
            instance_id: "bridge-test-1".to_owned(),
        },
        capabilities: vec!["commands".into(), "events".into()],
        features: features.into_iter().map(str::to_owned).collect(),
        required_features: required_features.into_iter().map(str::to_owned).collect(),
    };
    let Value::Object(map) = serde_json::to_value(&params)? else {
        return Err("hello params did not serialize to object".into());
    };
    Ok(Envelope::Req {
        id,
        method: "hello".to_owned(),
        params: map,
    })
}

#[test]
fn dual_host_team_id_and_audit_token_auth_fail_closed() -> TestResult {
    let local_auth = BridgeAuthConfig::with_team_id("OWOTEAM123")?;
    let remote_auth = BridgeAuthConfig::with_team_id("OWOTEAM123")?;

    let local_self = dev_id_sig("com.owo.ssh-bridge", "OWOTEAM123");
    let local_peer = sample_peer(
        501,
        20,
        1001,
        Some(dev_id_sig("com.owo.owod", "OWOTEAM123")),
    );
    let remote_peer = sample_peer(
        502,
        20,
        2002,
        Some(dev_id_sig("com.owo.owod", "OWOTEAM123")),
    );

    verify_bridge_peer(&local_peer, Some(&local_self), &local_auth)?;
    verify_bridge_peer(&remote_peer, None, &remote_auth)?;

    // Reject all-zero audit_token_t.
    let mut zero_peer = local_peer.clone();
    zero_peer.audit_token = [0u32; 8];
    let err = verify_bridge_peer(&zero_peer, Some(&local_self), &local_auth)
        .err()
        .ok_or("expected all-zero audit token rejection")?;
    assert_eq!(err.error_code(), ErrorCode::Unauthorized);

    // Reject INVALID_AUDIT_TOKEN ([u32::MAX; 8]).
    let mut invalid_peer = local_peer.clone();
    invalid_peer.audit_token = INVALID_AUDIT_TOKEN;
    let err = verify_bridge_peer(&invalid_peer, Some(&local_self), &local_auth)
        .err()
        .ok_or("expected INVALID_AUDIT_TOKEN rejection")?;
    assert_eq!(err.error_code(), ErrorCode::Unauthorized);

    // Reject ad-hoc signature under Team-ID enforcement.
    let adhoc_peer = sample_peer(
        501,
        20,
        1002,
        Some(PeerCodeSigningIdentity {
            signing_identifier: Some("com.owo.owod".into()),
            team_identifier: None,
            is_adhoc: true,
            is_valid: true,
        }),
    );
    let err = verify_bridge_peer(&adhoc_peer, Some(&local_self), &local_auth)
        .err()
        .ok_or("expected ad-hoc rejection")?;
    assert_eq!(err.error_code(), ErrorCode::Unauthorized);

    // Reject mismatched Team-ID.
    let wrong_team = sample_peer(501, 20, 1003, Some(dev_id_sig("com.owo.owod", "OTHER999")));
    let err = verify_bridge_peer(&wrong_team, Some(&local_self), &local_auth)
        .err()
        .ok_or("expected wrong team rejection")?;
    assert_eq!(err.error_code(), ErrorCode::Unauthorized);

    // Reject missing code signing identity when policy requires it.
    let unsigned_peer = sample_peer(501, 20, 1004, None);
    let err = verify_bridge_peer(&unsigned_peer, Some(&local_self), &local_auth)
        .err()
        .ok_or("expected unsigned peer rejection")?;
    assert_eq!(err.error_code(), ErrorCode::Unauthorized);

    // Reject PTY descendant when policy enables reject_pty_descendants.
    let mut pty_auth = local_auth.clone();
    pty_auth.reject_pty_descendants = true;
    let mut pty_peer = local_peer;
    pty_peer.origin = CallerOrigin::PtyDescendant;
    let err = verify_bridge_peer(&pty_peer, Some(&local_self), &pty_auth)
        .err()
        .ok_or("expected PTY descendant rejection")?;
    assert_eq!(err.error_code(), ErrorCode::PtyAncestryDenied);

    Ok(())
}

#[test]
fn ssh_command_builder_hardens_args_and_rejects_injection() -> TestResult {
    let mut spec = SshBridgeSpec::new("alice@mac-studio.local", "workstation", "mac-studio")?;
    spec.remote_team_id = Some("OWOTEAM123".to_owned());
    spec.initial_credit_bytes = Some(65_536);

    let args = build_ssh_bridge_args(&spec)?;
    assert_eq!(args[0], "-T");
    assert!(args.contains(&"BatchMode=yes".to_owned()));
    assert!(args.contains(&"ConnectTimeout=5".to_owned()));
    assert!(args.contains(&"ServerAliveInterval=10".to_owned()));
    assert!(args.contains(&"ServerAliveCountMax=3".to_owned()));
    assert!(args.contains(&"ControlMaster=no".to_owned()));
    assert!(args.contains(&"ClearAllForwardings=yes".to_owned()));
    assert!(args.contains(&"ForwardAgent=no".to_owned()));
    assert!(args.contains(&"ForwardX11=no".to_owned()));
    assert_eq!(args[args.len() - 3], "--");
    assert_eq!(args[args.len() - 2], "alice@mac-studio.local");
    assert_eq!(
        args[args.len() - 1],
        "owo bridge-stdio --host-id mac-studio --peer-host-id workstation --require-team-id OWOTEAM123 --initial-credit-bytes 65536"
    );

    // Leading '-' option injection must fail closed.
    assert!(SshBridgeSpec::new("-oProxyCommand=id", "box-a", "box-b").is_err());
    // Shell metacharacters must fail closed.
    assert!(SshBridgeSpec::new("host;id", "box-a", "box-b").is_err());
    // Reserved host IDs must fail closed.
    assert!(SshBridgeSpec::new("box-b", "local", "box-b").is_err());
    assert!(SshBridgeSpec::new("box-b", "box-a", "all").is_err());
    // Self-bridging must fail closed.
    assert!(SshBridgeSpec::new("box-a", "box-a", "box-a").is_err());
    // Path traversal in remote_binary must fail closed.
    let mut bad_bin = SshBridgeSpec::new("box-b", "box-a", "box-b")?;
    bad_bin.remote_binary = "../bin/owo".to_owned();
    assert!(build_ssh_bridge_args(&bad_bin).is_err());

    assert_eq!(sanitize_host_id_slug("My_MacBook.local"), "my-macbook");
    assert_eq!(sanitize_host_id_slug("local"), "remote-host");
    assert_eq!(sanitize_host_id_slug("all"), "remote-host");

    Ok(())
}

#[test]
fn hello_strips_scm_rights_and_fails_closed_when_required() -> TestResult {
    let cfg = BridgeConfig::new("box-a")?.with_peer_host_id("box-b")?;
    let mut engine = BridgeEngine::new(cfg)?;

    // Optional scm_rights in features[] is stripped while requested inband_streams is preserved.
    let req = sample_hello_req(
        1,
        vec![FEATURE_SCM_RIGHTS, FEATURE_INBAND_STREAMS, "rpc_cancel"],
        vec![],
    )?;
    let actions = engine.on_from_local(WireFrame::Control(req))?;
    assert!(actions.to_local.is_empty());
    assert_eq!(actions.to_stdio.len(), 1);
    match &actions.to_stdio[0] {
        WireFrame::Control(Envelope::Req { params, .. }) => {
            let feats = params
                .get("features")
                .and_then(Value::as_array)
                .ok_or("missing features array")?;
            assert!(!feats.iter().any(|v| v.as_str() == Some(FEATURE_SCM_RIGHTS)));
            assert!(feats
                .iter()
                .any(|v| v.as_str() == Some(FEATURE_INBAND_STREAMS)));
            assert!(feats
                .iter()
                .any(|v| v.as_str() == Some(FEATURE_STREAM_CREDIT)));
        }
        other => return Err(format!("expected Req, got {other:?}").into()),
    }

    // Response advertising scm_rights from peer ALSO has scm_rights stripped.
    let res_obj = HelloResult {
        protocol: PROTOCOL_NAME.to_owned(),
        negotiated_protocol_version: PROTOCOL_VERSION,
        server_protocol_version: PROTOCOL_VERSION,
        server_min_protocol_version: MIN_PROTOCOL_VERSION,
        protocol_compat: None,
        daemon_version: "2.0.0".to_owned(),
        session_id: "ses_0123456789abcdef".to_owned(),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        ping_interval_ms: 0,
        idle_timeout_ms: 45_000,
        capabilities: vec!["events".into()],
        snapshot: HelloSnapshot {
            theme_preset: Some(ThemePreset::OwoBrass),
            config_rev: 1,
        },
        features: vec![FEATURE_SCM_RIGHTS.into(), FEATURE_INBAND_STREAMS.into()],
        client_id: Some("cli_abc12345".into()),
        hub_epoch: Some(1),
    };
    let Value::Object(res_map) = serde_json::to_value(&res_obj)? else {
        return Err("hello result did not serialize to object".into());
    };
    let res_actions = engine.on_from_stdio(WireFrame::Control(Envelope::ResOk {
        id: 1,
        result: res_map,
    }))?;
    match &res_actions.to_local[0] {
        WireFrame::Control(Envelope::ResOk { result, .. }) => {
            let feats = result
                .get("features")
                .and_then(Value::as_array)
                .ok_or("missing features array in hello result")?;
            assert!(!feats.iter().any(|v| v.as_str() == Some(FEATURE_SCM_RIGHTS)));
            assert!(feats
                .iter()
                .any(|v| v.as_str() == Some(FEATURE_INBAND_STREAMS)));
        }
        other => return Err(format!("expected ResOk, got {other:?}").into()),
    }
    assert_eq!(engine.stats().scm_rights_stripped, 2);

    // Requiring scm_rights fails closed immediately with UNSUPPORTED_TRANSPORT.
    let req_fail = sample_hello_req(3, vec![FEATURE_SCM_RIGHTS], vec![FEATURE_SCM_RIGHTS])?;
    let fail_actions = engine.on_from_local(WireFrame::Control(req_fail))?;
    assert!(fail_actions.to_stdio.is_empty());
    match &fail_actions.to_local[0] {
        WireFrame::Control(Envelope::ResErr { id, error }) => {
            assert_eq!(*id, 3);
            assert_eq!(error.code, ErrorCode::UnsupportedTransport);
        }
        other => return Err(format!("expected ResErr, got {other:?}").into()),
    }

    Ok(())
}

#[test]
fn stream_open_converts_fd_and_shm_to_inband_and_rejects_fd_responses() -> TestResult {
    let cfg = BridgeConfig::new("box-a")?.with_peer_host_id("box-b")?;
    let mut engine = BridgeEngine::new(cfg)?;

    // Outbound stream.open requesting fd + shm with fd_kind=socket converts strictly to inband.
    let open_params = StreamOpenParams {
        service_id: "ptyd".to_owned(),
        purpose: "pty.io".to_owned(),
        transports: vec![StreamTransport::Fd, StreamTransport::Shm],
        fd_kind: Some(StreamFdKind::Socket),
        max_bytes: Some(4096),
        host_id: Some("box-b".to_owned()),
        extra: Map::new(),
    };
    let Value::Object(map) = serde_json::to_value(&open_params)? else {
        return Err("stream.open params did not serialize to object".into());
    };
    let actions = engine.on_from_local(WireFrame::Control(Envelope::Req {
        id: 11,
        method: "stream.open".to_owned(),
        params: map,
    }))?;
    assert_eq!(actions.to_stdio.len(), 1);
    match &actions.to_stdio[0] {
        WireFrame::Control(Envelope::Req { params, .. }) => {
            let rewritten: StreamOpenParams =
                serde_json::from_value(Value::Object(params.clone()))?;
            assert_eq!(rewritten.transports, vec![StreamTransport::Inband]);
            assert_eq!(rewritten.fd_kind, None);
        }
        other => return Err(format!("expected Req, got {other:?}").into()),
    }
    assert_eq!(engine.stats().fd_streams_converted, 1);

    // If remote illegally replies with transport="fd", bridge fails closed with UNSUPPORTED_TRANSPORT.
    let bad_res = StreamOpenResult {
        stream_id: 7,
        transport: StreamTransport::Fd,
        fd_kind: Some(StreamFdKind::Socket),
        shm_bytes: None,
        extra: Map::new(),
    };
    let Value::Object(bad_map) = serde_json::to_value(&bad_res)? else {
        return Err("stream.open result did not serialize to object".into());
    };
    let bad_actions = engine.on_from_stdio(WireFrame::Control(Envelope::ResOk {
        id: 11,
        result: bad_map,
    }))?;
    match &bad_actions.to_local[0] {
        WireFrame::Control(Envelope::ResErr { id, error }) => {
            assert_eq!(*id, 11);
            assert_eq!(error.code, ErrorCode::UnsupportedTransport);
        }
        other => return Err(format!("expected ResErr, got {other:?}").into()),
    }
    assert_eq!(engine.credits().active_streams(), 0);

    // Smuggled legacy direct_socket_path fails closed.
    let mut smuggled = Map::new();
    smuggled.insert("service_id".into(), Value::String("ptyd".into()));
    smuggled.insert("purpose".into(), Value::String("pty.io".into()));
    smuggled.insert("transports".into(), json!(["inband"]));
    smuggled.insert(
        "direct_socket_path".into(),
        Value::String("/tmp/evil.sock".into()),
    );
    let smuggle_actions = engine.on_from_local(WireFrame::Control(Envelope::Req {
        id: 13,
        method: "stream.open".to_owned(),
        params: smuggled,
    }))?;
    assert!(smuggle_actions.to_stdio.is_empty());
    match &smuggle_actions.to_local[0] {
        WireFrame::Control(Envelope::ResErr { id, error }) => {
            assert_eq!(*id, 13);
            assert_eq!(error.code, ErrorCode::UnsupportedTransport);
        }
        other => return Err(format!("expected ResErr, got {other:?}").into()),
    }

    Ok(())
}

#[test]
fn inband_stream_credit_backpressure_replenishment_and_fd_adapter() -> TestResult {
    let mut cfg = BridgeConfig::new("box-a")?.with_peer_host_id("box-b")?;
    cfg.initial_credit_bytes = 16;
    cfg.max_queued_bytes_per_stream = 32;
    let mut engine = BridgeEngine::new(cfg)?;

    // Open stream 5 via stream.open request + inband response.
    let open_params = StreamOpenParams {
        service_id: "ptyd".to_owned(),
        purpose: "pty.io".to_owned(),
        transports: vec![StreamTransport::Fd],
        fd_kind: Some(StreamFdKind::Socket),
        max_bytes: None,
        host_id: Some("box-b".to_owned()),
        extra: Map::new(),
    };
    let Value::Object(open_map) = serde_json::to_value(&open_params)? else {
        return Err("serialize stream.open".into());
    };
    let _ = engine.on_from_local(WireFrame::Control(Envelope::Req {
        id: 21,
        method: "stream.open".to_owned(),
        params: open_map,
    }))?;
    let ok_res = StreamOpenResult {
        stream_id: 5,
        transport: StreamTransport::Inband,
        fd_kind: None,
        shm_bytes: None,
        extra: Map::new(),
    };
    let Value::Object(ok_map) = serde_json::to_value(&ok_res)? else {
        return Err("serialize stream.open result".into());
    };
    let _ = engine.on_from_stdio(WireFrame::Control(Envelope::ResOk {
        id: 21,
        result: ok_map,
    }))?;
    assert_eq!(engine.credits().active_streams(), 1);

    // Send 10 bytes immediately (send_credit: 16 -> 6).
    let a1 = engine.on_from_local(WireFrame::Inband(InbandFrame {
        stream_id: 5,
        payload: b"0123456789".to_vec(),
    }))?;
    assert_eq!(a1.to_stdio.len(), 1);

    // Send 12 bytes: 6 bytes emit immediately, 6 bytes remain queued waiting for credit.
    let a2 = engine.on_from_local(WireFrame::Inband(InbandFrame {
        stream_id: 5,
        payload: b"abcdefghijkl".to_vec(),
    }))?;
    assert_eq!(a2.to_stdio.len(), 1);
    assert_eq!(
        a2.to_stdio[0],
        WireFrame::Inband(InbandFrame {
            stream_id: 5,
            payload: b"abcdef".to_vec(),
        })
    );
    let snap = engine
        .credits()
        .snapshot(5)
        .ok_or("missing stream 5 snapshot")?;
    assert_eq!(snap.send_credit, 0);
    assert_eq!(snap.pending_outbound_bytes, 6);

    // Exceeding max_queued_bytes_per_stream (32) fails closed with SlowConsumer.
    let err = engine
        .on_from_local(WireFrame::Inband(InbandFrame {
            stream_id: 5,
            payload: vec![b'x'; 27],
        }))
        .err()
        .ok_or("expected SlowConsumer overflow")?;
    assert_eq!(err.error_code(), ErrorCode::SlowConsumer);

    // Peer sends stream.credit granting 16 bytes -> drains queued "ghijkl" and leaves 10 credit.
    let grant = StreamCreditParams {
        stream_id: 5,
        grant_bytes: 16,
        origin_host: Some("box-b".to_owned()),
        hop_count: Some(1),
    };
    let a3 = engine.on_from_stdio(WireFrame::Control(Envelope::Notify {
        method: METHOD_STREAM_CREDIT.to_owned(),
        seq: None,
        ts_ms: None,
        params: grant.to_json_map()?,
    }))?;
    assert!(a3.to_local.is_empty());
    assert_eq!(
        a3.to_stdio,
        vec![WireFrame::Inband(InbandFrame {
            stream_id: 5,
            payload: b"ghijkl".to_vec(),
        })]
    );
    let snap = engine
        .credits()
        .snapshot(5)
        .ok_or("missing stream 5 snapshot")?;
    assert_eq!(snap.send_credit, 10);
    assert_eq!(snap.pending_outbound_bytes, 0);

    // Inbound 8 bytes (= half of 16) automatically emits stream.credit grant back to peer.
    let a4 = engine.on_from_stdio(WireFrame::Inband(InbandFrame {
        stream_id: 5,
        payload: b"inbound!".to_vec(),
    }))?;
    assert_eq!(a4.to_local.len(), 1);
    assert_eq!(a4.to_stdio.len(), 1);
    match &a4.to_stdio[0] {
        WireFrame::Control(Envelope::Notify { method, params, .. }) => {
            assert_eq!(method, METHOD_STREAM_CREDIT);
            let parsed: StreamCreditParams = serde_json::from_value(Value::Object(params.clone()))?;
            assert_eq!(parsed.stream_id, 5);
            assert_eq!(parsed.grant_bytes, 8);
            assert_eq!(parsed.origin_host.as_deref(), Some("box-a"));
            assert_eq!(parsed.hop_count, Some(1));
        }
        other => return Err(format!("expected stream.credit notify, got {other:?}").into()),
    }

    // Inbound burst exceeding recv_credit (16) fails closed with SlowConsumer.
    let err = engine
        .on_from_stdio(WireFrame::Inband(InbandFrame {
            stream_id: 5,
            payload: vec![b'z'; 17],
        }))
        .err()
        .ok_or("expected SlowConsumer on inbound credit violation")?;
    assert_eq!(err.error_code(), ErrorCode::SlowConsumer);

    // Local FD stream adapter converts socketpair bytes into credit-governed InbandFrames.
    let (mut writer_end, mut reader_end) = UnixStream::pair()?;
    let mut ctrl = CreditFlowController::new(8, 64, MAX_FRAME_BYTES)?;
    ctrl.open_stream(9)?;
    writer_end.write_all(b"hello-world!")?;
    drop(writer_end);
    let (frames, eof) = pump_fd_stream_to_inband(&mut reader_end, 9, 32, &mut ctrl)?;
    assert!(!eof);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].payload, b"hello-wo");
    let drained = ctrl.on_credit_grant(9, 8)?;
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].payload, b"rld!");
    let (after_eof, is_eof) = pump_fd_stream_to_inband(&mut reader_end, 9, 32, &mut ctrl)?;
    assert!(after_eof.is_empty());
    assert!(is_eof);

    // stream.close releases stream 5 cleanly.
    let mut close_map = Map::new();
    close_map.insert("stream_id".into(), Value::from(5u32));
    close_map.insert("origin_host".into(), Value::String("box-b".into()));
    close_map.insert("hop_count".into(), Value::from(1u8));
    let _ = engine.on_from_stdio(WireFrame::Control(Envelope::Notify {
        method: METHOD_STREAM_CLOSE.to_owned(),
        seq: None,
        ts_ms: None,
        params: close_map,
    }))?;
    assert_eq!(engine.credits().active_streams(), 0);

    Ok(())
}

#[test]
fn provenance_stamping_and_hop_count_loop_prevention_fail_closed() -> TestResult {
    let cfg = BridgeConfig::new("box-a")?.with_peer_host_id("box-b")?;
    let mut engine = BridgeEngine::new(cfg)?;

    // Outbound notify gets origin_host="box-a" and hop_count=1.
    let mut notify_params = Map::new();
    notify_params.insert("topic".into(), Value::String("ptyd.session.updated".into()));
    notify_params.insert("source_service".into(), Value::String("ptyd".into()));
    notify_params.insert("payload".into(), json!({"state": "ready"}));
    let actions = engine.on_from_local(WireFrame::Control(Envelope::Notify {
        method: "event.emit".to_owned(),
        seq: Some(1),
        ts_ms: Some(1_700_000_000_000),
        params: notify_params,
    }))?;
    match &actions.to_stdio[0] {
        WireFrame::Control(Envelope::Notify { params, .. }) => {
            assert_eq!(
                params.get("origin_host").and_then(Value::as_str),
                Some("box-a")
            );
            assert_eq!(params.get("hop_count").and_then(Value::as_u64), Some(1));
        }
        other => return Err(format!("expected Notify, got {other:?}").into()),
    }

    // Attempting to forward an already-bridged (hop_count=1) notify across a 2nd hop fails closed.
    let mut multi_hop = Map::new();
    multi_hop.insert("origin_host".into(), Value::String("box-c".into()));
    multi_hop.insert("hop_count".into(), Value::from(1u8));
    let err = engine
        .on_from_local(WireFrame::Control(Envelope::Notify {
            method: "event.emit".to_owned(),
            seq: Some(2),
            ts_ms: None,
            params: multi_hop,
        }))
        .err()
        .ok_or("expected multi-hop CycleDetected on egress")?;
    assert_eq!(err.error_code(), ErrorCode::CycleDetected);

    // Inbound notify with hop_count > 1 fails closed with CycleDetected.
    let mut hop2 = Map::new();
    hop2.insert("origin_host".into(), Value::String("box-c".into()));
    hop2.insert("hop_count".into(), Value::from(2u8));
    let err = engine
        .on_from_stdio(WireFrame::Control(Envelope::Notify {
            method: "event.emit".to_owned(),
            seq: Some(3),
            ts_ms: None,
            params: hop2,
        }))
        .err()
        .ok_or("expected hop_count=2 CycleDetected on ingress")?;
    assert_eq!(err.error_code(), ErrorCode::CycleDetected);

    // Inbound notify reflected back to local_host_id ("box-a") fails closed with CycleDetected.
    let mut reflected = Map::new();
    reflected.insert("origin_host".into(), Value::String("box-a".into()));
    reflected.insert("hop_count".into(), Value::from(1u8));
    let err = engine
        .on_from_stdio(WireFrame::Control(Envelope::Notify {
            method: "event.emit".to_owned(),
            seq: Some(4),
            ts_ms: None,
            params: reflected,
        }))
        .err()
        .ok_or("expected reflection CycleDetected on ingress")?;
    assert_eq!(err.error_code(), ErrorCode::CycleDetected);

    // Inbound Req with hop_count=2 replies with ResErr(CYCLE_DETECTED) and never reaches local owod.
    let mut bad_req = Map::new();
    bad_req.insert("service_id".into(), Value::String("ptyd".into()));
    bad_req.insert("action".into(), Value::String("list".into()));
    bad_req.insert("origin_host".into(), Value::String("box-c".into()));
    bad_req.insert("hop_count".into(), Value::from(2u8));
    let req_actions = engine.on_from_stdio(WireFrame::Control(Envelope::Req {
        id: 31,
        method: "service.call".to_owned(),
        params: bad_req,
    }))?;
    assert!(req_actions.to_local.is_empty());
    match &req_actions.to_stdio[0] {
        WireFrame::Control(Envelope::ResErr { id, error }) => {
            assert_eq!(*id, 31);
            assert_eq!(error.code, ErrorCode::CycleDetected);
        }
        other => return Err(format!("expected ResErr(CycleDetected), got {other:?}").into()),
    }

    // Valid bridged service.call Req strips bridge provenance before local owod so ServiceCallParams
    // (`deny_unknown_fields`) deserializes cleanly.
    let mut call_map = Map::new();
    call_map.insert("service_id".into(), Value::String("ptyd".into()));
    call_map.insert("action".into(), Value::String("list".into()));
    call_map.insert("origin_host".into(), Value::String("box-b".into()));
    call_map.insert("hop_count".into(), Value::from(1u8));
    let clean_actions = engine.on_from_stdio(WireFrame::Control(Envelope::Req {
        id: 33,
        method: "service.call".to_owned(),
        params: call_map,
    }))?;
    match &clean_actions.to_local[0] {
        WireFrame::Control(Envelope::Req { params, .. }) => {
            let parsed: ServiceCallParams = serde_json::from_value(Value::Object(params.clone()))?;
            parsed.validate()?;
            assert_eq!(parsed.service_id, "ptyd");
            assert_eq!(parsed.action, "list");
        }
        other => return Err(format!("expected clean Req to local, got {other:?}").into()),
    }

    // Without peer_host_id, inbound notify missing origin_host must fail closed.
    let strict_cfg = BridgeConfig::new("box-z")?;
    let mut strict_engine = BridgeEngine::new(strict_cfg)?;
    let err = strict_engine
        .on_from_stdio(WireFrame::Control(Envelope::Notify {
            method: "event.emit".to_owned(),
            seq: None,
            ts_ms: None,
            params: Map::new(),
        }))
        .err()
        .ok_or("expected missing origin_host rejection")?;
    assert_eq!(err.error_code(), ErrorCode::InvalidParams);

    Ok(())
}

#[test]
fn real_unix_socket_dual_host_bridge_end_to_end() -> TestResult {
    let dir = unique_test_dir("e2e")?;
    let remote_sock = dir.join("remote-owod.sock");
    let listener = CtlUnixListener::bind(&remote_sock)?;

    // Remote mock owod speaking owo-ctl v2 over verified 0600 AF_UNIX socket.
    let remote_hub = thread::spawn(move || -> Result<Vec<u8>, String> {
        let (stream, peer) = listener.accept_verified().map_err(|e| e.to_string())?;
        // Prove remote kernel verified non-zero audit_token_t independently.
        if peer.audit_token == [0u32; 8] || peer.audit_token == INVALID_AUDIT_TOKEN {
            return Err("invalid remote peer audit_token".into());
        }
        let mut session = CtlServerSession::new(stream, peer);
        let cfg = ServerConfig {
            direct_local_socket: true,
            local_host_id: Some("box-b".into()),
            ..ServerConfig::default()
        };
        let hello = session
            .accept_hello(
                &cfg,
                "ses_0123456789abcdef".into(),
                HelloSnapshot {
                    theme_preset: Some(ThemePreset::OwoBrass),
                    config_rev: 3,
                },
            )
            .map_err(|e| e.to_string())?;
        if hello.features.iter().any(|f| f == FEATURE_SCM_RIGHTS) {
            return Err("remote hub should never see scm_rights through bridge".into());
        }

        let mut received_inband = Vec::new();
        while let Ok(frame) = session.recv_wire_frame() {
            match frame {
                WireFrame::Control(Envelope::Req { id, method, params })
                    if method == "service.call" =>
                {
                    let call: ServiceCallParams =
                        serde_json::from_value(Value::Object(params)).map_err(|e| e.to_string())?;
                    call.validate().map_err(|e| e.to_string())?;
                    let mut res = Map::new();
                    res.insert("handled_by".into(), Value::String("box-b".into()));
                    res.insert("action".into(), Value::String(call.action));
                    session
                        .send_response_ok(id, res)
                        .map_err(|e| e.to_string())?;
                }
                WireFrame::Control(Envelope::Req { id, method, params })
                    if method == "stream.open" =>
                {
                    let open: StreamOpenParams =
                        serde_json::from_value(Value::Object(params)).map_err(|e| e.to_string())?;
                    if open.transports != vec![StreamTransport::Inband] {
                        return Err(format!(
                            "expected inband transport, got {:?}",
                            open.transports
                        ));
                    }
                    let res = StreamOpenResult {
                        stream_id: 42,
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
                WireFrame::Inband(inband) => {
                    if inband.stream_id != 42 {
                        return Err(format!("unexpected stream_id {}", inband.stream_id));
                    }
                    received_inband.extend_from_slice(&inband.payload);
                    if received_inband.len() >= 48 {
                        // Push a notification from remote owod back through the bridge.
                        let mut p = Map::new();
                        p.insert("topic".into(), Value::String("ptyd.stream.done".into()));
                        p.insert("source_service".into(), Value::String("ptyd".into()));
                        p.insert("payload".into(), json!({"bytes": received_inband.len()}));
                        session
                            .send_stamped_notify("event.emit", Some(1_700_000_000_001), p)
                            .map_err(|e| e.to_string())?;
                    }
                }
                _ => {}
            }
        }
        Ok(received_inband)
    });

    // Simulate SSH stdio pipe between local bridge (box-a) and remote bridge (box-b).
    let (stdio_local_end, stdio_remote_end) = UnixStream::pair()?;
    let stdio_local_in = stdio_local_end.try_clone()?;
    let stdio_local_out = stdio_local_end;
    let stdio_remote_in = stdio_remote_end.try_clone()?;
    let stdio_remote_out = stdio_remote_end;

    // Local client <-> local bridge socketpair.
    let (mut local_client, local_bridge_sock) = UnixStream::pair()?;

    // Remote end (box-b): connects to remote_sock with verified audit_token_t peer auth!
    let remote_sock_clone = remote_sock.clone();
    let remote_bridge = thread::spawn(move || -> Result<_, BridgeError> {
        let mut remote_cfg = BridgeConfig::new("box-b")?.with_peer_host_id("box-a")?;
        remote_cfg.initial_credit_bytes = 20;
        run_stdio_bridge_on_socket(
            &remote_sock_clone,
            DEFAULT_CONNECT_TIMEOUT,
            remote_cfg,
            stdio_remote_in,
            stdio_remote_out,
        )
    });

    // Local end (box-a): bridges local_bridge_sock <-> SSH stdio pipe!
    let local_bridge = thread::spawn(move || -> Result<_, BridgeError> {
        let mut local_cfg = BridgeConfig::new("box-a")?.with_peer_host_id("box-b")?;
        local_cfg.initial_credit_bytes = 20;
        run_stdio_bridge(
            local_cfg,
            local_bridge_sock,
            stdio_local_in,
            stdio_local_out,
        )
    });

    // 1. Local client sends hello advertising scm_rights -> bridge strips it.
    let hello = sample_hello_req(1, vec![FEATURE_SCM_RIGHTS, FEATURE_INBAND_STREAMS], vec![])?;
    write_wire_frame(
        &mut local_client,
        &WireFrame::Control(hello),
        MAX_FRAME_BYTES,
    )?;
    match read_wire_frame(&mut local_client, MAX_FRAME_BYTES)? {
        WireFrame::Control(Envelope::ResOk { id, result }) => {
            assert_eq!(id, 1);
            let feats = result
                .get("features")
                .and_then(Value::as_array)
                .ok_or("missing hello result features")?;
            assert!(!feats.iter().any(|v| v.as_str() == Some(FEATURE_SCM_RIGHTS)));
            assert!(feats
                .iter()
                .any(|v| v.as_str() == Some(FEATURE_INBAND_STREAMS)));
        }
        other => return Err(format!("expected hello ResOk, got {other:?}").into()),
    }

    // 2. Local client invokes service.call across bridge.
    let mut call_params = Map::new();
    call_params.insert("service_id".into(), Value::String("ptyd".into()));
    call_params.insert("action".into(), Value::String("ping_box".into()));
    write_wire_frame(
        &mut local_client,
        &WireFrame::Control(Envelope::Req {
            id: 3,
            method: "service.call".to_owned(),
            params: call_params,
        }),
        MAX_FRAME_BYTES,
    )?;
    match read_wire_frame(&mut local_client, MAX_FRAME_BYTES)? {
        WireFrame::Control(Envelope::ResOk { id, result }) => {
            assert_eq!(id, 3);
            assert_eq!(
                result.get("handled_by").and_then(Value::as_str),
                Some("box-b")
            );
            assert_eq!(
                result.get("action").and_then(Value::as_str),
                Some("ping_box")
            );
        }
        other => return Err(format!("expected service.call ResOk, got {other:?}").into()),
    }

    // 3. Local client opens stream requesting `fd` -> converted to `inband` (stream_id = 42).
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
        &mut local_client,
        &WireFrame::Control(Envelope::Req {
            id: 5,
            method: "stream.open".to_owned(),
            params: open_map,
        }),
        MAX_FRAME_BYTES,
    )?;
    match read_wire_frame(&mut local_client, MAX_FRAME_BYTES)? {
        WireFrame::Control(Envelope::ResOk { id, result }) => {
            assert_eq!(id, 5);
            let res: StreamOpenResult = serde_json::from_value(Value::Object(result))?;
            assert_eq!(res.stream_id, 42);
            assert_eq!(res.transport, StreamTransport::Inband);
        }
        other => return Err(format!("expected stream.open ResOk, got {other:?}").into()),
    }

    // 4. Send 48 bytes (> initial 20-byte credit window!) -> proves automatic stream.credit
    // replenishment across both bridges delivers all 48 bytes in order!
    let expected_payload: Vec<u8> = (0u8..48u8).collect();
    for chunk in expected_payload.chunks(16) {
        write_wire_frame(
            &mut local_client,
            &WireFrame::Inband(InbandFrame {
                stream_id: 42,
                payload: chunk.to_vec(),
            }),
            MAX_FRAME_BYTES,
        )?;
    }

    // 5. Receive remote-pushed event.emit stamped with origin_host="box-b", hop_count=1!
    match read_wire_frame(&mut local_client, MAX_FRAME_BYTES)? {
        WireFrame::Control(Envelope::Notify { method, params, .. }) => {
            assert_eq!(method, "event.emit");
            assert_eq!(
                params.get("origin_host").and_then(Value::as_str),
                Some("box-b")
            );
            assert_eq!(params.get("hop_count").and_then(Value::as_u64), Some(1));
        }
        other => return Err(format!("expected event.emit Notify, got {other:?}").into()),
    }

    // Close cleanly and verify all 48 bytes arrived intact plus credit grants fired.
    drop(local_client);
    let local_stats = local_bridge.join().map_err(|_| "local bridge panicked")??;
    let remote_stats = remote_bridge
        .join()
        .map_err(|_| "remote bridge panicked")??;
    let received_bytes = remote_hub
        .join()
        .map_err(|_| "remote hub panicked")?
        .map_err(|e| format!("remote hub error: {e}"))?;

    assert_eq!(received_bytes, expected_payload);
    assert!(local_stats.credit_grants_received >= 1);
    assert!(remote_stats.credit_grants_sent >= 1);
    assert!(local_stats.fd_streams_converted >= 1);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn connect_authenticated_owod_fails_closed_on_insecure_dir_and_symlink() -> TestResult {
    let dir = unique_test_dir("insecure")?;
    let sock = dir.join("owod.sock");
    let _listener = CtlUnixListener::bind(&sock)?;

    // Widen parent dir permissions to 0755 -> must fail closed before connect!
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))?;
    let err =
        connect_authenticated_owod(&sock, Duration::from_secs(1), &BridgeAuthConfig::default())
            .err()
            .ok_or("expected insecure 0755 dir rejection")?;
    assert_eq!(err.error_code(), ErrorCode::Unauthorized);

    // Restore 0700 and test symlink refusal.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let symlink = dir.join("link.sock");
    std::os::unix::fs::symlink(&sock, &symlink)?;
    let err = connect_authenticated_owod(
        &symlink,
        Duration::from_secs(1),
        &BridgeAuthConfig::default(),
    )
    .err()
    .ok_or("expected symlink socket rejection")?;
    assert_eq!(err.error_code(), ErrorCode::Unauthorized);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn review_ratchet_cold_launchd_hello_subset_duplicate_id_and_credit_edge_cases() -> TestResult {
    // 1. Cold launchd post-hello re-verification fails closed on pid=1 or missing code signing.
    let signed_policy = PeerAuthPolicy {
        verify_code_signing: true,
        required_team_id: Some("OWOTEAM123".into()),
        mux_pids: Vec::new(),
        reject_pty_descendants: false,
    };
    let still_launchd = sample_peer(0, 0, 1, None);
    let err = verify_post_launchd_peer(&still_launchd, &signed_policy)
        .err()
        .ok_or("expected still-launchd rejection")?;
    assert_eq!(err.error_code(), ErrorCode::Unauthorized);

    let unsigned_user = sample_peer(501, 20, 4242, None);
    let err = verify_post_launchd_peer(&unsigned_user, &signed_policy)
        .err()
        .ok_or("expected missing code_signing rejection after launchd handoff")?;
    assert_eq!(err.error_code(), ErrorCode::Unauthorized);

    let signed_user = sample_peer(
        501,
        20,
        4242,
        Some(dev_id_sig("com.owo.owod", "OWOTEAM123")),
    );
    verify_post_launchd_peer(&signed_user, &signed_policy)?;

    // 2. Hello subset invariant + max_frame_bytes clamping: client omitting `inband_streams`
    //    must NOT receive unrequested synthesized features back in HelloResult.features.
    let mut cfg = BridgeConfig::new("box-a")?.with_peer_host_id("box-b")?;
    cfg.max_frame_bytes = 8_192;
    cfg.initial_credit_bytes = 32;
    cfg.max_queued_bytes_per_stream = 16;
    let mut engine = BridgeEngine::new(cfg)?;

    let req = sample_hello_req(1, vec!["rpc_cancel"], vec![])?;
    let a = engine.on_from_local(WireFrame::Control(req))?;
    match &a.to_stdio[0] {
        WireFrame::Control(Envelope::Req { params, .. }) => {
            assert_eq!(
                params.get("max_frame_bytes").and_then(Value::as_u64),
                Some(8_192)
            );
        }
        other => return Err(format!("expected clamped hello Req, got {other:?}").into()),
    }
    let res_obj = HelloResult {
        protocol: PROTOCOL_NAME.to_owned(),
        negotiated_protocol_version: PROTOCOL_VERSION,
        server_protocol_version: PROTOCOL_VERSION,
        server_min_protocol_version: MIN_PROTOCOL_VERSION,
        protocol_compat: None,
        daemon_version: "2.0.0".to_owned(),
        session_id: "ses_0123456789abcdef".to_owned(),
        max_frame_bytes: 8_192,
        ping_interval_ms: 0,
        idle_timeout_ms: 45_000,
        capabilities: vec!["events".into()],
        snapshot: HelloSnapshot {
            theme_preset: Some(ThemePreset::OwoBrass),
            config_rev: 1,
        },
        features: vec![
            "rpc_cancel".into(),
            FEATURE_INBAND_STREAMS.into(),
            FEATURE_STREAM_CREDIT.into(),
            FEATURE_SCM_RIGHTS.into(),
        ],
        client_id: Some("cli_0123456789abcdef".into()),
        hub_epoch: Some(1),
    };
    let Value::Object(res_map) = serde_json::to_value(&res_obj)? else {
        return Err("serialize hello result".into());
    };
    let res_a = engine.on_from_stdio(WireFrame::Control(Envelope::ResOk {
        id: 1,
        result: res_map,
    }))?;
    match &res_a.to_local[0] {
        WireFrame::Control(Envelope::ResOk { result, .. }) => {
            let feats: Vec<&str> = result
                .get("features")
                .and_then(Value::as_array)
                .ok_or("missing features")?
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert_eq!(feats, vec!["rpc_cancel"]);
        }
        other => return Err(format!("expected HelloRes, got {other:?}").into()),
    }

    // 3. Duplicate in-flight req.id fails closed and cannot evict StreamOpen tracking.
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
    let _ = engine.on_from_local(WireFrame::Control(Envelope::Req {
        id: 9,
        method: "stream.open".to_owned(),
        params: open_map,
    }))?;
    let dup = engine.on_from_local(WireFrame::Control(Envelope::Req {
        id: 9,
        method: "service.call".to_owned(),
        params: Map::new(),
    }))?;
    assert!(dup.to_stdio.is_empty());
    match &dup.to_local[0] {
        WireFrame::Control(Envelope::ResErr { id, error }) => {
            assert_eq!(*id, 9);
            assert_eq!(error.code, ErrorCode::InvalidParams);
        }
        other => return Err(format!("expected duplicate-id ResErr, got {other:?}").into()),
    }

    // Complete stream.open id=9 -> registers stream 12.
    let ok_open = StreamOpenResult {
        stream_id: 12,
        transport: StreamTransport::Inband,
        fd_kind: None,
        shm_bytes: None,
        extra: Map::new(),
    };
    let Value::Object(ok_open_map) = serde_json::to_value(&ok_open)? else {
        return Err("serialize stream.open res".into());
    };
    let _ = engine.on_from_stdio(WireFrame::Control(Envelope::ResOk {
        id: 9,
        result: ok_open_map,
    }))?;

    // 4. Post-drain queue cap: sending 32 bytes (= send_credit, > max_queued 16) succeeds cleanly!
    let drained = engine.on_from_local(WireFrame::Inband(InbandFrame {
        stream_id: 12,
        payload: vec![b'a'; 32],
    }))?;
    assert_eq!(drained.to_stdio.len(), 1);

    // 5. Looped egress stream.close fails closed with CycleDetected WITHOUT tearing down stream 12!
    let mut bad_close = Map::new();
    bad_close.insert("stream_id".into(), Value::from(12u32));
    bad_close.insert("origin_host".into(), Value::String("box-c".into()));
    bad_close.insert("hop_count".into(), Value::from(1u8));
    let err = engine
        .on_from_local(WireFrame::Control(Envelope::Notify {
            method: METHOD_STREAM_CLOSE.to_owned(),
            seq: None,
            ts_ms: None,
            params: bad_close,
        }))
        .err()
        .ok_or("expected CycleDetected on looped stream.close")?;
    assert_eq!(err.error_code(), ErrorCode::CycleDetected);
    assert_eq!(
        engine.credits().active_streams(),
        1,
        "rejected looped stream.close must not close live stream"
    );

    // 6. Local stream.credit reconciles local recv_credit atomically.
    let mut local_credit = Map::new();
    local_credit.insert("stream_id".into(), Value::from(12u32));
    local_credit.insert("grant_bytes".into(), Value::from(16u64));
    let _ = engine.on_from_local(WireFrame::Control(Envelope::Notify {
        method: METHOD_STREAM_CREDIT.to_owned(),
        seq: None,
        ts_ms: None,
        params: local_credit,
    }))?;
    let snap = engine.credits().snapshot(12).ok_or("missing stream 12")?;
    assert_eq!(snap.recv_credit, 48);

    // 7. Inbound events.emit Req preserves origin_host & hop_count into owod!
    let mut ev_req = Map::new();
    ev_req.insert("topic".into(), Value::String("ptyd.session.updated".into()));
    ev_req.insert("source_service".into(), Value::String("ptyd".into()));
    ev_req.insert("payload".into(), json!({"ok": true}));
    ev_req.insert("origin_host".into(), Value::String("box-b".into()));
    ev_req.insert("hop_count".into(), Value::from(1u8));
    let ev_actions = engine.on_from_stdio(WireFrame::Control(Envelope::Req {
        id: 51,
        method: "events.emit".to_owned(),
        params: ev_req,
    }))?;
    match &ev_actions.to_local[0] {
        WireFrame::Control(Envelope::Req { params, .. }) => {
            assert_eq!(
                params.get("origin_host").and_then(Value::as_str),
                Some("box-b")
            );
            assert_eq!(params.get("hop_count").and_then(Value::as_u64), Some(1));
        }
        other => return Err(format!("expected events.emit Req, got {other:?}").into()),
    }

    // 8. SSH target rejects user@-host option smuggling and forwards --max-frame-bytes.
    assert!(SshBridgeSpec::new("alice@-evil", "box-a", "box-b").is_err());
    let mut spec = SshBridgeSpec::new("alice@box-b", "box-a", "box-b")?;
    spec.max_frame_bytes = Some(16_384);
    let ssh_args = build_ssh_bridge_args(&spec)?;
    assert!(ssh_args
        .last()
        .is_some_and(|cmd| cmd.contains("--max-frame-bytes 16384")));

    Ok(())
}

/// A8.2: when the local `owod.sock` closes and the remote SSH child keeps stdout open without
/// hitting EOF, the bridge watchdog kills and reaps the child within the bounded grace window.
#[test]
fn a8_2_ssh_bridge_kills_hung_child_when_local_socket_closes() -> TestResult {
    let dir = unique_test_dir("hung-eof")?;
    let sock_path = dir.join("owod.sock");
    let listener = CtlUnixListener::bind(&sock_path)?;

    let server = thread::spawn(move || -> Result<(), String> {
        let (stream, _peer) = listener.accept_verified().map_err(|e| e.to_string())?;
        // Close the local socket immediately to trigger remote stdout EOF teardown.
        drop(stream);
        Ok(())
    });

    let cfg = BridgeConfig::new("box-a")?.with_peer_host_id("box-b")?;
    let started = std::time::Instant::now();
    let res = spawn_and_run_bridge_command(
        &sock_path,
        DEFAULT_CONNECT_TIMEOUT,
        cfg,
        "/bin/sh",
        &["-c".to_owned(), "exec /bin/sleep 30".to_owned()],
        Duration::from_millis(150),
    );
    let elapsed = started.elapsed();

    server
        .join()
        .map_err(|_| "server thread panicked")?
        .map_err(|e| format!("server failed: {e}"))?;
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        res.is_err(),
        "hung child killed after EOF grace should report an abnormal termination error"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "bridge hung waiting for remote stdout EOF ({elapsed:?})"
    );
    Ok(())
}

/// BR-10 (`PROG-100`): bridged `service.call` frames MUST strip kernel-verified local caller
/// metadata (`caller_pid`, `caller_role`, `caller_service_id`) so remote hubs never reject
/// bridged calls under `#[serde(deny_unknown_fields)]` or trust unverified cross-host PIDs.
#[test]
fn bridged_service_call_strips_caller_identity_fields() -> TestResult {
    let cfg = BridgeConfig::new("box-a")?.with_peer_host_id("box-b")?;
    let mut engine = BridgeEngine::new(cfg)?;

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".into()));
    params.insert("action".into(), Value::String("list_sessions".into()));
    params.insert("arguments".into(), json!({}));
    params.insert("caller_pid".into(), Value::from(4242));
    params.insert("caller_role".into(), Value::String("client".into()));
    params.insert("caller_service_id".into(), Value::String("mux".into()));

    let outbound = engine.on_from_local(WireFrame::Control(Envelope::Req {
        id: 77,
        method: "service.call".to_owned(),
        params: params.clone(),
    }))?;
    match &outbound.to_stdio[0] {
        WireFrame::Control(Envelope::Req { params, .. }) => {
            assert!(!params.contains_key("caller_pid"));
            assert!(!params.contains_key("caller_role"));
            assert!(!params.contains_key("caller_service_id"));
            assert_eq!(params.get("service_id").and_then(Value::as_str), Some("ptyd"));
        }
        other => return Err(format!("expected outbound Req, got {other:?}").into()),
    }

    let inbound = engine.on_from_stdio(WireFrame::Control(Envelope::Req {
        id: 78,
        method: "service.call".to_owned(),
        params,
    }))?;
    match &inbound.to_local[0] {
        WireFrame::Control(Envelope::Req { params, .. }) => {
            assert!(!params.contains_key("caller_pid"));
            assert!(!params.contains_key("caller_role"));
            assert!(!params.contains_key("caller_service_id"));
        }
        other => return Err(format!("expected inbound Req, got {other:?}").into()),
    }
    Ok(())
}
