//! Mux may sample local telemetry, but provider clients belong to the external helper.
#[test]
fn periodic_sampler_cannot_launch_provider_commands() {
    let sampler = include_str!("../src/live_data.rs");
    for cli in ["gh", "agy", "tailscale", "codex", "claude"] {
        for call in ["Command::new", "run_readonly_cli"] {
            assert!(
                !sampler.contains(&format!("{call}(\"{cli}\"")),
                "route {cli} through Control"
            );
        }
    }
}
