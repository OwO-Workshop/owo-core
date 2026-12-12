//! Pluggable `BuddyBrain` (`code | local_llm | off`) with fail-closed infinite-loop guardrails:
//! - Self-log suppression (`service == "buddy"` ignored; `exclude_service: "buddy"` on `log.subscribe`)
//! - `reaction_depth == 0` (`ErrorCode::CycleDetected` on `> 0`)
//! - `CodeBrain` exhaustive wildcard `_ => None` (unmatched events never synthesize mutations)
//! - `LocalLlmBrain` respects strictly validated `voice_prompt <= 280` chars (Zone B1 zero-network)

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::BuddyError;

/// Canonical service identifier for self-log suppression (`CHARTER.md` §6).
pub const BUDDY_SERVICE_ID: &str = "buddy";

/// Hard upper bound on `voice_prompt` character length (`v2-master.md` §4.4).
pub const MAX_VOICE_PROMPT_CHARS: usize = 280;

/// Active Buddy brain mode (`buddy.brain = "code" | "local_llm" | "off"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrainKind {
    Code,
    LocalLlm,
    Off,
}

impl BrainKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::LocalLlm => "local_llm",
            Self::Off => "off",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, BuddyError> {
        match raw {
            "code" => Ok(Self::Code),
            "local_llm" => Ok(Self::LocalLlm),
            "off" => Ok(Self::Off),
            other => Err(BuddyError::InvalidParams(format!(
                "invalid buddy brain '{other}' (expected code | local_llm | off)"
            ))),
        }
    }
}

/// Structured observation event fed into [`BuddyBrain`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrainEvent {
    pub service: String,
    pub kind: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub reaction_depth: u8,
    #[serde(default)]
    pub payload: Value,
}

impl BrainEvent {
    #[must_use]
    pub fn new(service: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            kind: kind.into(),
            message: String::new(),
            reaction_depth: 0,
            payload: Value::Null,
        }
    }

    #[must_use]
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = message.into();
        self
    }

    #[must_use]
    pub const fn with_reaction_depth(mut self, reaction_depth: u8) -> Self {
        self.reaction_depth = reaction_depth;
        self
    }
}

/// Non-mutating visual/audio/care reaction returned by a [`BuddyBrain`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuddyReaction {
    pub pose: String,
    pub animation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_cue: Option<String>,
    pub xp_delta: u64,
    pub happiness_delta: i32,
}

/// Control-plane Buddy brain contract (`code | local_llm | off`).
pub trait BuddyBrain: Send + Sync {
    fn kind(&self) -> BrainKind;
    fn react(&self, event: &BrainEvent) -> Option<BuddyReaction>;
}

/// Validates optional `voice_prompt` against the `<= 280` char limit.
pub fn validate_voice_prompt(prompt: &str) -> Result<(), BuddyError> {
    let chars = prompt.chars().count();
    if !(4..=MAX_VOICE_PROMPT_CHARS).contains(&chars) {
        return Err(BuddyError::PackValidation(format!(
            "voice_prompt length {chars} must be 4..={MAX_VOICE_PROMPT_CHARS} chars"
        )));
    }
    Ok(())
}

/// Zero-model deterministic rule brain (`0 MB` weights, `< 1 ms`).
///
/// Enforces Infinite-Loop Guardrail #3 structurally: exhaustive wildcard `_ => None`.
#[derive(Debug, Default, Clone, Copy)]
pub struct CodeBrain;

impl BuddyBrain for CodeBrain {
    fn kind(&self) -> BrainKind {
        BrainKind::Code
    }

    fn react(&self, event: &BrainEvent) -> Option<BuddyReaction> {
        if event.service == BUDDY_SERVICE_ID || event.reaction_depth > 0 {
            return None;
        }
        match event.kind.as_str() {
            "error" | "build_fail" => Some(BuddyReaction {
                pose: "alarmed".to_owned(),
                animation: "alarmed".to_owned(),
                marker: Some("?".to_owned()),
                quip: Some("snag detected!".to_owned()),
                audio_cue: Some("buddy.alert".to_owned()),
                xp_delta: 0,
                happiness_delta: -2,
            }),
            "build_green" => Some(BuddyReaction {
                pose: "reacting".to_owned(),
                animation: "waving".to_owned(),
                marker: Some("ok!".to_owned()),
                quip: Some("all checks green!".to_owned()),
                audio_cue: Some("buddy.cheer".to_owned()),
                xp_delta: 15,
                happiness_delta: 6,
            }),
            "macro.fired" => Some(BuddyReaction {
                pose: "reacting".to_owned(),
                animation: "waving".to_owned(),
                marker: Some("!".to_owned()),
                quip: Some("macro fired!".to_owned()),
                audio_cue: Some("buddy.blip".to_owned()),
                xp_delta: 5,
                happiness_delta: 2,
            }),
            "needs_attention" => Some(BuddyReaction {
                pose: "watching".to_owned(),
                animation: "waving".to_owned(),
                marker: Some("!".to_owned()),
                quip: Some("agent needs you!".to_owned()),
                audio_cue: Some("buddy.ping".to_owned()),
                xp_delta: 0,
                happiness_delta: 0,
            }),
            "pty_out" => Some(BuddyReaction {
                pose: "working".to_owned(),
                animation: "typing".to_owned(),
                marker: None,
                quip: None,
                audio_cue: None,
                xp_delta: 1,
                happiness_delta: 0,
            }),
            "state" => Some(BuddyReaction {
                pose: "thinking".to_owned(),
                animation: "typing".to_owned(),
                marker: Some("...".to_owned()),
                quip: None,
                audio_cue: None,
                xp_delta: 0,
                happiness_delta: 0,
            }),
            // Infinite-Loop Guardrail #3: unknown or unrecognized events ALWAYS return `None`.
            _ => None,
        }
    }
}

