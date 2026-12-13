//! TDD integration and conformance suite for `owo-ctl` v2 wire codec (`&RawValue` / `Box<RawValue>`,
//! MSB `bit 31` inband dispatch, fail-closed `bit 30` CBOR reservation), session handshake
//! (`features[]` intersection, `"scm_rights"` local-only gate, cold `launchd` post-handshake
//! `LOCAL_PEERTOKEN` + `verify_code_signing` re-verification), `hub_epoch`/`seq` stamping,
//! idempotent `rpc.cancel`, and all 9 Red-Team Invariants (Refs #18).

use std::borrow::Cow;
use std::io::Cursor;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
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
    EventLaggedParams, FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS,
    FEATURE_STREAM_CREDIT, FrameDecoder, HelloParams, HelloSnapshot, InflightTracker,
    MAX_CALL_STACK_DEPTH, MAX_CONNS_PER_SERVICE, MAX_CREDIT_WINDOW_BYTES, MAX_FRAME_BYTES,
    MAX_INFLIGHT_REQUESTS, MAX_JSON_DEPTH, MAX_NOTIFICATION_HOP_COUNT, MAX_STATE_KEYS_PER_SERVICE,
    METHOD_STREAM_CLOSE, METHOD_STREAM_CREDIT, PROTOCOL_NAME, PROTOCOL_VERSION, PeerAuthPolicy,
    PeerCodeSigningIdentity, PeerReverifyFn, PeerRole, RawEnvelope, RawWireFrame, RpcCancelParams,
    RpcCancelResult, ServerConfig, ServiceCallParams, StateDeltaParams, StreamCloseParams,
    StreamCreditParams, StreamOpenParams, ThemePreset, VerifiedPeer, WireFrame, decode_borrowed_raw_payload, decode_frame,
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

struct TempSockDir {
    path: PathBuf,
}

