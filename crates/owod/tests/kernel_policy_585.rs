//! Additive `state.watch`, declarative kernel policy, and structured drain errors (Refs #585).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use owo_ctl::{
    CtlError, ErrorCode, ErrorReason, PeerRole, StatePublishParams, StateWatchParams,
};
use owod::hub::{HubConfig, MicrokernelHub, SessionContext};
use owod::registry::OwnerIdentity;
use owod::state_bus::{StateDelivery, StateTable};
use serde_json::{json, Map, Value};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::AcqRel);
        let dir = std::env::temp_dir().join(format!("k585-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn publish(
    table: &mut StateTable,
    service_id: &str,
    key: &str,
    pid: i32,
) -> Result<(), Box<dyn std::error::Error>> {
    table.publish(
        PeerRole::Product,
        Some(service_id),
        OwnerIdentity::new(pid, 1),
        format!("ses_{service_id}"),
        None,
        StatePublishParams {
            service_id: service_id.to_owned(),
            key: key.to_owned(),
            summary_state: None,
            payload: Map::new(),
            host_id: None,
        },
        None,
        1_000,
        1_000,
    )?;
    Ok(())
}

#[test]
fn additive_state_watch_keeps_prior_filters() -> Result<(), Box<dyn std::error::Error>> {
    let seq = Arc::new(AtomicU64::new(1));
    let mut table = StateTable::new(7, seq);
    table.watch(
        1,
        StateWatchParams {
            service_id: Some("hw".into()),
            ..Default::default()
        },
        16,
        1_000,
    )?;
    table.watch(
        1,
        StateWatchParams {
            service_id: Some("speak".into()),
            ..Default::default()
        },
        16,
        1_000,
    )?;
    publish(&mut table, "hw", "hw.display_active", 11)?;
    publish(&mut table, "speak", "speak.status", 12)?;
    publish(&mut table, "print", "print.job", 13)?;
    let delivered: Vec<String> = table
        .drain_watcher(1)
        .into_iter()
        .filter_map(|item| match item {
            StateDelivery::Delta(delta) => Some(delta.service_id),
            StateDelivery::Lagged(_) => None,
        })
        .collect();
    assert!(delivered.iter().any(|id| id == "hw"));
    assert!(delivered.iter().any(|id| id == "speak"));
    assert!(!delivered.iter().any(|id| id == "print"));
    Ok(())
}

#[test]
fn draining_error_carries_structured_reason() {
    let err = CtlError::hub_draining().to_error_object();
    assert_eq!(err.code, ErrorCode::Unavailable);
    assert_eq!(err.reason(), Some(ErrorReason::Draining));
    let rewritten = owo_ctl::ErrorObject::new(ErrorCode::Unavailable, "集線器正在排出")
        .with_reason(ErrorReason::Draining);
    assert_eq!(rewritten.reason(), Some(ErrorReason::Draining));
    assert!(!rewritten.message.contains("draining"));
}

#[test]
fn demo_tool_manifest_policy_needs_no_core_product_strings() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = TempDir::new()?;
    let comp_dir = tmp.path().join("components");
    fs::create_dir_all(&comp_dir)?;
    fs::set_permissions(&comp_dir, fs::Permissions::from_mode(0o700))?;
    let manifest_path = comp_dir.join("demo-tool.json");
    fs::write(
        &manifest_path,
        serde_json::to_vec(&json!({
            "schema_version": 2,
            "service_id": "demo-tool",
            "version": "2.0.0",
            "launch": {
                "bin_rel": "libexec/demo-tool",
                "autostart_on_config_key": "demo-tool.enabled"
            },
            "storage": { "data_dir_rel": "products/demo-tool" },
            "kernel": {
                "commands": {
                    "blit": { "journal_policy": "skip" },
                    "secret": { "redact_args": ["secret_input"] },
                    "helper": { "forward_caller_pid": true }
                }
            }
        }))?,
    )?;
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600))?;

    let hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    let policy = owod::kernel_policy::resolve_call_policy(hub.registry(), "demo-tool", "blit");
    assert!(policy.skip_journal);
    let secret = owod::kernel_policy::resolve_call_policy(hub.registry(), "demo-tool", "secret");
    assert_eq!(secret.redact_args, vec!["secret_input".to_owned()]);
    let helper = owod::kernel_policy::resolve_call_policy(hub.registry(), "demo-tool", "helper");
    assert!(helper.forward_caller_pid);
    let rules = hub.registry().autostart_rules();
    assert!(rules.iter().any(|(id, key)| id == "demo-tool" && key == "demo-tool.enabled"));
    Ok(())
}

