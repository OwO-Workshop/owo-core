//! Deterministic structured Agent Handoff Markdown generator for Tier 2 and Tier 3
//! fleet authentication switches (`v2-master.md` §8).

use std::fmt::Write as _;

use crate::error::AuthError;
use crate::model::{AuthProvider, SwitchTier, validate_concrete_host_id, validate_slug};
use crate::secret_guard::reject_raw_credentials;

/// Inputs used to render a Tier 2 or Tier 3 Agent Handoff Markdown checklist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffPlanInput {
    pub handoff_id: String,
    pub host_id: String,
    pub provider: AuthProvider,
    pub tier: SwitchTier,
    pub from_profile: Option<String>,
    pub to_profile: String,
    pub active_sessions: Vec<String>,
    pub config_dir: Option<String>,
}

/// Renders a deterministic, secret-free Agent Handoff Markdown flow for Tier 2/3 switches.
pub fn render_handoff_markdown(input: &HandoffPlanInput) -> Result<String, AuthError> {
    if !input.tier.requires_handoff() {
        return Err(AuthError::InvalidParams(format!(
            "tier '{}' does not use Agent Handoff Markdown",
            input.tier.as_str()
        )));
    }
    let host_id = validate_concrete_host_id(Some(&input.host_id))?;
    validate_slug("handoff_id", &input.handoff_id)?;
    validate_slug("to_profile", &input.to_profile)?;
    if let Some(ref from) = input.from_profile {
        validate_slug("from_profile", from)?;
    }
    for sid in &input.active_sessions {
        validate_slug("session_id", sid)?;
    }
    if let Some(ref dir) = input.config_dir {
        if dir.is_empty()
            || dir.len() > 256
            || dir.bytes().any(|b| b < 0x20 || b == 0x7F || b == b'`')
        {
            return Err(AuthError::InvalidParams(
                "config_dir must be 1..=256 printable bytes without backticks".to_owned(),
            ));
        }
        reject_raw_credentials("config_dir", dir)?;
    }

    let from_label = input.from_profile.as_deref().unwrap_or("<none>");
    let mut md = String::with_capacity(1024);

    let _ = writeln!(md, "# Agent Handoff: {} ({})", input.provider.as_str(), host_id);
    let _ = writeln!(md);
    let _ = writeln!(md, "- **Handoff ID:** `{}`", input.handoff_id);
    let _ = writeln!(md, "- **Host:** `{host_id}`");
    let _ = writeln!(md, "- **Provider:** `{}`", input.provider.as_str());
    let _ = writeln!(md, "- **Switch Tier:** `{}`", input.tier.as_str());
    let _ = writeln!(
        md,
        "- **Profile Transition:** `{from_label}` -> `{}`",
        input.to_profile
    );
    if let Some(ref dir) = input.config_dir {
        let _ = writeln!(md, "- **Target Config Dir:** `{dir}`");
    }
    let _ = writeln!(md);

    let _ = writeln!(md, "## Phase 1 — Capture Session Handoff Notes");
    if input.active_sessions.is_empty() {
        let _ = writeln!(
            md,
            "- No active `{}` sessions recorded on host `{host_id}`; proceed directly to Phase 2.",
            input.provider.as_str()
        );
    } else {
        let _ = writeln!(
            md,
            "- Prompt each active `{}` session via `session.send` to write a concise handoff file:",
            input.provider.as_str()
        );
        for sid in &input.active_sessions {
            let _ = writeln!(md, "  - `{sid}` -> `<scratch>/handoff-{sid}.md`");
        }
    }
    let _ = writeln!(md);

    let _ = writeln!(md, "## Phase 2 — Stop Sessions & Rotate Profile");
    match input.tier {
        SwitchTier::Tier2Resume => {
            let _ = writeln!(
                md,
                "- Cleanly stop active `{}` sessions on `{host_id}`.",
                input.provider.as_str()
            );
            let _ = writeln!(
                md,
                "- Confirm via `auth.switch_confirm` (`handoff_id = {}`) to activate profile `{}` and inject Keychain env `{}`.",
                input.handoff_id,
                input.to_profile,
                input.provider.child_env_var()
            );
            let _ = writeln!(
                md,
                "- Note: Same-account token refreshes may use native `--resume <session_id>`, while cross-account switches respawn cleanly."
            );
        }
        SwitchTier::Tier3Handoff => {
            let _ = writeln!(
                md,
                "- Cleanly stop active `codex` sessions on `{host_id}` and swap `CODEX_HOME` for profile `{}`.",
                input.to_profile
            );
            let _ = writeln!(
                md,
                "- Confirm via `auth.switch_confirm` (`handoff_id = {}`) to activate profile `{}` and inject Keychain env `{}`.",
                input.handoff_id,
                input.to_profile,
                input.provider.child_env_var()
            );
            let _ = writeln!(
                md,
                "- Attach redacted `owo-log` context summary only; never copy raw credentials into handoff notes."
            );
        }
        SwitchTier::Tier1Instant => {}
    }
    let _ = writeln!(md);

    let _ = writeln!(md, "## Phase 3 — Respawn & Resume");
    if input.active_sessions.is_empty() {
        let _ = writeln!(
            md,
            "- Launch new `{}` sessions under profile `{}` on `{host_id}`.",
            input.provider.as_str(),
            input.to_profile
        );
    } else {
        for sid in &input.active_sessions {
            let _ = writeln!(
                md,
                "- Respawn session `{sid}` under `{}` and prompt it to read `<scratch>/handoff-{sid}.md`.",
                input.to_profile
            );
        }
    }
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "> Security boundary: zero raw credentials appear in this handoff document; secrets remain in macOS Keychain."
    );

    reject_raw_credentials("handoff_markdown", &md)?;
    Ok(md)
}