impl TempSockDir {
    fn create(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let base = owo_ctl::darwin_user_temp_dir()
            .or_else(|| std::env::var_os("TMPDIR").map(PathBuf::from))
            .ok_or("no private temp dir available")?;
        let path = base.join(format!("owo-v2-18-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempSockDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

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
        theme_preset: Some(ThemePreset::OwoBrass),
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
            assert!(
                matches!(method, Cow::Borrowed("service.call")),
                "unescaped method must borrow without heap allocation"
            );
            assert_eq!(params.get(), r#"{"z_last":2,"a_first":{"nested":[1,2,3]}}"#);
        }
        other => return Err(format!("expected BorrowedRawEnvelope::Req, got {other:?}").into()),
    }

    // Explicit null seq/ts_ms on Notify matches Envelope::deserialize behavior.
    let null_opt_notify =
        br#"{"type":"notify","method":"event.emit","seq":null,"ts_ms":null,"params":{"a":1}}"#;
    match decode_borrowed_raw_payload(null_opt_notify)? {
        BorrowedRawEnvelope::Notify {
            method,
            seq: None,
            ts_ms: None,
            params,
        } => {
            assert_eq!(method.as_ref(), "event.emit");
            assert_eq!(params.get(), r#"{"a":1}"#);
        }
        other => return Err(format!("expected Notify with None seq/ts_ms, got {other:?}").into()),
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
        r#"{"type":"ping","ts_ms":null}"#,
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

    // Legacy NDJSON crosstalk starting with `{"js` (0x7B226A73) preserves FRAME_TOO_LARGE in FrameDecoder.
    let mut ndjson_dec = FrameDecoder::new(MAX_FRAME_BYTES);
    assert_eq!(
        ndjson_dec
            .push(br#"{"jsonrpc":"2.0"}"#)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::FrameTooLarge)
    );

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

    // JSON-only next_frame rejects partial bit-31 inband header immediately without waiting for payload.
    let mut json_only = FrameDecoder::new(MAX_FRAME_BYTES);
    json_only.push(&f_inband[..4])?;
    assert_eq!(
        json_only.next_frame().err().map(|e| e.error_code()),
        Some(ErrorCode::InvalidFrame)
    );

    Ok(())
}

#[test]
fn handshake_features_intersection_rogue_server_and_scm_rights_local_only_gate() -> TestResult {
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

    // Requiring an unsupported feature fails closed with UNSUPPORTED_FEATURE.
    let req_unknown_err = negotiate_features(
        &client_feats,
        &["quantum_cbor".into()],
        &server_feats,
        true,
    );
    assert_eq!(
        req_unknown_err.err().map(|e| e.error_code()),
        Some(ErrorCode::UnsupportedFeature)
    );

    // End-to-end negotiate_hello propagates UNSUPPORTED_FEATURE when required_features is unsupported.
    let bad_req_hello = sample_hello(
        vec![FEATURE_INBAND_STREAMS.into()],
        vec!["quantum_cbor".into()],
    );
    let hello_feat_err = negotiate_hello(
        &ServerConfig::default(),
        &bad_req_hello,
        "ses_0123456789abcdef".into(),
        sample_snapshot(),
    );
    assert_eq!(
        hello_feat_err.err().map(|e| e.error_code()),
        Some(ErrorCode::UnsupportedFeature)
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

    // Rogue server tests on CtlClient::handshake:
    // (a) unrequested feature smuggled back, (b) required feature omitted, (c) max_frame_bytes raised.
    let cases = [
        (
            vec!["scm_rights"],
            8_192u32,
            vec!["rpc_cancel"],
            vec![],
            ErrorCode::InvalidFrame,
        ),
        (
            vec![],
            8_192u32,
            vec!["rpc_cancel"],
            vec!["rpc_cancel"],
            ErrorCode::InvalidParams,
        ),
        (
            vec!["rpc_cancel"],
            65_536u32,
            vec!["rpc_cancel"],
            vec![],
            ErrorCode::InvalidFrame,
        ),
    ];
    for (srv_feats, srv_max, cli_feats, cli_req, expected_code) in cases {
        let (c_sock, mut s_sock) = UnixStream::pair()?;
        let srv_feats_owned: Vec<String> = srv_feats.into_iter().map(str::to_owned).collect();
        let h = thread::spawn(move || -> Result<(), String> {
            let req = owo_ctl::read_frame(&mut s_sock, MAX_FRAME_BYTES)
                .map_err(|e| e.to_string())?;
            let id = match req {
                Envelope::Req { id, .. } => id,
                other => return Err(format!("expected hello Req, got {other:?}")),
            };
            let reply = json!({
                "protocol": PROTOCOL_NAME,
                "negotiated_protocol_version": "2.0.0",
                "server_protocol_version": "2.0.0",
                "server_min_protocol_version": "2.0.0",
                "daemon_version": "2.0.0",
                "session_id": "ses_0123456789abcdef",
                "max_frame_bytes": srv_max,
                "ping_interval_ms": 0,
                "idle_timeout_ms": 45000,
                "capabilities": ["registry"],
                "snapshot": { "theme_preset": "owo_brass", "config_rev": 1 },
                "features": srv_feats_owned,
                "hub_epoch": 1
            });
            let Value::Object(map) = reply else {
                return Err("expected object".into());
            };
            owo_ctl::write_frame(&mut s_sock, &Envelope::ResOk { id, result: map }, MAX_FRAME_BYTES)
                .map_err(|e| e.to_string())?;
            Ok(())
        });
        let mut cli = CtlClient::from_stream(c_sock, sample_peer(501, 4242, None));
        let mut req_hello = sample_hello(
            cli_feats.into_iter().map(str::to_owned).collect(),
            cli_req.into_iter().map(str::to_owned).collect(),
        );
        req_hello.max_frame_bytes = 8_192;
        let err = cli.handshake(&req_hello);
        h.join().map_err(|_| "rogue server panicked")??;
        assert_eq!(err.err().map(|e| e.error_code()), Some(expected_code));
        assert!(!cli.is_handshaken());
    }

    // accept_hello rejects even client req.id parity and legacy v1 enforces owo-* Team-ID namespace.
    let (mut c_even, s_even) = UnixStream::pair()?;
    let h_even = thread::spawn(move || -> Result<(), String> {
        let mut srv = CtlServerSession::new(s_even, sample_peer(501, 4000, None));
        let err = srv.accept_hello(
            &ServerConfig::default(),
            "ses_0123456789abcdef".into(),
            sample_snapshot(),
        );
        if err.err().map(|e| e.error_code()) != Some(ErrorCode::InvalidFrame) {
            return Err("expected InvalidFrame for even hello req.id".into());
        }
        Ok(())
    });
    owo_ctl::write_frame(
        &mut c_even,
        &Envelope::Req {
            id: 2,
            method: "hello".into(),
            params: Map::new(),
        },
        MAX_FRAME_BYTES,
    )?;
    h_even.join().map_err(|_| "even hello server panicked")??;

    // Legacy v1 handshake MUST enforce enforce_team_id_for_owo and reject hub_epoch == 0.
    let (mut c_leg, s_leg) = UnixStream::pair()?;
    let h_leg = thread::spawn(move || -> Result<(), String> {
        let mut srv = CtlServerSession::new(s_leg, sample_peer(501, 4001, None));
        let cfg = ServerConfig {
            allow_legacy_v1: true,
            enforce_team_id_for_owo: true,
            required_team_id: Some("TEAMOWO123".into()),
            ..ServerConfig::default()
        };
        let err = srv.accept_hello(&cfg, "ses_0123456789abcdef".into(), sample_snapshot());
        if err.err().map(|e| e.error_code()) != Some(ErrorCode::Forbidden) {
            return Err("expected Forbidden for unsigned legacy v1 owo-* registration".into());
        }
        Ok(())
    });
    let Value::Object(leg_params) = json!({
        "protocol": PROTOCOL_NAME,
        "protocol_version": 1,
        "min_version": 1,
        "role": "product",
        "client": {
            "service_id": "owo-ptyd",
            "version": "1.0.0",
            "pid": 4001,
            "instance_id": "spoof-legacy"
        }
    }) else {
        return Err("expected object".into());
    };
    owo_ctl::write_frame(
        &mut c_leg,
        &Envelope::Req {
            id: 1,
            method: "hello".into(),
            params: leg_params,
        },
        MAX_FRAME_BYTES,
    )?;
    h_leg.join().map_err(|_| "legacy server panicked")??;

    Ok(())
}

#[test]
fn cold_launchd_post_handshake_reverify_updates_peer_or_fails_closed() -> TestResult {
    fn run_handshake_with_reverify(
        reverify: Option<PeerReverifyFn<UnixStream>>,
        policy: PeerAuthPolicy,
    ) -> Result<CtlClient<UnixStream>, Box<dyn std::error::Error>> {
        let (client_sock, server_sock) = UnixStream::pair()?;
        let server_peer = sample_peer(501, 4242, None);
        let handle = thread::spawn(move || -> Result<(), String> {
            let mut srv = CtlServerSession::new(server_sock, server_peer);
            let cfg = ServerConfig {
                hub_epoch: 5,
                ..ServerConfig::default()
            };
            let _ = srv
                .accept_hello(&cfg, "ses_0123456789abcdef".into(), sample_snapshot())
                .map_err(|e| e.to_string())?;
            Ok(())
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
        handle
            .join()
            .map_err(|_| "server handshake thread panicked")??;
        res.map(|_| client).map_err(Into::into)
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
    let verified_client =
        run_handshake_with_reverify(Some(reverify_warm_signed), strict_policy.clone())?;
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
    assert!(bad_sig.is_err());

    // 3. Re-verification returning None code_signing under verify_code_signing=true MUST fail closed.
    fn reverify_missing_signing(
        _stream: &UnixStream,
        _policy: &PeerAuthPolicy,
    ) -> Result<VerifiedPeer, CtlError> {
        Ok(sample_peer(501, 8889, None))
    }
    let missing_sig =
        run_handshake_with_reverify(Some(reverify_missing_signing), strict_policy.clone());
    assert!(missing_sig.is_err());

    // 4. Re-verification still reporting PID 1 (cold launchd) after hello MUST fail closed.
    fn reverify_still_pid1(
        _stream: &UnixStream,
        _policy: &PeerAuthPolicy,
    ) -> Result<VerifiedPeer, CtlError> {
        Ok(sample_peer(0, 1, None))
    }
    let still_pid1 = run_handshake_with_reverify(Some(reverify_still_pid1), strict_policy.clone());
    assert!(still_pid1.is_err());

    // 5. Cold launchd peer without a re-verifier hook MUST fail closed (never silently skipped).
    let no_hook = run_handshake_with_reverify(None, strict_policy);
    assert!(no_hook.is_err());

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

        // 1. Stamp config.changed WITHOUT origin_client_id (hub/disk reload): MUST NOT stamp recipient's client_id!
        let mut cfg_ev = Map::new();
        cfg_ev.insert("file".into(), json!("owo.toml"));
        cfg_ev.insert("generation".into(), json!(2));
        cfg_ev.insert("blake3".into(), json!("a".repeat(64)));
        cfg_ev.insert("changed_keys".into(), json!(["display.mode"]));
        let s1 = srv
            .send_stamped_notify("config.changed", Some(1_000), cfg_ev)
            .map_err(|e| e.to_string())?;
        assert_eq!(s1, 1);

        // 2. Stamp state.delta WITH explicit writer origin_client_id: preserves caller's origin_client_id.
        let mut delta_ev = Map::new();
        delta_ev.insert("service_id".into(), json!("synth-pro"));
        delta_ev.insert("key".into(), json!("status"));
        delta_ev.insert("removed".into(), json!(false));
        delta_ev.insert("updated_at_unix_ms".into(), json!(1_001));
        delta_ev.insert("origin_client_id".into(), json!("cli_writer_99"));
        let s2 = srv
            .send_stamped_notify("state.delta", Some(1_001), delta_ev)
            .map_err(|e| e.to_string())?;
        assert_eq!(s2, 2);

        // 3. Verify MAX_INFLIGHT_REQUESTS quota, finish_request_err, and duplicate/parity guards.
        for i in 0..MAX_INFLIGHT_REQUESTS {
            let synthetic_id = (i as u64) * 2 + 101;
            srv.track_incoming_request(synthetic_id)
                .map_err(|e| e.to_string())?;
        }
        if srv
            .track_incoming_request(999)
            .err()
            .map(|e| e.error_code())
            != Some(ErrorCode::TooManyInflight)
        {
            return Err("exceeding MAX_INFLIGHT_REQUESTS must return TooManyInflight".into());
        }
        // Clear the synthetic slots via send_response_err / cancel (actually complete them cleanly via a fresh test below).
        for i in 0..MAX_INFLIGHT_REQUESTS {
            let synthetic_id = (i as u64) * 2 + 101;
            // Cancel without sending? No, finish_request_err sends on wire, so only test raw/cancel on real IDs below.
            let _ = srv
                .finish_request_err(
                    synthetic_id,
                    ErrorObject::new(ErrorCode::InternalError, "cleanup"),
                )
                .map_err(|e| e.to_string())?;
        }

        // 4. Receive a live request, verify duplicate & even ID fail closed, then cancel idempotently.
        let req = srv.recv_envelope().map_err(|e| e.to_string())?;
        let req_id = match req {
            Envelope::Req { id, .. } => id,
            other => return Err(format!("expected Req, got {other:?}")),
        };
        srv.track_incoming_request(req_id)
            .map_err(|e| e.to_string())?;
        if srv
            .track_incoming_request(req_id)
            .err()
            .map(|e| e.error_code())
            != Some(ErrorCode::InvalidFrame)
        {
            return Err("duplicate in-flight req.id must return INVALID_FRAME".into());
        }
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

        // Duplicate rpc.cancel request -> idempotent ok, already_completed = true.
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

        // 5. RawEnvelope zero-parse roundtrip across CtlClient <-> CtlServerSession.
        match srv.recv_raw_wire_frame().map_err(|e| e.to_string())? {
            RawWireFrame::Control(raw_env) => {
                srv.send_raw_envelope(&raw_env)
                    .map_err(|e| e.to_string())?;
            }
            other => return Err(format!("expected RawWireFrame::Control, got {other:?}")),
        }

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

    // 1. config.changed from hub/disk reload MUST NOT carry recipient's client_id as origin_client_id.
    match client.recv_envelope()? {
        Envelope::Notify {
            method,
            seq,
            params,
            ..
        } => {
            assert_eq!(method, "config.changed");
            assert_eq!(seq, Some(1));
            assert_eq!(params.get("hub_epoch"), Some(&json!(42)));
            assert_eq!(params.get("origin_client_id"), None);
            assert!(!client.is_self_echo(params.get("origin_client_id").and_then(Value::as_str)));
            assert!(client.observe_notify_seq(42, 1));
        }
        other => return Err(format!("expected config.changed Notify, got {other:?}").into()),
    }

    // 2. state.delta preserves explicit originating writer's origin_client_id.
    match client.recv_envelope()? {
        Envelope::Notify {
            method,
            seq,
            params,
            ..
        } => {
            assert_eq!(method, "state.delta");
            assert_eq!(seq, Some(2));
            assert_eq!(params.get("hub_epoch"), Some(&json!(42)));
            assert_eq!(params.get("origin_client_id"), Some(&json!("cli_writer_99")));
            assert!(client.observe_notify_seq(42, 2));
        }
        other => return Err(format!("expected state.delta Notify, got {other:?}").into()),
    }
    // Zero epoch, zero seq, duplicate/stale seq, and epoch mismatch all return false.
    assert!(!client.observe_notify_seq(0, 3));
    assert!(!client.observe_notify_seq(42, 0));
    assert!(!client.observe_notify_seq(42, 2));
    assert!(!client.observe_notify_seq(43, 3));

    // Drain the 32 synthetic finish_request_err responses used to verify MAX_INFLIGHT_REQUESTS.
    for _ in 0..MAX_INFLIGHT_REQUESTS {
        match client.recv_envelope()? {
            Envelope::ResErr { error, .. } => assert_eq!(error.code, ErrorCode::InternalError),
            other => return Err(format!("expected synthetic ResErr, got {other:?}").into()),
        }
    }

    // Send a live request and cancel it via rpc.cancel notify.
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

    // Zero-parse RawEnvelope echo roundtrip through send_raw_envelope / recv_raw_wire_frame.
    let raw_ping = owo_ctl::decode_raw_payload(br#"{"type":"ping","ts_ms":777}"#)?;
    client.send_raw_envelope(&raw_ping)?;
    match client.recv_raw_wire_frame()? {
        RawWireFrame::Control(RawEnvelope::Ping { ts_ms: 777 }) => {}
        other => return Err(format!("expected RawWireFrame::Control(Ping 777), got {other:?}").into()),
    }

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

    let cycle_err = validate_call_stack(&["mux".into(), "buddy".into()], "mux")
        .err()
        .ok_or("expected cycle error")?;
    assert_eq!(cycle_err.error_code(), ErrorCode::CycleDetected);
    assert!(!is_circuit_breaker_fault(&cycle_err));
    assert!(!is_circuit_breaker_fault(&CtlError::InvalidParams("bad".into())));
    assert!(is_circuit_breaker_fault(&CtlError::Timeout("slow".into())));

    assert_eq!(
        validate_call_stack(&["a".into(), "b".into(), "a".into()], "c")
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::CycleDetected)
    );

    let eight: Vec<String> = (0..MAX_CALL_STACK_DEPTH).map(|i| format!("svc-{i}")).collect();
    assert_eq!(
        validate_call_stack(&eight, "svc-overflow")
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::CycleDetected)
    );

    let (eff_timeout, clamped_dl) = enforce_call_deadline(Some(10_500), 5_000, 10_000)?;
    assert_eq!(eff_timeout, 500);
    assert_eq!(clamped_dl, 10_500);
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

    // ServiceCallParams strict validation.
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

    // --- Invariant #2 & #7: SCM_RIGHTS stream quota, remote host_id gating, and Team-ID shm check ---
    fn handshaken_session(
        direct_local_socket: bool,
        enforce_team: bool,
        signing: Option<PeerCodeSigningIdentity>,
    ) -> Result<CtlServerSession<UnixStream>, Box<dyn std::error::Error>> {
        let (c_sock, s_sock) = UnixStream::pair()?;
        let cli_handle = thread::spawn(move || -> Result<(), String> {
            let mut cli = CtlClient::from_stream(c_sock, sample_peer(501, 2000, None));
            let _ = cli
                .handshake(&sample_hello(
                    vec![FEATURE_SCM_RIGHTS.into(), FEATURE_INBAND_STREAMS.into()],
                    vec![],
                ))
                .map_err(|e| e.to_string())?;
            Ok(())
        });
        let mut srv = CtlServerSession::new(s_sock, sample_peer(501, 2001, signing));
        let cfg = ServerConfig {
            hub_epoch: 9,
            direct_local_socket,
            local_host_id: Some("macbook".into()),
            enforce_team_id_for_owo: enforce_team,
            required_team_id: Some("TEAMOWO123".into()),
            ..ServerConfig::default()
        };
        let _ = srv.accept_hello(&cfg, "ses_0123456789abcdef".into(), sample_snapshot())?;
        cli_handle
            .join()
            .map_err(|_| "client handshake thread panicked")??;
        Ok(srv)
    }

    let mut local_srv = handshaken_session(true, false, None)?;
    // Direct self-call ("synth-pro" calling "synth-pro" with empty call_stack) -> CYCLE_DETECTED.
    assert_eq!(
        local_srv
            .validate_service_call(
                &ServiceCallParams {
                    service_id: "synth-pro".into(),
                    action: "loop_self".into(),
                    arguments: Map::new(),
                    timeout_ms: Some(1_000),
                    call_stack: Vec::new(),
                    deadline_unix_ms: Some(15_000),
                    idempotency_key: None,
                    target_host: None,
                    approval_token: None,
                },
                10_000,
            )
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::CycleDetected)
    );

    // Valid call to another service clamps nested timeout to remaining deadline.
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

    // state.publish with missing service_id fails closed with InvalidParams; cross-owner fails with Forbidden.
    assert_eq!(
        local_srv
            .validate_incoming_notify("state.publish", &Map::new())
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );
    let mut bad_pub = Map::new();
    bad_pub.insert("service_id".into(), json!("buddy"));
    assert_eq!(
        local_srv
            .validate_incoming_notify("state.publish", &bad_pub)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::Forbidden)
    );

    // Remote host_id on local socket MUST NOT negotiate SCM_RIGHTS fd; falls back to inband.
    let remote_target_req = StreamOpenParams {
        service_id: "owo-ptyd".into(),
        purpose: "pty.vt100".into(),
        transports: vec![StreamTransport::Fd, StreamTransport::Inband],
        fd_kind: Some(StreamFdKind::Socket),
        max_bytes: None,
        host_id: Some("mac-studio".into()),
        extra: Map::new(),
    };
    assert_eq!(
        local_srv.negotiate_stream_open(&remote_target_req)?,
        StreamTransport::Inband
    );
    local_srv.release_stream();

    // Local socket stream quota enforces <= 32.
    let fd_req = StreamOpenParams {
        host_id: None,
        ..remote_target_req
    };
    for _ in 0..MAX_OPEN_STREAMS_PER_PEER {
        assert_eq!(local_srv.negotiate_stream_open(&fd_req)?, StreamTransport::Fd);
    }
    assert_eq!(
        local_srv
            .negotiate_stream_open(&fd_req)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::ResourceExhausted)
    );
    local_srv.release_stream();
    assert_eq!(local_srv.negotiate_stream_open(&fd_req)?, StreamTransport::Fd);

    // Without scm_rights (non-local socket), fd+inband falls back to inband; fd-only fails closed.
    let mut remote_srv = handshaken_session(false, false, None)?;
    assert!(!remote_srv.has_feature(FEATURE_SCM_RIGHTS));
    assert_eq!(
        remote_srv.negotiate_stream_open(&fd_req)?,
        StreamTransport::Inband
    );
    let fd_only = StreamOpenParams {
        transports: vec![StreamTransport::Fd],
        ..fd_req.clone()
    };
    assert_eq!(
        remote_srv
            .negotiate_stream_open(&fd_only)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::UnsupportedTransport)
    );

    // Team-ID enforced shm gate: unsigned peer falls back from Shm to Inband (or fails closed if Shm-only).
    let mut team_enforced_unsigned = handshaken_session(true, true, None)?;
    let shm_only = StreamOpenParams {
        transports: vec![StreamTransport::Shm],
        fd_kind: Some(StreamFdKind::Shm),
        ..fd_req.clone()
    };
    assert_eq!(
        team_enforced_unsigned
            .negotiate_stream_open(&shm_only)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::UnsupportedTransport)
    );

    // Reserved/future StreamTransport tokens fail closed when no supported fallback exists,
    // and cleanly fall back to Inband when paired with a supported transport.
    for future_transport in [
        StreamTransport::ShmRing,
        StreamTransport::MachPort,
        StreamTransport::Unknown("future_rdma".into()),
    ] {
        let future_only = StreamOpenParams {
            transports: vec![future_transport.clone()],
            fd_kind: None,
            ..fd_req.clone()
        };
        assert_eq!(
            remote_srv
                .negotiate_stream_open(&future_only)
                .err()
                .map(|e| e.error_code()),
            Some(ErrorCode::UnsupportedTransport)
        );
        let future_with_fallback = StreamOpenParams {
            transports: vec![future_transport, StreamTransport::Inband],
            fd_kind: None,
            ..fd_req.clone()
        };
        assert_eq!(
            remote_srv.negotiate_stream_open(&future_with_fallback)?,
            StreamTransport::Inband
        );
        remote_srv.release_stream();
    }

    // --- Invariant #3: Canonical no-op config.set ---
    assert!(is_canonical_noop_config_value(
        &json!({"a": 1, "b": {"x": true, "y": [1, 2]}}),
        &json!({"b": {"y": [1, 2], "x": true}, "a": 1}),
    ));
    assert!(!is_canonical_noop_config_value(&json!({"a": 1}), &json!({"a": 2})));

    // --- Invariant #4: AsyncOp non-terminal removed => WORKER_CRASHED (rejects bare "op.") ---
    let mut crashed_delta = StateDeltaParams {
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
    crashed_delta.key = "op.".into();
    assert!(!is_async_op_worker_crashed(&crashed_delta, false));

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
    let stamped_lag: EventLaggedParams = serde_json::from_value(json!({
        "dropped_count": 5,
        "next_seq": 42,
        "hub_epoch": 9,
        "seq": 41,
        "future_lag_meta": true
    }))?;
    assert_eq!(stamped_lag.hub_epoch, Some(9));
    assert!(serde_json::from_value::<ServiceCallParams>(json!({
        "service_id": "synth-pro",
        "action": "ping",
        "smuggled_field": true
    }))
    .is_err());

    // --- Invariant #6: Peering loop guard & hyphenated topics ---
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
        validate_peering_notification(None, Some(1), Some("macbook"))
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );
    assert_eq!(
        validate_peering_notification(Some("local"), Some(1), Some("macbook"))
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );
    assert_eq!(
        validate_peering_notification(Some("all"), Some(0), Some("macbook"))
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

    // --- Invariant #8: Secret key plaintext, whitespace, and control-byte rejection ---
    for bad_ref in [
        json!("raw-plaintext-credential"),
        json!("keychain:   "),
        json!("keychain:owo\n\0bad"),
        json!({"keychain_ref": "\t"}),
    ] {
        assert_eq!(
            validate_secret_config_write(true, &bad_ref)
                .err()
                .map(|e| e.error_code()),
            Some(ErrorCode::SecretRejected)
        );
    }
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

    // Product write scope: own namespace allowed; cross-owner state/config, mcp-policy, display.* denied.
    validate_product_write_scope(
        PeerRole::Product,
        Some("synth-pro"),
        Some("synth-pro"),
        Some("synth-pro.gain"),
    )?;
    for (caller, target, cfg_key) in [
        (Some("synth-pro"), Some("buddy"), None),
        (Some("synth-pro"), Some("synth-pro"), Some("display.mode")),
        (Some("synth-pro"), Some("synth-pro"), Some("mcp-policy.allow")),
        (Some("synth-pro"), None, Some("buddy.gain")),
        (None, Some("synth-pro"), None),
    ] {
        assert_eq!(
            validate_product_write_scope(PeerRole::Product, caller, target, cfg_key)
                .err()
                .map(|e| e.error_code()),
            Some(ErrorCode::Forbidden)
        );
    }
    validate_product_write_scope(PeerRole::Client, None, None, Some("display.mode"))?;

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

    // RpcCancelParams accepts `id` alias (v2-master.md §0a.4).
    let alias_cancel: RpcCancelParams = serde_json::from_value(json!({
        "id": 17,
        "reason": "timeout"
    }))?;
    assert_eq!(alias_cancel.target_id, 17);
    alias_cancel.validate()?;

    // Real AF_UNIX CtlUnixListener + CtlClient::connect_with_policy smoke test with RAII temp dir.
    let sock_dir = TempSockDir::create("uds")?;
    let sock_path = sock_dir.path().join("owod.sock");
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

    Ok(())
}

#[test]
fn stream_credit_params_default_feature_and_inflight_tracker_into_parts() -> TestResult {
    // ServerConfig::default() advertises stream_credit and negotiates it in hello.
    let cfg = ServerConfig::default();
    assert!(cfg.features.iter().any(|f| f == FEATURE_STREAM_CREDIT));
    assert_eq!(METHOD_STREAM_CREDIT, "stream.credit");
    assert_eq!(METHOD_STREAM_CLOSE, "stream.close");
    let hello_res = negotiate_hello(
        &cfg,
        &sample_hello(
            vec![FEATURE_INBAND_STREAMS.into(), FEATURE_STREAM_CREDIT.into()],
            vec![FEATURE_STREAM_CREDIT.into()],
        ),
        "ses_aabbccddeeff0011".into(),
        sample_snapshot(),
    )?;
    assert!(
        hello_res
            .features
            .iter()
            .any(|f| f == FEATURE_STREAM_CREDIT)
    );

    // StreamCreditParams validates 1..=4 MiB and rejects stream_id=0 / grant_bytes=0 / > 4 MiB.
    let valid_credit = StreamCreditParams {
        stream_id: 7,
        grant_bytes: MAX_CREDIT_WINDOW_BYTES,
        origin_host: None,
        hop_count: None,
    };
    let map = valid_credit.to_json_map()?;
    assert_eq!(map.get("stream_id"), Some(&json!(7)));
    assert_eq!(
        map.get("grant_bytes"),
        Some(&json!(MAX_CREDIT_WINDOW_BYTES))
    );

    for bad in [
        StreamCreditParams {
            stream_id: 0,
            grant_bytes: 1024,
            origin_host: None,
            hop_count: None,
        },
        StreamCreditParams {
            stream_id: 1,
            grant_bytes: 0,
            origin_host: None,
            hop_count: None,
        },
        StreamCreditParams {
            stream_id: 1,
            grant_bytes: MAX_CREDIT_WINDOW_BYTES + 1,
            origin_host: None,
            hop_count: None,
        },
    ] {
        assert_eq!(
            bad.validate().err().map(|e| e.error_code()),
            Some(ErrorCode::InvalidParams)
        );
    }

    // StreamCloseParams validates stream_id >= 1 and printable bounded reason.
    let valid_close = StreamCloseParams {
        stream_id: 7,
        reason: Some("eof".into()),
        origin_host: None,
        hop_count: None,
    };
    assert_eq!(valid_close.to_json_map()?.get("stream_id"), Some(&json!(7)));
    assert_eq!(
        StreamCloseParams {
            stream_id: 0,
            reason: None,
            origin_host: None,
            hop_count: None,
        }
        .validate()
        .err()
        .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );
    assert_eq!(
        StreamCloseParams {
            stream_id: 1,
            reason: Some("bad\nreason".into()),
            origin_host: None,
            hop_count: None,
        }
        .validate()
        .err()
        .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );

    // Public InflightTracker and CtlServerSession::into_parts preserve tracking state.
    let mut tracker = InflightTracker::new();
    tracker.track_incoming(3)?;
    assert_eq!(tracker.active_count(), 1);
    assert!(tracker.is_active(3));
    assert_eq!(
        tracker.track_incoming(4).err().map(|e| e.error_code()),
        Some(ErrorCode::InvalidFrame)
    );
    assert_eq!(
        tracker.track_incoming(3).err().map(|e| e.error_code()),
        Some(ErrorCode::InvalidFrame)
    );
    let (cancel_res, should_emit) = tracker.cancel(3, Some("abort"))?;
    assert!(cancel_res.cancelled);
    assert!(!cancel_res.already_completed);
    assert!(should_emit);
    assert!(!tracker.complete(3));
    let (dup_res, should_emit_dup) = tracker.cancel(3, None)?;
    assert!(!dup_res.cancelled);
    assert!(dup_res.already_completed);
    assert!(!should_emit_dup);

    let (a, _b) = UnixStream::pair()?;
    let mut srv = CtlServerSession::new(a, sample_peer(501, 4242, None));
    srv.track_incoming_request(9)?;
    let (_stream, preserved) = srv.into_parts();
    assert!(preserved.is_active(9));
    assert_eq!(preserved.active_count(), 1);

    Ok(())
}
