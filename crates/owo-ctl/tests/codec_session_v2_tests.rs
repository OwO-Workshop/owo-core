//! TDD integration and conformance suite for `owo-ctl` v2 wire codec (`&RawValue` / `Box<RawValue>`,
//! MSB `bit 31` inband dispatch, fail-closed `bit 30` CBOR reservation), session handshake
//! (`features[]` intersection, `"scm_rights"` local-only gate, cold `launchd` post-handshake
//! `LOCAL_PEERTOKEN` + `verify_code_signing` re-verification), `hub_epoch`/`seq` stamping,
//! idempotent `rpc.cancel`, and all 9 Red-Team Invariants (Refs #18).

use std::io::Cursor;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::thread;
use std::time::Duration;

use owo_ctl::stream::{
    CBOR_RESERVED_BIT, INBAND_FRAME_BIT, InbandFrame, MAX_OPEN_STREAMS_PER_PEER, StreamFdKind,
    StreamTransport, encode_inband_frame,
};
use owo_ctl::{
    AuditToken, BorrowedRawEnvelope, CallerOrigin, ClientIdentity, ConfigChangedParams, CtlClient,
    CtlError, CtlServerSession, CtlUnixListener, Envelope, ErrorCode, ErrorObject, EventEmitParams,
    FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS, FrameDecoder, HelloParams,
    HelloSnapshot, MAX_CALL_STACK_DEPTH, MAX_CONNS_PER_SERVICE, MAX_FRAME_BYTES, MAX_JSON_DEPTH,
    MAX_NOTIFICATION_HOP_COUNT, MAX_STATE_KEYS_PER_SERVICE, PROTOCOL_NAME, PROTOCOL_VERSION,
    PeerAuthPolicy, PeerCodeSigningIdentity, PeerRole, RawEnvelope, RawWireFrame, RpcCancelParams,
    RpcCancelResult, ServerConfig, ServiceCallParams, StateDeltaParams, StreamOpenParams,
    ThemePreset, VerifiedPeer, WireFrame, decode_borrowed_raw_payload, decode_frame,
    decode_raw_frame, decode_raw_wire_frame, decode_wire_frame, encode_borrowed_raw_frame,
    encode_frame, encode_raw_frame, encode_wire_frame, enforce_call_deadline,
    event_topic_matches_service, is_async_op_worker_crashed, is_canonical_noop_config_value,
    is_circuit_breaker_fault, is_valid_event_topic, is_valid_job_progress_topic,
    is_valid_method_name, is_valid_topic_pattern, negotiate_features, negotiate_hello,
    read_raw_frame, read_raw_wire_frame, read_wire_frame, validate_call_stack, validate_frame_len,
    validate_peering_notification, validate_product_write_scope, validate_secret_config_write,
    validate_service_namespace_registration, validate_service_quotas, write_raw_frame,
    write_wire_frame,
};
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn sample_peer(euid: u32, pid: i32, signing: Option<PeerCodeSigningIdentity>) -> VerifiedPeer {
    let mut token: AuditToken = [0; 8];
    token[1] = euid;
    token[2] = euid;
    token[5] = pid.max(0) as u32;
    token[7] = 1;
    VerifiedPeer {
        euid,
        egid: euid,
        pid,
        pidversion: 1,
        audit_token: token,
        code_signing: signing,
        origin: CallerOrigin::LocalCli,
    }
}

