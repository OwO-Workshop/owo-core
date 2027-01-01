#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Structured AbilityManifest dump and `owo-component.json` kernel-policy parity test for CI.
//! Not a Control action.

use std::path::Path;

use owo_calcd::COMPONENT_MANIFEST_JSON;
use owo_calcd::service::calc_ability_manifest;
use owo_ctl::manifest::{ManifestParseMode, parse_component_manifest_bytes};

#[test]
fn dump_calc_ability_manifest() -> Result<(), Box<dyn std::error::Error>> {
    let manifest = calc_ability_manifest();
    manifest.validate()?;

    // Cross-check embedded owo-component.json kernel.commands against AbilityManifest policies.
    let component = parse_component_manifest_bytes(
        COMPONENT_MANIFEST_JSON.as_bytes(),
        Path::new("apps/owo-calc/owo-component.json"),
        Path::new("."),
        None,
        ManifestParseMode::StrictV2,
    )?;
    assert_eq!(component.service_id, "calc");
    for (short_action, file_policy) in &component.kernel_commands {
        let dotted = format!("calc.{short_action}");
        let cmd = manifest
            .commands
            .iter()
            .find(|c| c.name == dotted || c.name == *short_action)
            .ok_or_else(|| format!("kernel.commands.{short_action} missing from AbilityManifest"))?;
        assert_eq!(
            cmd.journal_policy(),
            file_policy.journal_policy,
            "journal_policy drift on {dotted}"
        );
        assert_eq!(
            cmd.redact_args()?,
            file_policy.redact_args,
            "redact_args drift on {dotted}"
        );
    }

    let json = serde_json::to_string(&manifest)?;
    if let Ok(path) = std::env::var("OWO_ABILITY_DUMP") {
        std::fs::write(&path, json.as_bytes())?;
    } else {
        println!("ABILITY_DUMP_JSON:{json}");
    }
    if manifest.commands.is_empty() {
        return Err("calc AbilityManifest has no commands".into());
    }
    Ok(())
}
