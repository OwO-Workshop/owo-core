//! Sans-IO frame-#1 `hello` handshake matrix for ticket #601.

use owo_ctl::{
    ClientIdentity, CtlServerSession, Envelope, ErrorCode, HelloHandshakeOutcome, HelloParams,
    HelloSnapshot, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
    PROTOCOL_VERSION_STR, PeerRole, ServerConfig, VerifiedPeer, accept_hello_frame, encode_frame,
};
use serde_json::{Map, Value};
use std::os::unix::net::UnixStream;

fn sample_peer() -> VerifiedPeer {
    let mut token: owo_ctl::AuditToken = [0; 8];
    token[1] = 501;
    token[2] = 501;
    token[5] = 4242;
    token[7] = 1;
    VerifiedPeer {
        euid: 501,
        egid: 501,
        pid: 4242,
        pidversion: 1,
        audit_token: token,
        code_signing: None,
        origin: owo_ctl::CallerOrigin::LocalCli,
    }
}

fn sample_hello() -> HelloParams {
    HelloParams {
        protocol: PROTOCOL_NAME.into(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.into()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: "2.0.0".into(),
            pid: 4242,
            instance_id: "inst_hello_601".into(),
        },
        capabilities: vec!["commands".into()],
        features: Vec::new(),
        required_features: Vec::new(),
    }
}

fn sample_snapshot() -> HelloSnapshot {
    HelloSnapshot {
        theme_preset: None,
        config_rev: 1,
    }
}

fn hello_frame(id: u64, hello: &HelloParams) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let params = match serde_json::to_value(hello)? {
        Value::Object(map) => map,
        _ => return Err("hello params must be an object".into()),
    };
    Ok(encode_frame(
        &Envelope::Req {
            id,
            method: "hello".into(),
            params,
        },
        MAX_FRAME_BYTES,
    )?)
}

#[test]
fn sans_io_semver_hello_matches_blocking_accept_hello() -> Result<(), Box<dyn std::error::Error>> {
    let hello = sample_hello();
    let frame = hello_frame(1, &hello)?;
    let cfg = ServerConfig::default();
    let outcome = accept_hello_frame(
        &frame,
        &sample_peer(),
        &cfg,
        "ses_0123456789abcdef".into(),
        sample_snapshot(),
    );
    let HelloHandshakeOutcome::Accepted(ok) = outcome else {
        return Err(format!("expected accepted handshake, got {outcome:?}").into());
    };
    assert_eq!(ok.hello.protocol, PROTOCOL_NAME);
    assert!(!ok.reply_bytes.is_empty());
    assert_eq!(ok.client_id, "cli_0123456789abcdef");

    let (mut client, server) = UnixStream::pair()?;
    owo_ctl::write_frame(
        &mut client,
        &Envelope::Req {
            id: 1,
            method: "hello".into(),
            params: match serde_json::to_value(&hello)? {
                Value::Object(map) => map,
                _ => return Err("hello params must be an object".into()),
            },
        },
        MAX_FRAME_BYTES,
    )?;
    let mut session = CtlServerSession::new(server, sample_peer());
    let accepted = session.accept_hello(&cfg, "ses_0123456789abcdef".into(), sample_snapshot())?;
    assert_eq!(accepted.protocol, ok.hello.protocol);
    let reply = owo_ctl::read_frame(&mut client, MAX_FRAME_BYTES)?;
    match reply {
        Envelope::ResOk { id, result } => {
            assert_eq!(id, 1);
            assert_eq!(
                result.get("session_id").and_then(Value::as_str),
                Some("ses_0123456789abcdef")
            );
        }
        other => return Err(format!("expected ResOk, got {other:?}").into()),
    }
    let decoded = owo_ctl::decode_frame(&ok.reply_bytes, MAX_FRAME_BYTES)?;
    match decoded {
        Envelope::ResOk { id, .. } => assert_eq!(id, 1),
        other => return Err(format!("sans-IO reply was not ResOk: {other:?}").into()),
    }
    Ok(())
}