fn sample_hello(features: Vec<String>, required_features: Vec<String>) -> HelloParams {
    HelloParams {
        protocol: PROTOCOL_NAME.into(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: PROTOCOL_VERSION,
        spec_version: Some("2.0.0".into()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Product,
        client: ClientIdentity {
            service_id: Some("synth-pro".into()),
            version: "2.0.0".into(),
            pid: 4242,
            instance_id: "inst_synth_01".into(),
        },
        capabilities: vec!["commands".into()],
        features,
        required_features,
    }
}

fn sample_snapshot() -> HelloSnapshot {
    HelloSnapshot {
        theme_preset: ThemePreset::OwoBrass,
        config_rev: 7,
    }
}

#[test]
fn codec_zero_parse_raw_value_roundtrip_and_strict_envelope_guards() -> TestResult {
    // Raw JSON with intentional key ordering and nested objects preserved verbatim through forwarding.
    let raw_json = br#"{"type":"req","id":1,"method":"service.call","params":{"z_last":2,"a_first":{"nested":[1,2,3]}}}"#;
    let borrowed = decode_borrowed_raw_payload(raw_json)?;
    match borrowed {
        BorrowedRawEnvelope::Req {
            id,
            ref method,
            params,
        } => {
            assert_eq!(id, 1);
            assert_eq!(method.as_ref(), "service.call");
            assert_eq!(params.get(), r#"{"z_last":2,"a_first":{"nested":[1,2,3]}}"#);
        }
        other => return Err(format!("expected BorrowedRawEnvelope::Req, got {other:?}").into()),
    }

    // Re-encode borrowed envelope directly into a wire frame without parsing `params`.
    let framed = encode_borrowed_raw_frame(&borrowed, MAX_FRAME_BYTES)?;
    let owned = decode_raw_frame(&framed, MAX_FRAME_BYTES)?;
    match &owned {
        RawEnvelope::Req { id, method, params } => {
            assert_eq!(*id, 1);
            assert_eq!(method, "service.call");
            assert_eq!(params.get(), r#"{"z_last":2,"a_first":{"nested":[1,2,3]}}"#);
        }
        other => return Err(format!("expected RawEnvelope::Req, got {other:?}").into()),
    }

    // Roundtrip owned RawEnvelope via read_raw_frame / write_raw_frame.
    let mut cursor = Cursor::new(Vec::new());
    write_raw_frame(&mut cursor, &owned, MAX_FRAME_BYTES)?;
    cursor.set_position(0);
    let read_back = read_raw_frame(&mut cursor, MAX_FRAME_BYTES)?;
    assert_eq!(encode_raw_frame(&read_back, MAX_FRAME_BYTES)?, framed);

    // ResOk, ResErr, Notify, Ping, Pong raw envelopes all round-trip.
    for sample in [
        r#"{"type":"res","id":3,"ok":true,"result":{"k":"v"}}"#,
        r#"{"type":"res","id":5,"ok":false,"error":{"code":"CANCELLED","message":"stopped"}}"#,
        r#"{"type":"notify","method":"event.emit","seq":9,"ts_ms":1234,"params":{"topic":"synth-pro.ready"}}"#,
        r#"{"type":"ping","ts_ms":42}"#,
        r#"{"type":"pong","ts_ms":42}"#,
    ] {
        let b = decode_borrowed_raw_payload(sample.as_bytes())?;
        let wire = encode_borrowed_raw_frame(&b, MAX_FRAME_BYTES)?;
        let decoded = decode_raw_frame(&wire, MAX_FRAME_BYTES)?;
        let reencoded = encode_raw_frame(&decoded, MAX_FRAME_BYTES)?;
        assert_eq!(reencoded, wire);
    }

    // Security invariants on RawEnvelope: reject non-object params/result/error, unknown top-level fields,
    // mismatched ok/error/result, id == 0, trailing newline, depth > 64.
    for bad in [
        r#"{"type":"req","id":1,"method":"hello","params":[1,2,3]}"#,
        r#"{"type":"req","id":0,"method":"hello","params":{}}"#,
        r#"{"type":"req","id":1,"method":"hello","params":{},"smuggled":true}"#,
        r#"{"type":"res","id":1,"ok":true,"error":{"code":"INTERNAL_ERROR","message":"bad"}}"#,
        r#"{"type":"res","id":1,"ok":false,"result":{}}"#,
        r#"{"type":"res","id":1,"ok":true,"result":"not_an_object"}"#,
        r#"{"type":"notify","method":"event.emit","id":1,"params":{}}"#,
        r#"{"type":"ping","ts_ms":1,"extra":true}"#,
        "{\"type\":\"ping\",\"ts_ms\":1}\n",
    ] {
        assert!(
            decode_borrowed_raw_payload(bad.as_bytes()).is_err(),
            "expected rejection for raw envelope: {bad}"
        );
    }

    let mut deep = String::new();
    deep.push_str(r#"{"type":"req","id":1,"method":"hello","params":"#);
    for _ in 0..MAX_JSON_DEPTH {
        deep.push_str(r#"{"a":"#);
    }
    deep.push('1');
    for _ in 0..MAX_JSON_DEPTH {
        deep.push('}');
    }
    deep.push('}');
    match decode_borrowed_raw_payload(deep.as_bytes()) {
        Err(CtlError::JsonDepthExceeded { max_depth: 64 }) => {}
        other => return Err(format!("expected JsonDepthExceeded, got {other:?}").into()),
    }

    Ok(())
}

#[test]
fn codec_bit30_cbor_fail_closed_and_bit31_inband_dispatch() -> TestResult {
    // Bit 30 (CBOR reserved) MUST fail closed with INVALID_FRAME across all entry points.
    let cbor_ctrl_word = CBOR_RESERVED_BIT | 5u32;
    let cbor_both_word = INBAND_FRAME_BIT | CBOR_RESERVED_BIT | 8u32;

    for word in [cbor_ctrl_word, cbor_both_word] {
        let mut bad_frame = word.to_be_bytes().to_vec();
        bad_frame.extend_from_slice(&[0u8; 8]);

        assert_eq!(
            validate_frame_len(word, MAX_FRAME_BYTES)
                .err()
                .map(|e| e.error_code()),
            Some(ErrorCode::InvalidFrame)
        );
        assert_eq!(
            decode_frame(&bad_frame, MAX_FRAME_BYTES)
                .err()
                .map(|e| e.error_code()),
            Some(ErrorCode::InvalidFrame)
        );
        assert_eq!(
            decode_raw_frame(&bad_frame, MAX_FRAME_BYTES)
                .err()
                .map(|e| e.error_code()),
            Some(ErrorCode::InvalidFrame)
        );
        assert_eq!(
            decode_wire_frame(&bad_frame, MAX_FRAME_BYTES)
                .err()
                .map(|e| e.error_code()),
            Some(ErrorCode::InvalidFrame)
        );
        assert_eq!(
            decode_raw_wire_frame(&bad_frame, MAX_FRAME_BYTES)
                .err()
                .map(|e| e.error_code()),
            Some(ErrorCode::InvalidFrame)
        );

        // Incremental FrameDecoder rejects bit 30 on header arrival and poisons immediately.
        let mut dec = FrameDecoder::new(MAX_FRAME_BYTES);
        let push_err = dec.push(&word.to_be_bytes());
        assert_eq!(
            push_err.err().map(|e| e.error_code()),
            Some(ErrorCode::InvalidFrame)
        );
        let valid = encode_frame(&Envelope::Ping { ts_ms: 1 }, MAX_FRAME_BYTES)?;
        assert!(dec.push(&valid).is_err(), "poisoned decoder must stay poisoned");
    }

    // Interleaved JSON control + bit 31 inband binary frames through WireFrame, RawWireFrame, and FrameDecoder.
    let ctrl_env = Envelope::Ping { ts_ms: 77 };
    let inband = InbandFrame {
        stream_id: 42,
        payload: vec![0xDE, 0xAD, 0xBE, 0xEF, 0x01],
    };

    let f_ctrl = encode_wire_frame(&WireFrame::Control(ctrl_env.clone()), MAX_FRAME_BYTES)?;
    let f_inband = encode_wire_frame(&WireFrame::Inband(inband.clone()), MAX_FRAME_BYTES)?;
    assert_eq!(f_inband, encode_inband_frame(42, &inband.payload, MAX_FRAME_BYTES)?);

    // Multiplexed sync reader/writer round-trip.
    let mut stream_buf = Cursor::new(Vec::new());
    write_wire_frame(&mut stream_buf, &WireFrame::Control(ctrl_env.clone()), MAX_FRAME_BYTES)?;
    write_wire_frame(&mut stream_buf, &WireFrame::Inband(inband.clone()), MAX_FRAME_BYTES)?;
    stream_buf.set_position(0);
    assert_eq!(
        read_wire_frame(&mut stream_buf, MAX_FRAME_BYTES)?,
        WireFrame::Control(ctrl_env.clone())
    );
    assert_eq!(
        read_wire_frame(&mut stream_buf, MAX_FRAME_BYTES)?,
        WireFrame::Inband(inband.clone())
    );

    // RawWireFrame sync reader round-trip.
    stream_buf.set_position(0);
    match read_raw_wire_frame(&mut stream_buf, MAX_FRAME_BYTES)? {
        RawWireFrame::Control(RawEnvelope::Ping { ts_ms: 77 }) => {}
        other => return Err(format!("expected RawWireFrame::Control(Ping), got {other:?}").into()),
    }
    match read_raw_wire_frame(&mut stream_buf, MAX_FRAME_BYTES)? {
        RawWireFrame::Inband(frame) => assert_eq!(frame, inband),
        other => return Err(format!("expected RawWireFrame::Inband, got {other:?}").into()),
    }

    // Incremental byte-by-byte FrameDecoder multiplexed dispatch.
    let mut combined = Vec::new();
    combined.extend_from_slice(&f_ctrl);
    combined.extend_from_slice(&f_inband);

    let mut dec = FrameDecoder::new(MAX_FRAME_BYTES);
    let mut decoded = Vec::new();
    for &byte in &combined {
        dec.push(&[byte])?;
        while let Some(wf) = dec.next_wire_frame()? {
            decoded.push(wf);
        }
    }
    assert_eq!(
        decoded,
        vec![WireFrame::Control(ctrl_env), WireFrame::Inband(inband.clone())]
    );

    // Incremental RawWireFrame dispatch.
    let mut raw_dec = FrameDecoder::new(MAX_FRAME_BYTES);
    raw_dec.push(&combined)?;
    assert!(matches!(
        raw_dec.next_raw_wire_frame()?,
        Some(RawWireFrame::Control(RawEnvelope::Ping { ts_ms: 77 }))
    ));
    assert!(matches!(
        raw_dec.next_raw_wire_frame()?,
        Some(RawWireFrame::Inband(ref f)) if f == &inband
    ));
    assert!(raw_dec.next_raw_wire_frame()?.is_none());

    // JSON-only next_frame rejects unexpected bit-31 inband frame fail-closed.
    let mut json_only = FrameDecoder::new(MAX_FRAME_BYTES);
    json_only.push(&f_inband)?;
    assert_eq!(
        json_only.next_frame().err().map(|e| e.error_code()),
        Some(ErrorCode::InvalidFrame)
    );

    Ok(())
}

#[test]
fn handshake_features_intersection_and_scm_rights_local_only_gate() -> TestResult {
    // Pure feature intersection on direct local socket includes "scm_rights".
    let server_feats = vec![
        FEATURE_SCM_RIGHTS.into(),
        FEATURE_INBAND_STREAMS.into(),
        FEATURE_RPC_CANCEL.into(),
    ];
    let client_feats = vec![
        FEATURE_RPC_CANCEL.into(),
        FEATURE_SCM_RIGHTS.into(),
        "future_feat".into(),
    ];

    let local_inter = negotiate_features(&client_feats, &[], &server_feats, true)?;
    assert_eq!(
        local_inter,
        vec![FEATURE_SCM_RIGHTS.to_owned(), FEATURE_RPC_CANCEL.to_owned()]
    );

    // Non-local / bridged socket MUST strip "scm_rights" even if both sides advertise it.
    let remote_inter = negotiate_features(&client_feats, &[], &server_feats, false)?;
    assert_eq!(remote_inter, vec![FEATURE_RPC_CANCEL.to_owned()]);
    assert!(!remote_inter.iter().any(|f| f == FEATURE_SCM_RIGHTS));

    // Requiring "scm_rights" over a non-local socket MUST fail closed with UNSUPPORTED_TRANSPORT.
    let req_scm_err = negotiate_features(
        &client_feats,
        &[FEATURE_SCM_RIGHTS.into()],
        &server_feats,
        false,
    );
    assert_eq!(
        req_scm_err.err().map(|e| e.error_code()),
        Some(ErrorCode::UnsupportedTransport)
    );

    // Requiring an unsupported feature fails closed.
    let req_unknown_err = negotiate_features(
        &client_feats,
        &["quantum_cbor".into()],
        &server_feats,
        true,
    );
    assert_eq!(
        req_unknown_err.err().map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );

    // negotiate_hello populates features, distinct ephemeral client_id, and hub_epoch.
    let local_cfg = ServerConfig {
        hub_epoch: 19,
        direct_local_socket: true,
        ..ServerConfig::default()
    };
    let hello = sample_hello(
        vec![FEATURE_SCM_RIGHTS.into(), FEATURE_INBAND_STREAMS.into()],
        vec![FEATURE_INBAND_STREAMS.into()],
    );
    let local_res = negotiate_hello(
        &local_cfg,
        &hello,
        "ses_0123456789abcdef".into(),
        sample_snapshot(),
    )?;
    assert_eq!(local_res.hub_epoch, Some(19));
    assert!(local_res.features.iter().any(|f| f == FEATURE_SCM_RIGHTS));
    assert!(local_res.features.iter().any(|f| f == FEATURE_INBAND_STREAMS));
    let cid = local_res
        .client_id
        .as_deref()
        .ok_or("HelloResult.client_id must be populated")?;
    assert_ne!(cid, "synth-pro");

    // Non-local ServerConfig strips scm_rights in negotiate_hello.
    let remote_cfg = ServerConfig {
        hub_epoch: 19,
        direct_local_socket: false,
        ..ServerConfig::default()
    };
    let remote_res = negotiate_hello(
        &remote_cfg,
        &hello,
        "ses_0123456789abcdef".into(),
        sample_snapshot(),
    )?;
    assert!(!remote_res.features.iter().any(|f| f == FEATURE_SCM_RIGHTS));
    assert_eq!(remote_res.features, vec![FEATURE_INBAND_STREAMS.to_owned()]);

    Ok(())
}

#[test]
fn cold_launchd_post_handshake_reverify_updates_peer_or_fails_closed() -> TestResult {
    // Helper spawning a server thread completing accept_hello over a connected UnixStream pair.
    fn run_handshake_with_reverify(
        reverify: Option<owo_ctl::PeerReverifyFn<UnixStream>>,
        policy: PeerAuthPolicy,
    ) -> Result<CtlClient<UnixStream>, CtlError> {
        let (client_sock, server_sock) =
            UnixStream::pair().map_err(|e| CtlError::io("pair", e))?;
        let server_peer = sample_peer(501, 4242, None);
        let handle = thread::spawn(move || {
            let mut srv = CtlServerSession::new(server_sock, server_peer);
            let cfg = ServerConfig {
                hub_epoch: 5,
                ..ServerConfig::default()
            };
            let _ = srv.accept_hello(&cfg, "ses_0123456789abcdef".into(), sample_snapshot());
        });

        let cold_launchd_peer = sample_peer(0, 1, None);
        let mut client = CtlClient::from_stream(client_sock, cold_launchd_peer);
        if let Some(hook) = reverify {
            client = client.with_peer_reverify(policy, hook);
        }
        let hello = sample_hello(
            vec![FEATURE_SCM_RIGHTS.into(), FEATURE_RPC_CANCEL.into()],
            vec![],
        );
        let res = client.handshake(&hello);
        let _ = handle.join();
        res.map(|_| client)
    }

    // 1. Cold launchd transitions to warm user-UID daemon with valid code signing -> succeeds & updates peer.
    fn reverify_warm_signed(
        _stream: &UnixStream,
        policy: &PeerAuthPolicy,
    ) -> Result<VerifiedPeer, CtlError> {
        if !policy.verify_code_signing {
            return Err(CtlError::PeerAuth("expected verify_code_signing=true".into()));
        }
        Ok(sample_peer(
            501,
            8888,
            Some(PeerCodeSigningIdentity {
                signing_identifier: Some("dev.owo.owod".into()),
                team_identifier: Some("TEAMOWO123".into()),
                is_adhoc: false,
                is_valid: true,
            }),
        ))
    }

    let strict_policy = PeerAuthPolicy {
        verify_code_signing: true,
        required_team_id: Some("TEAMOWO123".into()),
        ..PeerAuthPolicy::default()
    };
    let verified_client = run_handshake_with_reverify(Some(reverify_warm_signed), strict_policy.clone())?;
    assert!(verified_client.is_handshaken());
    assert_eq!(verified_client.peer().pid, 8888);
    assert_eq!(verified_client.peer().euid, 501);
    assert!(verified_client.peer().code_signing.is_some());
    assert_eq!(verified_client.hub_epoch(), Some(5));
    assert!(verified_client.has_feature(FEATURE_SCM_RIGHTS));

    // 2. Re-verification failing code signing MUST fail closed.
    fn reverify_bad_signing(
        _stream: &UnixStream,
        _policy: &PeerAuthPolicy,
    ) -> Result<VerifiedPeer, CtlError> {
        Err(CtlError::PeerAuth(
            "rejected ad-hoc peer against Developer ID build".into(),
        ))
    }
    let bad_sig = run_handshake_with_reverify(Some(reverify_bad_signing), strict_policy.clone());
    assert_eq!(
        bad_sig.err().map(|e| e.error_code()),
        Some(ErrorCode::Unauthorized)
    );

    // 3. Re-verification still reporting PID 1 (cold launchd) after hello MUST fail closed.
    fn reverify_still_pid1(
        _stream: &UnixStream,
        _policy: &PeerAuthPolicy,
    ) -> Result<VerifiedPeer, CtlError> {
        Ok(sample_peer(0, 1, None))
    }
    let still_pid1 = run_handshake_with_reverify(Some(reverify_still_pid1), strict_policy.clone());
    assert_eq!(
        still_pid1.err().map(|e| e.error_code()),
        Some(ErrorCode::Unauthorized)
    );

    // 4. Cold launchd peer without a re-verifier hook MUST fail closed (never silently skipped).
    let no_hook = run_handshake_with_reverify(None, strict_policy);
    assert_eq!(
        no_hook.err().map(|e| e.error_code()),
        Some(ErrorCode::Unauthorized)
    );

    Ok(())
}

#[test]
fn hub_epoch_monotonic_seq_stamping_and_idempotent_rpc_cancel() -> TestResult {
    let (client_sock, server_sock) = UnixStream::pair()?;
    let shared_seq = Arc::new(AtomicU64::new(1));

    let server_seq = Arc::clone(&shared_seq);
    let server_thread = thread::spawn(move || -> Result<(), String> {
        let mut srv = CtlServerSession::new(server_sock, sample_peer(501, 1001, None))
            .with_shared_seq(server_seq);
        let cfg = ServerConfig {
            hub_epoch: 42,
            direct_local_socket: true,
            ..ServerConfig::default()
        };
        let _hello = srv
            .accept_hello(&cfg, "ses_0123456789abcdef".into(), sample_snapshot())
            .map_err(|e| e.to_string())?;

        // 1. Stamp two notifications with monotonic seq & hub_epoch.
        let mut ev1 = Map::new();
        ev1.insert("topic".into(), json!("synth-pro.ready"));
        ev1.insert("source_service".into(), json!("synth-pro"));
        ev1.insert("payload".into(), json!({}));
        let s1 = srv
            .send_stamped_notify("event.emit", Some(1_000), ev1)
            .map_err(|e| e.to_string())?;
        assert_eq!(s1, 1);

        let mut ev2 = Map::new();
        ev2.insert("topic".into(), json!("synth-pro.updated"));
        ev2.insert("source_service".into(), json!("synth-pro"));
        ev2.insert("payload".into(), json!({}));
        let s2 = srv
            .send_stamped_notify("event.emit", Some(1_001), ev2)
            .map_err(|e| e.to_string())?;
        assert_eq!(s2, 2);

        // 2. Receive a long-running request, then duplicate rpc.cancel notify & req, plus unknown cancel.
        let req = srv.recv_envelope().map_err(|e| e.to_string())?;
        let req_id = match req {
            Envelope::Req { id, .. } => id,
            other => return Err(format!("expected Req, got {other:?}")),
        };
        srv.track_incoming_request(req_id)
            .map_err(|e| e.to_string())?;
        // Duplicate in-flight req.id MUST fail closed with INVALID_FRAME.
        if srv
            .track_incoming_request(req_id)
            .err()
            .map(|e| e.error_code())
            != Some(ErrorCode::InvalidFrame)
        {
            return Err("duplicate in-flight req.id must return INVALID_FRAME".into());
        }
        // Even client request ID MUST fail closed with INVALID_FRAME.
        if srv
            .track_incoming_request(2)
            .err()
            .map(|e| e.error_code())
            != Some(ErrorCode::InvalidFrame)
        {
            return Err("even client req.id must return INVALID_FRAME".into());
        }

        // First rpc.cancel notify arrives -> emits single terminal CANCELLED res.
        let cancel_env = srv.recv_envelope().map_err(|e| e.to_string())?;
        let cancel_params: RpcCancelParams = match cancel_env {
            Envelope::Notify { method, params, .. } if method == "rpc.cancel" => {
                serde_json::from_value(Value::Object(params)).map_err(|e| e.to_string())?
            }
            other => return Err(format!("expected rpc.cancel notify, got {other:?}")),
        };
        let first_cancel = srv
            .cancel_and_respond(cancel_params.target_id, cancel_params.reason.as_deref())
            .map_err(|e| e.to_string())?;
        assert!(first_cancel.cancelled);
        assert!(!first_cancel.already_completed);

        // Late worker finish MUST NOT emit a second terminal response!
        let emitted_late = srv
            .finish_request_ok(req_id, Map::new())
            .map_err(|e| e.to_string())?;
        assert!(!emitted_late);

        // Duplicate rpc.cancel request arrives -> idempotent ok, already_completed = true, no second CANCELLED.
        let dup_req = srv.recv_envelope().map_err(|e| e.to_string())?;
        let (dup_id, dup_params): (u64, RpcCancelParams) = match dup_req {
            Envelope::Req { id, method, params } if method == "rpc.cancel" => (
                id,
                serde_json::from_value(Value::Object(params)).map_err(|e| e.to_string())?,
            ),
            other => return Err(format!("expected rpc.cancel req, got {other:?}")),
        };
        let dup_res = srv
            .cancel_and_respond(dup_params.target_id, dup_params.reason.as_deref())
            .map_err(|e| e.to_string())?;
        assert!(!dup_res.cancelled);
        assert!(dup_res.already_completed);
        let Value::Object(dup_map) = serde_json::to_value(&dup_res).map_err(|e| e.to_string())?
        else {
            return Err("serialize RpcCancelResult failed".into());
        };
        srv.send_response_ok(dup_id, dup_map)
            .map_err(|e| e.to_string())?;

        // Unknown target_id cancel -> idempotent ok, cancelled = false, already_completed = false.
        let unk_req = srv.recv_envelope().map_err(|e| e.to_string())?;
        let (unk_id, unk_params): (u64, RpcCancelParams) = match unk_req {
            Envelope::Req { id, method, params } if method == "rpc.cancel" => (
                id,
                serde_json::from_value(Value::Object(params)).map_err(|e| e.to_string())?,
            ),
            other => return Err(format!("expected unknown rpc.cancel req, got {other:?}")),
        };
        let unk_res = srv
            .cancel_and_respond(unk_params.target_id, unk_params.reason.as_deref())
            .map_err(|e| e.to_string())?;
        assert!(!unk_res.cancelled);
        assert!(!unk_res.already_completed);
        let Value::Object(unk_map) = serde_json::to_value(&unk_res).map_err(|e| e.to_string())?
        else {
            return Err("serialize unknown RpcCancelResult failed".into());
        };
        srv.send_response_ok(unk_id, unk_map)
            .map_err(|e| e.to_string())?;

        Ok(())
    });

    let mut client = CtlClient::from_stream(client_sock, sample_peer(501, 1002, None));
    let hello_res = client.handshake(&sample_hello(
        vec![FEATURE_SCM_RIGHTS.into(), FEATURE_RPC_CANCEL.into()],
        vec![FEATURE_RPC_CANCEL.into()],
    ))?;
    assert_eq!(hello_res.hub_epoch, Some(42));
    assert_eq!(client.hub_epoch(), Some(42));
    assert!(client.is_self_echo(hello_res.client_id.as_deref()));
    assert!(!client.is_self_echo(Some("cli_other_window")));

    // Receive the two stamped notifications and verify hub_epoch + monotonic seq.
    for expected_seq in [1u64, 2u64] {
        match client.recv_envelope()? {
            Envelope::Notify {
                method,
                seq,
                params,
                ..
            } => {
                assert_eq!(method, "event.emit");
                assert_eq!(seq, Some(expected_seq));
                assert_eq!(params.get("hub_epoch"), Some(&json!(42)));
                assert_eq!(params.get("seq"), Some(&json!(expected_seq)));
                assert!(client.observe_notify_seq(42, expected_seq));
            }
            other => return Err(format!("expected Notify, got {other:?}").into()),
        }
    }
    // Epoch mismatch triggers resync_required (returns false).
    assert!(!client.observe_notify_seq(43, 1));

    // Send a request and cancel it via rpc.cancel notify.
    let target_id = client.send_request("service.call", Map::new())?;
    client.send_rpc_cancel(target_id, Some("user aborted"))?;

    // Expect single terminal CANCELLED error response for target_id.
    match client.recv_envelope()? {
        Envelope::ResErr { id, error } => {
            assert_eq!(id, target_id);
            assert_eq!(error.code, ErrorCode::Cancelled);
        }
        other => return Err(format!("expected ResErr(Cancelled), got {other:?}").into()),
    }

    // Duplicate cancel via call_rpc_cancel succeeds idempotently with already_completed = true.
    let dup_res: RpcCancelResult = client.call_rpc_cancel(&RpcCancelParams {
        target_id,
        reason: Some("duplicate".into()),
        extra: Map::new(),
    })?;
    assert!(!dup_res.cancelled);
    assert!(dup_res.already_completed);

    // Unknown cancel succeeds idempotently with cancelled = false, already_completed = false.
    let unk_res: RpcCancelResult = client.call_rpc_cancel(&RpcCancelParams {
        target_id: 999,
        reason: None,
        extra: Map::new(),
    })?;
    assert!(!unk_res.cancelled);
    assert!(!unk_res.already_completed);

    server_thread
        .join()
        .map_err(|_| "server thread panicked")??;
    Ok(())
}

#[test]
fn red_team_invariants_all_nine_enforced() -> TestResult {
    // --- Invariant #1: Cycle & deadline guard ---
    let next_stack = validate_call_stack(&["mux".into(), "macros".into()], "buddy")?;
    assert_eq!(next_stack, vec!["mux", "macros", "buddy"]);

    // Direct & transitive cycles -> CYCLE_DETECTED (excluded from circuit breaker).
    let cycle_err = validate_call_stack(&["mux".into(), "buddy".into()], "mux")
        .err()
        .ok_or("expected cycle error")?;
    assert_eq!(cycle_err.error_code(), ErrorCode::CycleDetected);
    assert!(!is_circuit_breaker_fault(&cycle_err));
    assert!(is_circuit_breaker_fault(&CtlError::Timeout("slow".into())));

    // Duplicate already inside call_stack -> CYCLE_DETECTED.
    assert_eq!(
        validate_call_stack(&["a".into(), "b".into(), "a".into()], "c")
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::CycleDetected)
    );

    // Max depth 8 enforced.
    let eight: Vec<String> = (0..MAX_CALL_STACK_DEPTH).map(|i| format!("svc-{i}")).collect();
    assert_eq!(
        validate_call_stack(&eight, "svc-overflow")
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::CycleDetected)
    );

    // Deadline expiration & nested timeout clamping.
    let (eff_timeout, clamped_dl) = enforce_call_deadline(Some(10_500), 5_000, 10_000)?;
    assert_eq!(eff_timeout, 500);
    assert_eq!(clamped_dl, 10_500);

    let (eff2, dl2) = enforce_call_deadline(Some(20_000), 1_000, 10_000)?;
    assert_eq!(eff2, 1_000);
    assert_eq!(dl2, 11_000);

    assert_eq!(
        enforce_call_deadline(Some(10_000), 1_000, 10_000)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::Timeout)
    );
    assert_eq!(
        enforce_call_deadline(Some(0), 1_000, 10_000)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );

    // ServiceCallParams strict validation (denies unknown fields, enforces call_stack & target_host).
    let call = ServiceCallParams {
        service_id: "synth-pro".into(),
        action: "set_voice".into(),
        arguments: Map::new(),
        timeout_ms: Some(2_000),
        call_stack: vec!["mux".into()],
        deadline_unix_ms: Some(50_000),
        idempotency_key: Some("idem_0123456789".into()),
        target_host: Some("local".into()),
        approval_token: None,
    };
    call.validate()?;
    let mut cyclic_call = call.clone();
    cyclic_call.call_stack.push("synth-pro".into());
    assert_eq!(
        cyclic_call.validate().err().map(|e| e.error_code()),
        Some(ErrorCode::CycleDetected)
    );
    let mut wildcard_host_call = call;
    wildcard_host_call.target_host = Some("all".into());
    assert_eq!(
        wildcard_host_call.validate().err().map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );

    // --- Invariant #2 & #7: SCM_RIGHTS stream quota & transport negotiation ---
    fn handshaken_session(direct_local_socket: bool) -> Result<CtlServerSession<UnixStream>, CtlError> {
        let (c_sock, s_sock) = UnixStream::pair().map_err(|e| CtlError::io("pair", e))?;
        let cli_handle = thread::spawn(move || {
            let mut cli = CtlClient::from_stream(c_sock, sample_peer(501, 2000, None));
            let _ = cli.handshake(&sample_hello(
                vec![FEATURE_SCM_RIGHTS.into(), FEATURE_INBAND_STREAMS.into()],
                vec![],
            ));
        });
        let mut srv = CtlServerSession::new(s_sock, sample_peer(501, 2001, None));
        let cfg = ServerConfig {
            hub_epoch: 9,
            direct_local_socket,
            local_host_id: Some("macbook".into()),
            ..ServerConfig::default()
        };
        let _ = srv.accept_hello(&cfg, "ses_0123456789abcdef".into(), sample_snapshot())?;
        let _ = cli_handle.join();
        Ok(srv)
    }

    let mut local_srv = handshaken_session(true)?;
    // Verify session-level validate_service_call & validate_incoming_notify enforcement.
    let (next_call_stack, clamped_ms, clamped_end) = local_srv.validate_service_call(
        &ServiceCallParams {
            service_id: "buddy".into(),
            action: "react".into(),
            arguments: Map::new(),
            timeout_ms: Some(5_000),
            call_stack: vec!["mux".into()],
            deadline_unix_ms: Some(12_000),
            idempotency_key: None,
            target_host: Some("local".into()),
            approval_token: None,
        },
        10_000,
    )?;
    assert_eq!(next_call_stack, vec!["mux", "buddy"]);
    assert_eq!(clamped_ms, 2_000);
    assert_eq!(clamped_end, 12_000);

    // Cross-owner state.publish from role=product ("synth-pro") targeting "buddy" fails with FORBIDDEN.
    let mut bad_pub = Map::new();
    bad_pub.insert("service_id".into(), json!("buddy"));
    assert_eq!(
        local_srv
            .validate_incoming_notify("state.publish", &bad_pub)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::Forbidden)
    );
    // Peering loop (hop_count == 2) fails closed with CYCLE_DETECTED on incoming notify.
    let mut loop_ev = Map::new();
    loop_ev.insert("origin_host".into(), json!("mac-studio"));
    loop_ev.insert("hop_count".into(), json!(2));
    assert_eq!(
        local_srv
            .validate_incoming_notify("event.emit", &loop_ev)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::CycleDetected)
    );

    let fd_req = StreamOpenParams {
        service_id: "owo-ptyd".into(),
        purpose: "pty.vt100".into(),
        transports: vec![StreamTransport::Fd, StreamTransport::Inband],
        fd_kind: Some(StreamFdKind::Socket),
        max_bytes: None,
        host_id: None,
        extra: Map::new(),
    };
    for _ in 0..MAX_OPEN_STREAMS_PER_PEER {
        assert_eq!(local_srv.negotiate_stream_open(&fd_req)?, StreamTransport::Fd);
    }
    assert_eq!(
        local_srv
            .negotiate_stream_open(&fd_req)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::TooManyInflight)
    );
    local_srv.release_stream();
    assert_eq!(local_srv.negotiate_stream_open(&fd_req)?, StreamTransport::Fd);

    // Without scm_rights (non-local socket), fd+inband falls back to inband; fd-only fails closed.
    let mut remote_srv = handshaken_session(false)?;
    assert!(!remote_srv.has_feature(FEATURE_SCM_RIGHTS));
    assert_eq!(
        remote_srv.negotiate_stream_open(&fd_req)?,
        StreamTransport::Inband
    );
    let fd_only = StreamOpenParams {
        transports: vec![StreamTransport::Fd],
        ..fd_req
    };
    assert_eq!(
        remote_srv
            .negotiate_stream_open(&fd_only)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::UnsupportedTransport)
    );

    // --- Invariant #3: Canonical no-op config.set ---
    assert!(is_canonical_noop_config_value(
        &json!({"a": 1, "b": {"x": true, "y": [1, 2]}}),
        &json!({"b": {"y": [1, 2], "x": true}, "a": 1}),
    ));
    assert!(!is_canonical_noop_config_value(
        &json!({"a": 1}),
        &json!({"a": 2}),
    ));

    // --- Invariant #4: AsyncOp non-terminal removed => WORKER_CRASHED ---
    let crashed_delta = StateDeltaParams {
        service_id: "owo-print".into(),
        key: "op.job_1234".into(),
        removed: true,
        summary_state: None,
        payload: None,
        updated_at_unix_ms: 1_765_000_000_000,
        host_id: None,
        hub_epoch: Some(1),
        seq: Some(10),
        origin_client_id: None,
        origin_host: None,
        hop_count: None,
    };
    assert!(is_async_op_worker_crashed(&crashed_delta, false));
    assert!(!is_async_op_worker_crashed(&crashed_delta, true));

    // --- Invariant #5: Forward-tolerant notifications vs strict target requests ---
    let future_ev: EventEmitParams = serde_json::from_value(json!({
        "topic": "synth-pro.ready",
        "source_service": "synth-pro",
        "payload": {},
        "origin_host": "mac-studio",
        "hop_count": 1,
        "future_v21_field": "tolerated"
    }))?;
    future_ev.validate()?;
    let future_cfg: ConfigChangedParams = serde_json::from_value(json!({
        "file": "owo.toml",
        "generation": 2,
        "blake3": "a".repeat(64),
        "changed_keys": ["display.mode"],
        "origin_client_id": "cli_abc",
        "origin_host": "local",
        "hop_count": 0,
        "future_v21_field": 123
    }))?;
    future_cfg.validate()?;
    assert!(serde_json::from_value::<ServiceCallParams>(json!({
        "service_id": "synth-pro",
        "action": "ping",
        "smuggled_field": true
    }))
    .is_err());

    // --- Invariant #6: Peering loop guard (origin_host, hop_count <= 1) & hyphenated topics ---
    assert_eq!(MAX_NOTIFICATION_HOP_COUNT, 1);
    assert_eq!(validate_peering_notification(Some("mac-studio"), Some(0), Some("macbook"))?, 0);
    assert_eq!(validate_peering_notification(Some("mac-studio"), Some(1), Some("macbook"))?, 1);
    assert_eq!(
        validate_peering_notification(Some("mac-studio"), Some(2), Some("macbook"))
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::CycleDetected)
    );
    assert_eq!(
        validate_peering_notification(Some("macbook"), Some(1), Some("macbook"))
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::CycleDetected)
    );
    assert_eq!(
        validate_peering_notification(Some("all"), Some(0), Some("macbook"))
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );
    assert_eq!(
        validate_peering_notification(Some("Bad_Host"), Some(0), Some("macbook"))
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );

    // Wave 2 #17 note: hyphenated service_id event & job progress topics.
    assert!(is_valid_event_topic("synth-pro.state.changed"));
    assert!(is_valid_event_topic("owo-print.job.progress"));
    assert!(is_valid_topic_pattern("synth-pro.*"));
    assert!(is_valid_job_progress_topic("owo-print.job.progress"));
    assert!(is_valid_method_name("owo-print.job.progress"));
    assert!(event_topic_matches_service("synth-pro.state.changed", "synth-pro"));
    assert!(!is_valid_job_progress_topic("0svc.job.progress"));
    assert!(!is_valid_job_progress_topic("bad_svc.job.progress"));
    assert!(!is_valid_event_topic("1num.topic"));
    assert!(!is_valid_event_topic("synth.bad-seg"));

    // --- Invariant #8: Secret key plaintext rejection ---
    assert_eq!(
        validate_secret_config_write(true, &json!("raw-plaintext-credential"))
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::SecretRejected)
    );
    validate_secret_config_write(true, &json!("keychain:owo.auth.gh"))?;
    validate_secret_config_write(true, &json!({"keychain_ref": "owo.auth.gh"}))?;
    validate_secret_config_write(true, &Value::Null)?;
    validate_secret_config_write(false, &json!("ordinary-value"))?;

    // --- Invariant #9: Namespace reservation, product write scope, and quotas ---
    let team_sig = PeerCodeSigningIdentity {
        signing_identifier: Some("dev.owo.ptyd".into()),
        team_identifier: Some("TEAMOWO123".into()),
        is_adhoc: false,
        is_valid: true,
    };
    let adhoc_sig = PeerCodeSigningIdentity {
        signing_identifier: Some("dev.thirdparty.foo".into()),
        team_identifier: None,
        is_adhoc: true,
        is_valid: true,
    };
    validate_service_namespace_registration("owo-ptyd", Some(&team_sig), Some("TEAMOWO123"), true)?;
    validate_service_namespace_registration("synth-pro", Some(&adhoc_sig), Some("TEAMOWO123"), true)?;
    assert_eq!(
        validate_service_namespace_registration("owo-ptyd", Some(&adhoc_sig), Some("TEAMOWO123"), true)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::Forbidden)
    );
    assert_eq!(
        validate_service_namespace_registration("owo-ptyd", None, Some("TEAMOWO123"), true)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::Forbidden)
    );

    // Product write scope: own namespace allowed; cross-owner, mcp-policy, display.* denied with FORBIDDEN.
    validate_product_write_scope(PeerRole::Product, Some("synth-pro"), Some("synth-pro"), Some("synth-pro.gain"))?;
    assert_eq!(
        validate_product_write_scope(PeerRole::Product, Some("synth-pro"), Some("buddy"), None)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::Forbidden)
    );
    assert_eq!(
        validate_product_write_scope(PeerRole::Product, Some("synth-pro"), Some("synth-pro"), Some("display.mode"))
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::Forbidden)
    );
    assert_eq!(
        validate_product_write_scope(PeerRole::Product, Some("synth-pro"), Some("synth-pro"), Some("mcp-policy.allow"))
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::Forbidden)
    );
    // Client role (human UI/CLI) can update display.* keys.
    validate_product_write_scope(PeerRole::Client, None, None, Some("display.mode"))?;

    // Quotas: <= 4 connections & <= 256 keys per service.
    validate_service_quotas(MAX_CONNS_PER_SERVICE, MAX_STATE_KEYS_PER_SERVICE)?;
    assert_eq!(
        validate_service_quotas(MAX_CONNS_PER_SERVICE + 1, 1)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::TooManyInflight)
    );
    assert_eq!(
        validate_service_quotas(1, MAX_STATE_KEYS_PER_SERVICE + 1)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::TooManyInflight)
    );

    // Verify ErrorObject accepts RpcCancelParams with `id` alias (v2-master.md §0a.4).
    let alias_cancel: RpcCancelParams = serde_json::from_value(json!({
        "id": 17,
        "reason": "timeout"
    }))?;
    assert_eq!(alias_cancel.target_id, 17);
    alias_cancel.validate()?;

    // Verify CtlUnixListener + CtlClient::connect_with_policy real AF_UNIX handshake smoke test.
    let tmp = owo_ctl::darwin_user_temp_dir().ok_or("missing darwin user temp dir")?;
    let sock_dir = tmp.join(format!("owo-v2-18-{}", std::process::id()));
    let sock_path = sock_dir.join("owod.sock");
    let listener = CtlUnixListener::bind(&sock_path)?;
    let srv_handle = thread::spawn(move || -> Result<(), String> {
        let (stream, peer) = listener.accept_verified().map_err(|e| e.to_string())?;
        let mut srv = CtlServerSession::new(stream, peer);
        let cfg = ServerConfig {
            hub_epoch: 3,
            direct_local_socket: true,
            ..ServerConfig::default()
        };
        let _ = srv
            .accept_hello(&cfg, "ses_fedcba9876543210".into(), sample_snapshot())
            .map_err(|e| e.to_string())?;
        Ok(())
    });
    let mut cli = CtlClient::connect_with_policy(
        &sock_path,
        Duration::from_secs(2),
        &PeerAuthPolicy::default(),
    )?;
    let res = cli.handshake(&sample_hello(vec![FEATURE_SCM_RIGHTS.into()], vec![]))?;
    assert!(cli.has_feature(FEATURE_SCM_RIGHTS));
    assert_eq!(res.hub_epoch, Some(3));
    srv_handle.join().map_err(|_| "uds thread panicked")??;
    let _ = std::fs::remove_dir_all(&sock_dir);

    let _ = ErrorObject::new(ErrorCode::Cancelled, "cancelled");
    Ok(())
}
