//! Structured AbilityManifest dump for companion/parity CI. Not a Control action.

use owo_osrsd::service::osrs_ability_manifest;

#[test]
fn dump_osrs_ability_manifest() -> Result<(), Box<dyn std::error::Error>> {
    let manifest = osrs_ability_manifest();
    let json = serde_json::to_string(&manifest)?;
    if let Ok(path) = std::env::var("OWO_ABILITY_DUMP") {
        std::fs::write(&path, json.as_bytes())?;
    } else {
        println!("ABILITY_DUMP_JSON:{json}");
    }
    if manifest.commands.is_empty() {
        return Err("osrs AbilityManifest has no commands".into());
    }
    Ok(())
}