#[test]
fn sans_io_even_hello_id_fails_closed_with_invalid_frame() -> Result<(), Box<dyn std::error::Error>>
{
    let frame = hello_frame(2, &sample_hello())?;
    let outcome = accept_hello_frame(
        &frame,
        &sample_peer(),
        &ServerConfig::default(),
        "ses_0123456789abcdef".into(),
        sample_snapshot(),
    );
    let HelloHandshakeOutcome::Rejected(err) = outcome else {
        return Err("even hello req.id must fail closed".into());
    };
    assert_eq!(err.error.error_code(), ErrorCode::InvalidFrame);
    assert!(err.close_after_flush);
    let decoded = owo_ctl::decode_frame(&err.reply_bytes, MAX_FRAME_BYTES)?;
    match decoded {
        Envelope::ResErr { id, error } => {
            assert_eq!(id, 2);
            assert_eq!(error.code, ErrorCode::InvalidFrame);
        }
        other => return Err(format!("expected ResErr, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn sans_io_non_hello_first_frame_requires_handshake() -> Result<(), Box<dyn std::error::Error>> {
    let frame = encode_frame(
        &Envelope::Req {
            id: 1,
            method: "service.health".into(),
            params: Map::new(),
        },
        MAX_FRAME_BYTES,
    )?;
    let outcome = accept_hello_frame(
        &frame,
        &sample_peer(),
        &ServerConfig::default(),
        "ses_0123456789abcdef".into(),
        sample_snapshot(),
    );
    let HelloHandshakeOutcome::Rejected(err) = outcome else {
        return Err("non-hello first frame must fail closed".into());
    };
    assert_eq!(err.error.error_code(), ErrorCode::HandshakeRequired);
    Ok(())
}

#[test]
fn sans_io_legacy_v1_hello_accepted_when_bridge_enabled() -> Result<(), Box<dyn std::error::Error>>
{
    let mut params = Map::new();
    params.insert("protocol".into(), Value::String(PROTOCOL_NAME.into()));
    params.insert("protocol_version".into(), Value::from(1u32));
    params.insert("min_version".into(), Value::from(1u32));
    params.insert(
        "max_frame_bytes".into(),
        Value::from(MAX_FRAME_BYTES as u32),
    );
    params.insert("role".into(), Value::String("client".into()));
    params.insert(
        "client".into(),
        serde_json::json!({
            "version": "1.0.0",
            "pid": 4242,
            "instance_id": "inst_legacy_601"
        }),
    );
    let frame = encode_frame(
        &Envelope::Req {
            id: 1,
            method: "hello".into(),
            params,
        },
        MAX_FRAME_BYTES,
    )?;
    let cfg = ServerConfig {
        allow_legacy_v1: true,
        ..ServerConfig::default()
    };
    let outcome = accept_hello_frame(
        &frame,
        &sample_peer(),
        &cfg,
        "ses_0123456789abcdef".into(),
        sample_snapshot(),
    );
    let HelloHandshakeOutcome::Accepted(ok) = outcome else {
        return Err(format!("legacy v1 hello should be accepted, got {outcome:?}").into());
    };
    assert_eq!(ok.protocol_compat, owo_ctl::ProtocolCompat::LegacyV1);
    Ok(())
}

#[test]
fn sans_io_owo_namespace_without_team_id_fails_closed() -> Result<(), Box<dyn std::error::Error>> {
    let mut hello = sample_hello();
    hello.role = PeerRole::Product;
    hello.client.service_id = Some("owo-ptyd".into());
    let frame = hello_frame(1, &hello)?;
    let cfg = ServerConfig {
        enforce_team_id_for_owo: true,
        required_team_id: Some("TEAM123".into()),
        ..ServerConfig::default()
    };
    let outcome = accept_hello_frame(
        &frame,
        &sample_peer(),
        &cfg,
        "ses_0123456789abcdef".into(),
        sample_snapshot(),
    );
    let HelloHandshakeOutcome::Rejected(err) = outcome else {
        return Err("owo-* hello without matching Team ID must fail closed".into());
    };
    assert!(
        !err.reply_bytes.is_empty(),
        "Team-ID rejection must flush a ResErr before close"
    );
    Ok(())
}

#[test]
fn memory_duplex_is_gone_from_owod() -> Result<(), Box<dyn std::error::Error>> {
    let hub = include_str!("../../owod/src/hub.rs");
    assert!(
        !hub.contains("MemoryDuplex"),
        "MemoryDuplex must be deleted from owod hub handshake"
    );
    Ok(())
}
