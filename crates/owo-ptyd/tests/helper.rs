use owo_ptyd::{build_ability_manifest, PtydConfig, PtydService};
use serde_json::json;
#[test]
fn helper_dispatch_is_declared_and_rejects_invalid_turns() -> Result<(), Box<dyn std::error::Error>>
{
    let manifest = build_ability_manifest();
    assert!(manifest
        .commands
        .iter()
        .any(|cmd| cmd.name == "ptyd.helper" && !cmd.idempotent));
    let dir = std::env::temp_dir().join(format!("owo-helper-invalid-{}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let mut service = PtydService::open(PtydConfig::in_dir(&dir))?;
    for i in 0..128 {
        for request in [
            json!({"op":"start","turn":{"agent":i,"prompt":"test"}}),
            json!({"op":"cancel","id":i}),
            json!({"op":"result","id":i}),
        ] {
            assert!(service
                .dispatch_action("helper", serde_json::from_value(request)?)
                .is_err());
        }
    }
    drop(service);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
