//! Declarative kernel policy, structured error reasons, and MCP trust field tests (Refs #585).

use owo_ctl::{
    AbilityManifest, CommandSpec, CtlError, ErrorCode, ErrorObject, ErrorReason, JournalPolicy,
    KernelTrust, ProductAbilitiesRecord, RiskTier, SurfaceSpec,
};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn sample_command(extra: Map<String, Value>) -> CommandSpec {
    CommandSpec {
        name: "demo-tool.secret".into(),
        description: "demo".into(),
        input_schema: Map::new(),
        output_schema: Map::new(),
        risk_tier: RiskTier::Write,
        requires_approval: false,
        async_job: false,
        idempotent: false,
        deprecated: false,
        since_version: None,
        reversibility: None,
        extra,
    }
}

#[test]
fn error_reason_roundtrip_and_unknown_forward_tolerance() -> TestResult {
    let draining = ErrorReason::Draining;
    let encoded = serde_json::to_value(&draining)?;
    assert_eq!(encoded, json!("draining"));
    let decoded: ErrorReason = serde_json::from_value(json!("device_busy"))?;
    assert_eq!(decoded, ErrorReason::Unknown("device_busy".into()));
    assert!(serde_json::from_value::<ErrorReason>(json!("bad\nreason")).is_err());
    Ok(())
}

#[test]
fn error_object_with_reason_survives_non_english_message() {
    let obj = ErrorObject::new(ErrorCode::Unavailable, "集線器正在排出")
        .with_reason(ErrorReason::Draining);
    assert_eq!(obj.reason(), Some(ErrorReason::Draining));
    let err = CtlError::hub_draining().to_error_object();
    assert_eq!(err.code, ErrorCode::Unavailable);
    assert_eq!(err.reason(), Some(ErrorReason::Draining));
}

#[test]
fn command_spec_reads_kernel_policy_from_extra() -> TestResult {
    let mut extra = Map::new();
    extra.insert("journal_policy".into(), json!("skip"));
    extra.insert("redact_args".into(), json!(["secret_input"]));
    extra.insert("forward_caller_pid".into(), json!(true));
    let cmd = sample_command(extra);
    assert_eq!(cmd.journal_policy(), JournalPolicy::Skip);
    assert_eq!(cmd.redact_args()?, vec!["secret_input".to_owned()]);
    assert!(cmd.forward_caller_pid());
    cmd.validate_kernel_policy()?;
    Ok(())
}

#[test]
fn command_spec_rejects_oversized_redact_args() {
    let mut extra = Map::new();
    extra.insert(
        "redact_args".into(),
        Value::Array((0..33).map(|i| json!(format!("f{i}"))).collect()),
    );
    let cmd = sample_command(extra);
    assert!(cmd.redact_args().is_err());
}

#[test]
fn surface_spec_reads_adapter_metadata_from_extra() {
    let mut extra = Map::new();
    extra.insert("surface_kind".into(), json!("print"));
    extra.insert("state_key_prefix".into(), json!("print."));
    extra.insert("launch_action".into(), json!("open"));
    extra.insert("icon_key".into(), json!("print"));
    let surface = SurfaceSpec {
        surface: "print.main".into(),
        path: None,
        title: "Print".into(),
        description: "Printer".into(),
        route_params: Vec::new(),
        supports_capture: false,
        supports_inject: false,
        extra,
    };
    assert_eq!(surface.surface_kind(), Some("print"));
    assert_eq!(surface.state_key_prefix(), Some("print."));
    assert_eq!(surface.launch_action(), Some("open"));
    assert_eq!(surface.icon_key(), Some("print"));
}

#[test]
fn kernel_trust_defaults_to_third_party_and_ignores_self_asserted_flags() -> TestResult {
    let raw = json!({
        "service_id": "demo-tool",
        "version": "2.0.0",
        "online": true,
        "capabilities": [],
        "abilities": { "first_party": true, "trust": "first_party" }
    });
    let record: ProductAbilitiesRecord = serde_json::from_value(raw)?;
    assert_eq!(record.kernel_trust, KernelTrust::ThirdParty);
    let manifest = AbilityManifest::default();
    assert!(manifest.extra.get("first_party").is_none());
    Ok(())
}

#[test]
fn component_manifest_parses_autostart_kernel_and_storage_policy() -> TestResult {
    let raw = json!({
        "schema_version": 2,
        "service_id": "demo-tool",
        "version": "2.0.0",
        "launch": {
            "bin_rel": "libexec/demo-tool",
            "autostart_on_config_key": "demo-tool.enabled"
        },
        "storage": { "data_dir_rel": "products/demo-tool" },
        "doctor": { "core_alignment": false, "supports_fix": false, "checks": [] },
        "kernel": {
            "commands": {
                "blit": { "journal_policy": "skip" },
                "secret": { "redact_args": ["secret_input"] },
                "helper": { "forward_caller_pid": true }
            }
        },
        "surfaces": [{
            "surface": "demo.main",
            "surface_kind": "studio",
            "state_key_prefix": "demo-tool.",
            "launch_action": "open",
            "icon_key": "gear"
        }]
    });
    let parsed = owo_ctl::manifest::parse_component_manifest_bytes(
        &serde_json::to_vec(&raw)?,
        std::path::Path::new("demo-tool.json"),
        std::path::Path::new("/tmp/demo-tool"),
        None,
        owo_ctl::manifest::ManifestParseMode::StrictV2,
    )?;
    assert_eq!(
        parsed.autostart_on_config_key.as_deref(),
        Some("demo-tool.enabled")
    );
    assert_eq!(parsed.data_dir_rel.as_deref(), Some("products/demo-tool"));
    assert_eq!(
        parsed.kernel_commands.get("blit").map(|p| p.journal_policy.clone()),
        Some(JournalPolicy::Skip)
    );
    assert_eq!(
        parsed
            .kernel_commands
            .get("secret")
            .map(|p| p.redact_args.clone()),
        Some(vec!["secret_input".to_owned()])
    );
    assert!(parsed
        .kernel_commands
        .get("helper")
        .is_some_and(|p| p.forward_caller_pid));
    assert_eq!(parsed.surfaces[0].icon_key.as_deref(), Some("gear"));
    Ok(())
}