/// Optional local-only LLM brain (`< 1 GB` weights in `~/.owo/buddy/models/`, zero network).
///
/// Injects the active buddy's validated `voice_prompt` (`<= 280` chars) and seamlessly falls back
/// to [`CodeBrain`] when no local model file is loaded or when on low battery.
#[derive(Debug, Clone, Default)]
pub struct LocalLlmBrain {
    model_path: Option<PathBuf>,
    voice_prompt: Option<String>,
    low_battery_fallback: bool,
}

impl LocalLlmBrain {
    pub fn new(
        model_path: Option<PathBuf>,
        voice_prompt: Option<String>,
    ) -> Result<Self, BuddyError> {
        if let Some(ref prompt) = voice_prompt {
            validate_voice_prompt(prompt)?;
        }
        Ok(Self {
            model_path,
            voice_prompt,
            low_battery_fallback: false,
        })
    }

    pub fn set_voice_prompt(&mut self, voice_prompt: Option<String>) -> Result<(), BuddyError> {
        if let Some(ref prompt) = voice_prompt {
            validate_voice_prompt(prompt)?;
        }
        self.voice_prompt = voice_prompt;
        Ok(())
    }

    pub fn set_low_battery_fallback(&mut self, low_battery: bool) {
        self.low_battery_fallback = low_battery;
    }

    #[must_use]
    pub fn model_loaded(&self) -> bool {
        !self.low_battery_fallback
            && self
                .model_path
                .as_ref()
                .is_some_and(|p| p.is_file())
    }

    #[must_use]
    pub fn voice_prompt(&self) -> Option<&str> {
        self.voice_prompt.as_deref()
    }
}

impl BuddyBrain for LocalLlmBrain {
    fn kind(&self) -> BrainKind {
        BrainKind::LocalLlm
    }

    fn react(&self, event: &BrainEvent) -> Option<BuddyReaction> {
        if event.service == BUDDY_SERVICE_ID || event.reaction_depth > 0 {
            return None;
        }
        let mut base = CodeBrain.react(event)?;
        if self.model_loaded() {
            if let Some(ref vp) = self.voice_prompt {
                // Keep synthesized local-model quip bounded and deterministic without network I/O.
                let prefix: String = vp.chars().take(24).collect();
                let snippet = format!("{}: {}", prefix.trim(), base.pose);
                base.quip = Some(snippet.chars().take(40).collect());
            }
        }
        Some(base)
    }
}

/// Disabled brain (`0` reactions, `0 MB` weights).
#[derive(Debug, Default, Clone, Copy)]
pub struct OffBrain;

impl BuddyBrain for OffBrain {
    fn kind(&self) -> BrainKind {
        BrainKind::Off
    }

    fn react(&self, _event: &BrainEvent) -> Option<BuddyReaction> {
        None
    }
}

/// Runtime wrapper managing active brain switching (`code | local_llm | off`) and enforcing
/// self-log suppression and `reaction_depth == 0` (`ErrorCode::CycleDetected`).
#[derive(Debug)]
pub struct BuddyBrainRuntime {
    kind: BrainKind,
    code: CodeBrain,
    local_llm: LocalLlmBrain,
    off: OffBrain,
    suppressed_self_logs: u64,
    rejected_cycles: u64,
}

impl Default for BuddyBrainRuntime {
    fn default() -> Self {
        Self::new(BrainKind::Code)
    }
}

impl BuddyBrainRuntime {
    #[must_use]
    pub fn new(kind: BrainKind) -> Self {
        Self {
            kind,
            code: CodeBrain,
            local_llm: LocalLlmBrain::default(),
            off: OffBrain,
            suppressed_self_logs: 0,
            rejected_cycles: 0,
        }
    }

    #[must_use]
    pub const fn kind(&self) -> BrainKind {
        self.kind
    }

    pub fn set_kind(&mut self, kind: BrainKind) {
        self.kind = kind;
    }

    pub fn set_local_llm(&mut self, brain: LocalLlmBrain) {
        self.local_llm = brain;
    }

    pub fn set_voice_prompt(&mut self, prompt: Option<String>) -> Result<(), BuddyError> {
        self.local_llm.set_voice_prompt(prompt)
    }

    #[must_use]
    pub const fn suppressed_self_logs(&self) -> u64 {
        self.suppressed_self_logs
    }

    #[must_use]
    pub const fn rejected_cycles(&self) -> u64 {
        self.rejected_cycles
    }

    /// Evaluates `event` under the active brain while enforcing all loop guardrails:
    /// - `reaction_depth > 0` -> `Err(BuddyError::CycleDetected)` (`ErrorCode::CycleDetected`)
    /// - `event.service == "buddy"` -> self-log suppressed (`Ok(None)`)
    /// - unknown event kind -> `Ok(None)` (`_ => None`)
    pub fn evaluate(&mut self, event: &BrainEvent) -> Result<Option<BuddyReaction>, BuddyError> {
        if event.reaction_depth > 0 {
            self.rejected_cycles = self.rejected_cycles.saturating_add(1);
            return Err(BuddyError::CycleDetected(format!(
                "refused recursive buddy reaction at depth {} (must be 0)",
                event.reaction_depth
            )));
        }
        if event.service == BUDDY_SERVICE_ID {
            self.suppressed_self_logs = self.suppressed_self_logs.saturating_add(1);
            return Ok(None);
        }
        let brain: &dyn BuddyBrain = match self.kind {
            BrainKind::Code => &self.code,
            BrainKind::LocalLlm => &self.local_llm,
            BrainKind::Off => &self.off,
        };
        Ok(brain.react(event))
    }
}
