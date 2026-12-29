// SPDX-License-Identifier: Apache-2.0

//! Shared `owod` v2 test framing and mock handshake fixtures across `apps/owo-print/tests/`.

#![allow(dead_code)]

use owo_ctl::tokio_host::{AsyncFrameReader, write_json_frame_async};
use owo_printd::service::{PRINT_SERVICE_ID, PRINT_STATUS_STATE_KEY};
use serde_json::{Value, json};
use tokio::net::UnixStream;

/// Reads a single `u32 BE` length-prefixed JSON frame for mock-hub tests.
pub async fn read_json_frame(
    stream: &mut UnixStream,
) -> Result<Option<Value>, owo_ctl::error::CtlError> {
    AsyncFrameReader::new().next_frame(stream).await
}

/// Writes a single `u32 BE` length-prefixed JSON frame for mock-hub tests.
pub async fn write_json_frame(
    stream: &mut UnixStream,
    value: &Value,
) -> Result<(), owo_ctl::error::CtlError> {
    write_json_frame_async(stream, value, owo_ctl::MAX_FRAME_BYTES).await
}

/// Returns a schema-valid `owo_ctl::model::HelloResult` JSON payload for mock `owod` hubs.
pub fn valid_hello_ok_result(hub_epoch: u64) -> Value {
    json!({
        "protocol": owo_ctl::PROTOCOL_NAME,
        "negotiated_protocol_version": owo_ctl::PROTOCOL_VERSION_STR,
        "server_protocol_version": owo_ctl::PROTOCOL_VERSION_STR,
        "server_min_protocol_version": owo_ctl::PROTOCOL_VERSION_STR,
        "daemon_version": "2.0.0",
        "session_id": "ses_0123456789abcdef",
        "max_frame_bytes": owo_ctl::MAX_FRAME_BYTES,
        "ping_interval_ms": 0,
        "idle_timeout_ms": 45000,
        "capabilities": [],
        "snapshot": { "config_rev": 1 },
        "features": [],
        "client_id": "cli-print-test",
        "hub_epoch": hub_epoch
    })
}

/// Returns a schema-valid `owo_ctl::model::RegisterResult` JSON payload for mock `owod` hubs.
pub fn valid_register_ok_result() -> Value {
    json!({
        "registered": true,
        "service_id": PRINT_SERVICE_ID,
        "registry_rev": 1
    })
}

/// Completes the mock `owod` handshake (`hello` + `service.register`) and drains the initial
/// `print.status` default alias plus `expected_printers` per-printer `print.status.<id>` frames.
pub async fn accept_mock_owod_handshake(
    server: &mut UnixStream,
    expected_printers: usize,
    hub_epoch: u64,
) -> Result<(Value, Vec<Value>), Box<dyn std::error::Error + Send + Sync>> {
    let hello = read_json_frame(server)
        .await?
        .ok_or("missing hello frame")?;
    assert_eq!(hello.get("method"), Some(&json!("hello")));
    assert_eq!(hello["params"]["role"], json!("product"));
    assert_eq!(
        hello["params"]["client"]["service_id"],
        json!(PRINT_SERVICE_ID)
    );
    write_json_frame(
        server,
        &json!({
            "type": "res",
            "id": hello["id"],
            "ok": true,
            "result": valid_hello_ok_result(hub_epoch)
        }),
    )
    .await?;

    let reg = read_json_frame(server)
        .await?
        .ok_or("missing service.register frame")?;
    assert_eq!(reg.get("method"), Some(&json!("service.register")));
    write_json_frame(
        server,
        &json!({
            "type": "res",
            "id": reg["id"],
            "ok": true,
            "result": valid_register_ok_result()
        }),
    )
    .await?;

    let mut initial_pubs = Vec::with_capacity(1 + expected_printers);
    let default_pub = read_json_frame(server)
        .await?
        .ok_or("missing initial state.publish frame")?;
    assert_eq!(default_pub.get("method"), Some(&json!("state.publish")));
    assert_eq!(default_pub["params"]["key"], json!(PRINT_STATUS_STATE_KEY));
    initial_pubs.push(default_pub);

    for _ in 0..expected_printers {
        let per_device = read_json_frame(server)
            .await?
            .ok_or("missing per-printer initial state.publish frame")?;
        assert_eq!(per_device.get("method"), Some(&json!("state.publish")));
        initial_pubs.push(per_device);
    }
    let applied_pub = read_json_frame(server)
        .await?
        .ok_or("missing initial print.applied_config state.publish frame")?;
    assert_eq!(applied_pub.get("method"), Some(&json!("state.publish")));
    assert_eq!(applied_pub["params"]["key"], json!("print.applied_config"));

    let sub_req = read_json_frame(server)
        .await?
        .ok_or("missing initial events.subscribe frame")?;
    assert_eq!(sub_req.get("method"), Some(&json!("events.subscribe")));
    write_json_frame(
        server,
        &json!({
            "type": "res",
            "id": sub_req["id"],
            "ok": true,
            "result": {
                "subscribed": ["config.changed"],
                "hub_epoch": hub_epoch,
                "seq": 1
            }
        }),
    )
    .await?;
    Ok((hello, initial_pubs))
}