#[test]
fn unsigned_register_stays_untrusted_even_with_reserved_looking_id(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    fs::create_dir_all(tmp.path().join("components"))?;
    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.server.enforce_team_id_for_owo = true;
    let mut hub = MicrokernelHub::open(cfg)?;
    let mut ctx = SessionContext {
        session_id: "ses_demo".into(),
        client_id: "cli_demo".into(),
        subscriber_id: 1,
        role: PeerRole::Product,
        service_id: Some("demo-tool".into()),
        owner: owod::registry::OwnerIdentity::new(2001, 1),
        direct_local_socket: true,
        negotiated_features: Vec::new(),
        peer_code_signing: None,
        protocol_version: Some("2.0.0".into()),
        negotiated_protocol_version: Some("2.0.0".into()),
        protocol_compat: None,
    };
    let params = json!({
        "service_id": "demo-tool",
        "version": "2.0.0",
        "pid": 2001,
        "abilities": { "first_party": true, "trust": "first_party" },
        "capabilities": ["commands"]
    });
    let map = match params {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    let _ = hub.dispatch_request(&mut ctx, "service.register", map)?;
    let discovered = hub.registry().discover(&owo_ctl::AbilitiesGetParams {
        service_id: Some("demo-tool".into()),
        include_offline: true,
    })?;
    assert_eq!(
        discovered.products[0].kernel_trust,
        owo_ctl::KernelTrust::ThirdParty
    );
    Ok(())
}

#[test]
fn additive_state_watch_rejects_filter_cap() -> Result<(), Box<dyn std::error::Error>> {
    let seq = Arc::new(AtomicU64::new(1));
    let mut table = StateTable::new(7, seq);
    for i in 0..owod::kernel_policy::MAX_WATCH_FILTERS_PER_SUBSCRIBER {
        table.watch(
            1,
            StateWatchParams {
                service_id: Some(format!("svc{i}")),
                ..Default::default()
            },
            16,
            1_000,
        )?;
    }
    match table.watch(
        1,
        StateWatchParams {
            service_id: Some("overflow".into()),
            ..Default::default()
        },
        16,
        1_000,
    ) {
        Err(err) => assert_eq!(err.error_code(), owo_ctl::ErrorCode::ResourceExhausted),
        Ok(_) => return Err("33rd distinct watch filter must fail closed".into()),
    }
    Ok(())
}

#[test]
fn sync_dispatch_draining_sets_structured_reason() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    fs::create_dir_all(tmp.path().join("components"))?;
    let mut hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    hub.initiate_drain(
        "2.0.0".into(),
        owo_ctl::HubDrainingReason::Shutdown,
        1_000,
        250,
        owo_ctl::HubHandoffMode::SelfBound,
    )?;
    let mut ctx = SessionContext {
        session_id: "ses_cli".into(),
        client_id: "cli_cli".into(),
        subscriber_id: 1,
        role: PeerRole::Client,
        service_id: None,
        owner: owod::registry::OwnerIdentity::new(2002, 1),
        direct_local_socket: true,
        negotiated_features: Vec::new(),
        peer_code_signing: None,
        protocol_version: Some("2.0.0".into()),
        negotiated_protocol_version: Some("2.0.0".into()),
        protocol_compat: None,
    };
    match hub.dispatch_request(&mut ctx, "config.get", Map::new()) {
        Err(err) => {
            let obj = err.to_error_object();
            assert_eq!(obj.code, ErrorCode::Unavailable);
            assert_eq!(obj.reason(), Some(ErrorReason::Draining));
        }
        Ok(_) => {
            return Err("draining hub must reject RPCs except health".into());
        }
    }
    Ok(())
}
