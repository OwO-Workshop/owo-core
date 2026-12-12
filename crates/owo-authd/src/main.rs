use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitchTier {
    /// Instant zero-restart switch (`gh`, `aws`, `tailscale`).
    Tier1Instant,
    /// Stop -> rotate -> `--resume <id>` (`agy`, `gemini`, `claude`, `kimi`, `grok`).
    Tier2Resume,
    /// Stop -> swap `CODEX_HOME` -> fresh session + redacted `owo-log` handoff (`codex`).
    Tier3Handoff,
}

pub fn switch_tier_for_provider(provider: &str) -> Option<SwitchTier> {
    match provider {
        "gh" | "aws" | "tailscale" => Some(SwitchTier::Tier1Instant),
        "agy" | "gemini" | "claude" | "kimi" | "grok" => Some(SwitchTier::Tier2Resume),
        "codex" => Some(SwitchTier::Tier3Handoff),
        _ => None,
    }
}

fn main() {
    println!(
        "owo-authd {} (protocol {})",
        env!("CARGO_PKG_VERSION"),
        owo_ctl::PROTOCOL_VERSION
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_tiers_match_fleet_contract() {
        assert_eq!(switch_tier_for_provider("gh"), Some(SwitchTier::Tier1Instant));
        assert_eq!(switch_tier_for_provider("claude"), Some(SwitchTier::Tier2Resume));
        assert_eq!(switch_tier_for_provider("codex"), Some(SwitchTier::Tier3Handoff));
        assert_eq!(switch_tier_for_provider("unknown"), None);
    }
}
