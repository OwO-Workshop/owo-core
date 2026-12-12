use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrainKind {
    Code,
    LocalLlm,
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuddyReaction {
    pub pose: String,
    pub marker: Option<String>,
}

/// Control-plane Buddy brain contract (`Code | LocalLlm | Off`).
pub trait BuddyBrain {
    fn kind(&self) -> BrainKind;
    fn react(&self, log_kind: &str) -> Option<BuddyReaction>;
}

pub struct CodeBrain;

impl BuddyBrain for CodeBrain {
    fn kind(&self) -> BrainKind {
        BrainKind::Code
    }

    fn react(&self, log_kind: &str) -> Option<BuddyReaction> {
        let (pose, marker) = match log_kind {
            "error" => ("alert", Some("alarm")),
            "pty_out" => ("working", None),
            "state" => ("thinking", Some("thinking")),
            _ => ("idle", None),
        };
        Some(BuddyReaction {
            pose: pose.to_owned(),
            marker: marker.map(str::to_owned),
        })
    }
}

pub struct LocalLlmBrain;

impl BuddyBrain for LocalLlmBrain {
    fn kind(&self) -> BrainKind {
        BrainKind::LocalLlm
    }

    fn react(&self, _log_kind: &str) -> Option<BuddyReaction> {
        Some(BuddyReaction {
            pose: "thinking".to_owned(),
            marker: Some("thinking".to_owned()),
        })
    }
}

pub struct OffBrain;

impl BuddyBrain for OffBrain {
    fn kind(&self) -> BrainKind {
        BrainKind::Off
    }

    fn react(&self, _log_kind: &str) -> Option<BuddyReaction> {
        None
    }
}

/// Pure display-only gate: `owo-buddyd` self-exits to 0 MB RAM in Boring mode.
pub fn should_self_exit(display_mode: &str) -> bool {
    display_mode == "boring"
}

fn main() {
    let brain = CodeBrain;
    println!(
        "owo-buddyd {} (brain={:?}, protocol={})",
        env!("CARGO_PKG_VERSION"),
        brain.kind(),
        owo_ctl::PROTOCOL_VERSION
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buddy_brains_implement_code_local_llm_and_off() {
        let code = CodeBrain;
        assert_eq!(code.kind(), BrainKind::Code);
        assert_eq!(
            code.react("error"),
            Some(BuddyReaction {
                pose: "alert".to_owned(),
                marker: Some("alarm".to_owned()),
            })
        );

        let llm = LocalLlmBrain;
        assert_eq!(llm.kind(), BrainKind::LocalLlm);
        assert!(llm.react("state").is_some());

        let off = OffBrain;
        assert_eq!(off.kind(), BrainKind::Off);
        assert_eq!(off.react("error"), None);
    }

    #[test]
    fn boring_mode_triggers_self_exit() {
        assert!(should_self_exit("boring"));
        assert!(!should_self_exit("fun"));
    }
}
