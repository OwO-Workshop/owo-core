//! Deep `BuddyBrain` module (`code | local_llm | off`) with fail-closed infinite-loop guardrails:
//! - Self-log suppression (`service == "buddy"` ignored; `exclude_service: "buddy"` on `log.subscribe`)
//! - `reaction_depth == 0` (`ErrorCode::CycleDetected` on `> 0`)
//! - Deterministic `code_react` exhaustive wildcard `_ => None` (unmatched events never synthesize mutations)
//! - `code_react` wired to active buddy's `buddy.json` `quips.{idle,work,react,alert}` pools
//! - `LocalLlm` backed by pure-Rust non-blocking `LlmWorker` (`candle` Metal/CPU GGUF)
//! - Ambient-quip dwell and monotonic rewrite correlation owned entirely by [`BuddyBrain`]
//! - Interactive `buddy.ask` structured `WorkspaceAction` planner with fail-closed validation

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Instant;

use owo_ctl::helper::matches_component_query;
pub use owo_ctl::helper::WorkspaceAction;
use owo_ctl::session_presets::{
    contains_disallowed_control_chars, is_valid_custom_preset_id, is_valid_preset_icon,
    MAX_PRESET_ARGS, MAX_PRESET_NAME_LEN, MAX_PRESET_SETUP_COMMANDS, MAX_SETUP_CMD_LEN,
};
use owo_packs::BuddyQuips;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::BuddyError;
use crate::llm_worker::{
    sanitize_quip, sanitize_reply, AmbientLlmRequest, AmbientLlmResult, AskLlmRequest,
    InferenceDevice, LlmBackend, LlmStatusSnapshot, LlmWorker, MODELS_SUBDIR,
};

/// Canonical service identifier for self-log suppression (`CHARTER.md` §6).
pub const BUDDY_SERVICE_ID: &str = "buddy";

/// Hard upper bound on `voice_prompt` character length (`v2-master.md` §4.4).
pub const MAX_VOICE_PROMPT_CHARS: usize = 280;

/// Normalizes installed disk biome pack IDs (trimmed, lowercased, deduplicated, sorted)
/// for `buddy.ask` prompting and fail-closed action validation (zero hardcoded biome IDs).
#[must_use]
pub fn resolve_available_biomes<'a, I>(disk_biome_ids: I) -> Vec<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut merged = BTreeSet::new();
    for id in disk_biome_ids {
        let norm = id.trim().to_ascii_lowercase();
        if !norm.is_empty() {
            merged.insert(norm);
        }
    }
    merged.into_iter().collect()
}

/// Built-in buddy roster IDs for fallback `select_buddy` intent resolution.
const KNOWN_BUDDIES: &[&str] = &[
    "bolt", "byte", "clack", "cloud", "hex", "hoot", "moth", "neko", "owo_bot", "pincer", "pip",
    "shell", "spark", "sprout", "squid", "wisp",
];

/// Allowed buddy poses returned by `buddy.ask` (fail-closed validation).
const VALID_POSES: &[&str] = &[
    "cozy", "working", "thinking", "reacting", "happy", "excited", "watching", "alarmed",
    "snoozing",
];

/// Returns `true` when `slug` matches a canonical minimal biome in `owo-packs` or a legacy Boring alias.
#[must_use]
pub(crate) fn is_minimal_biome_slug(slug: &str) -> bool {
    let trimmed = slug.trim();
    owo_packs::is_builtin_minimal_biome(trimmed)
        || trimmed.eq_ignore_ascii_case("default")
        || trimmed.eq_ignore_ascii_case("slate")
        || trimmed.eq_ignore_ascii_case("slate-enterprise")
}

fn find_installed_minimal_biome(available_biomes: &[String]) -> Option<String> {
    if available_biomes
        .iter()
        .any(|b| b.eq_ignore_ascii_case(owo_packs::DEFAULT_BIOME_ID))
    {
        return Some(owo_packs::DEFAULT_BIOME_ID.to_owned());
    }
    if let Some(found) = owo_packs::builtin_color_schemes().iter().find_map(|cand| {
        available_biomes
            .iter()
            .find(|b| b.eq_ignore_ascii_case(&cand.id))
            .map(|b| b.to_ascii_lowercase())
    }) {
        return Some(found);
    }
    available_biomes
        .iter()
        .find(|b| is_minimal_biome_slug(b))
        .map(|b| b.to_ascii_lowercase())
}

fn find_installed_pixel_biome(available_biomes: &[String]) -> Option<String> {
    available_biomes
        .iter()
        .find(|b| b.eq_ignore_ascii_case("ancient-temple"))
        .or_else(|| available_biomes.iter().find(|b| !is_minimal_biome_slug(b)))
        .map(|b| b.to_ascii_lowercase())
}

/// Allowed care actions for `WorkspaceAction::Care`.
const VALID_CARE_ACTIONS: &[&str] = &["pet", "feed", "play", "nap", "wake"];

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

/// Structured output returned by `buddy.ask`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuddyAskResult {
    pub reply: String,
    pub pose: String,
    pub quip: String,
    pub action: Option<WorkspaceAction>,
    pub brain_used: String,
    pub latency_ms: u64,
}

/// Active buddy + workspace metadata supplied to `code_ask` and `BuddyBrain::ask`.
#[derive(Debug, Clone, Default)]
pub struct BuddyAskContext {
    pub buddy_id: String,
    pub buddy_label: String,
    pub voice_prompt: Option<String>,
    pub quips: Option<BuddyQuips>,
    pub available_biomes: Vec<String>,
    pub available_buddies: Vec<String>,
}

/// Returns `true` for alert-class kinds (the `code_react` arms drawing from `quips.alert`), which
/// may replace a quip before its minimum dwell has elapsed.
#[must_use]
pub(crate) fn is_alert_event_kind(kind: &str) -> bool {
    matches!(
        kind,
        "error" | "build_fail" | "needs_attention" | "mux.output_error" | "pty.command_error"
    )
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

/// Deterministic reaction using the active buddy's `buddy.json` `quips` pools (`idle`, `work`,
/// `react`, `alert`) with seeded rotation (`<= 40` chars, single-line).
///
/// Enforces Infinite-Loop Guardrail #3 structurally: exhaustive wildcard `_ => None`.
#[must_use]
fn code_react(event: &BrainEvent, quips: Option<&BuddyQuips>, seed: u64) -> Option<BuddyReaction> {
    if event.service == BUDDY_SERVICE_ID || event.reaction_depth > 0 {
        return None;
    }
    match event.kind.as_str() {
        "error" | "build_fail" => {
            let quip = quips
                .and_then(|q| q.alert.as_deref())
                .and_then(|pool| pick_sanitized_quip(pool, seed))
                .or_else(|| Some("snag detected!".to_owned()));
            Some(BuddyReaction {
                pose: "alarmed".to_owned(),
                animation: "alarmed".to_owned(),
                marker: Some("?".to_owned()),
                quip,
                audio_cue: Some("buddy.alert".to_owned()),
                xp_delta: 0,
                happiness_delta: -2,
            })
        }
        "build_green" => {
            let quip = quips
                .and_then(|q| pick_sanitized_quip(&q.react, seed))
                .or_else(|| Some("all checks green!".to_owned()));
            Some(BuddyReaction {
                pose: "reacting".to_owned(),
                animation: "waving".to_owned(),
                marker: Some("ok!".to_owned()),
                quip,
                audio_cue: Some("buddy.cheer".to_owned()),
                xp_delta: 15,
                happiness_delta: 6,
            })
        }
        "macro.fired" => {
            let quip = quips
                .and_then(|q| pick_sanitized_quip(&q.react, seed))
                .or_else(|| Some("macro fired!".to_owned()));
            Some(BuddyReaction {
                pose: "reacting".to_owned(),
                animation: "waving".to_owned(),
                marker: Some("!".to_owned()),
                quip,
                audio_cue: Some("buddy.blip".to_owned()),
                xp_delta: 5,
                happiness_delta: 2,
            })
        }
        "needs_attention" => {
            let quip = quips
                .and_then(|q| q.alert.as_deref())
                .and_then(|pool| pick_sanitized_quip(pool, seed))
                .or_else(|| quips.and_then(|q| pick_sanitized_quip(&q.react, seed)))
                .or_else(|| Some("agent needs you!".to_owned()));
            Some(BuddyReaction {
                pose: "watching".to_owned(),
                animation: "waving".to_owned(),
                marker: Some("!".to_owned()),
                quip,
                audio_cue: Some("buddy.ping".to_owned()),
                xp_delta: 0,
                happiness_delta: 0,
            })
        }
        // Raw terminal output is activity, not speech: only `xp_delta` takes effect (a reaction
        // without a quip never changes pose, marker or bubble).
        // owo-mux classifies output at the source into `mux.output_ok` / `mux.output_error`,
        // and owod's `state` journal checkpoints fall through to `_ => None`.
        "pty_out" => Some(BuddyReaction {
            pose: "working".to_owned(),
            animation: "typing".to_owned(),
            marker: None,
            quip: None,
            audio_cue: None,
            xp_delta: 1,
            happiness_delta: 0,
        }),
        "mux.prompt_submitted" => {
            let quip = quips
                .and_then(|q| pick_sanitized_quip(&q.work, seed))
                .or_else(|| Some("on it! let's cook!".to_owned()));
            Some(BuddyReaction {
                pose: "thinking".to_owned(),
                animation: "typing".to_owned(),
                marker: Some("...".to_owned()),
                quip,
                audio_cue: None,
                xp_delta: 2,
                happiness_delta: 1,
            })
        }
        "mux.output_ok" | "pty.command_ok" | "mux.ticket_done" => {
            let default_quip = if event.kind == "mux.ticket_done" {
                "ticket shipped! nice!"
            } else {
                "nice! all green!"
            };
            let quip = quips
                .and_then(|q| pick_sanitized_quip(&q.react, seed))
                .or_else(|| Some(default_quip.to_owned()));
            Some(BuddyReaction {
                pose: "happy".to_owned(),
                animation: "celebrate".to_owned(),
                marker: Some("ok!".to_owned()),
                quip,
                audio_cue: Some("buddy.cheer".to_owned()),
                xp_delta: 15,
                happiness_delta: 6,
            })
        }
        "mux.output_error" | "pty.command_error" => {
            let quip = quips
                .and_then(|q| q.alert.as_deref())
                .and_then(|pool| pick_sanitized_quip(pool, seed))
                .or_else(|| Some("uh oh, spotted an error!".to_owned()));
            Some(BuddyReaction {
                pose: "alarmed".to_owned(),
                animation: "alarmed".to_owned(),
                marker: Some("?".to_owned()),
                quip,
                audio_cue: Some("buddy.alert".to_owned()),
                xp_delta: 0,
                happiness_delta: -2,
            })
        }
        "mux.biome_changed" => {
            let biome_quip = (!event.message.trim().is_empty())
                .then(|| sanitize_quip(&format!("ooh, {} vibes!", event.message.trim())))
                .flatten();
            let quip = biome_quip
                .or_else(|| quips.and_then(|q| pick_sanitized_quip(&q.react, seed)))
                .or_else(|| Some("fresh biome vibes!".to_owned()));
            Some(BuddyReaction {
                pose: "happy".to_owned(),
                animation: "waving".to_owned(),
                marker: Some("!".to_owned()),
                quip,
                audio_cue: Some("buddy.blip".to_owned()),
                xp_delta: 3,
                happiness_delta: 3,
            })
        }
        "mux.session_created" | "mux.session_closed" | "mux.action" | "mux.ticket_updated" => {
            let default_quip = match event.kind.as_str() {
                "mux.session_created" => "fresh terminal ready!",
                "mux.session_closed" => "wrapping up that tab!",
                "mux.ticket_updated" => "ticket updated!",
                _ => "nice move!",
            };
            let quip = quips
                .and_then(|q| pick_sanitized_quip(&q.react, seed))
                .or_else(|| Some(default_quip.to_owned()));
            Some(BuddyReaction {
                pose: "reacting".to_owned(),
                animation: "waving".to_owned(),
                marker: Some("!".to_owned()),
                quip,
                audio_cue: Some("buddy.blip".to_owned()),
                xp_delta: 2,
                happiness_delta: 1,
            })
        }
        // Infinite-Loop Guardrail #3: unknown or unrecognized events ALWAYS return `None`.
        _ => None,
    }
}

/// Deterministic interactive `buddy.ask` fallback with fuzzy/synonym biome & intent matching.
#[must_use]
fn code_ask(
    prompt: &str,
    workspace_context: Option<&Value>,
    ctx: &BuddyAskContext,
    seed: u64,
) -> BuddyAskResult {
    let start = Instant::now();
    let lower = prompt.to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .filter(|w| !w.is_empty())
        .collect();
    let buddy_name = if ctx.buddy_label.is_empty() {
        "OwO Bot"
    } else {
        ctx.buddy_label.as_str()
    };

    let react_quip = ctx
        .quips
        .as_ref()
        .and_then(|q| pick_sanitized_quip(&q.react, seed));
    let idle_quip = ctx
        .quips
        .as_ref()
        .and_then(|q| pick_sanitized_quip(&q.idle, seed));

    // 0a. Launch an installed OwO component (`launch owo-speak`, `start speak`, etc.).
    if let Some((service_id, display_label)) =
        match_launch_component_intent(&lower, &words, workspace_context)
    {
        let reply = format!("{buddy_name}: Launching {display_label} ({service_id})!");
        let quip = react_quip
            .or_else(|| sanitize_quip(&format!("launching {service_id}!")))
            .unwrap_or_else(|| "launching app!".to_owned());
        return BuddyAskResult {
            reply: sanitize_reply(&reply),
            pose: "excited".to_owned(),
            quip,
            action: Some(WorkspaceAction::LaunchComponent { service_id }),
            brain_used: "code".to_owned(),
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(0),
        };
    }

    // 0b. Create or edit a custom session tile (name, script/command, icon, default).
    if let Some(action) = match_upsert_tile_intent(prompt, &lower, &words, workspace_context) {
        let reply = if let WorkspaceAction::UpsertTile {
            ref name,
            set_as_default,
            ..
        } = action
        {
            if set_as_default {
                format!("{buddy_name}: Saving tile '{name}' and setting it as default!")
            } else {
                format!("{buddy_name}: Saving tile '{name}'!")
            }
        } else {
            String::new()
        };
        let quip = react_quip.unwrap_or_else(|| "tile saved!".to_owned());
        return BuddyAskResult {
            reply: sanitize_reply(&reply),
            pose: "excited".to_owned(),
            quip,
            action: Some(action),
            brain_used: "code".to_owned(),
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(0),
        };
    }

    // 0c. Set default session tile (`set default tile to <id|shell>`).
    if let Some(tile_id) = match_set_default_tile_intent(&lower, &words, workspace_context) {
        let reply = format!("{buddy_name}: Setting default tile to '{tile_id}'!");
        let quip = react_quip.unwrap_or_else(|| "default tile set!".to_owned());
        return BuddyAskResult {
            reply: sanitize_reply(&reply),
            pose: "reacting".to_owned(),
            quip,
            action: Some(WorkspaceAction::SetDefaultTile { tile_id }),
            brain_used: "code".to_owned(),
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(0),
        };
    }

    // 1. Buddy selection (`select_buddy`) takes precedence when user explicitly asks to switch buddy.
    if let Some(buddy_id) = match_select_buddy_intent(&lower, &words, &ctx.available_buddies) {
        let reply = format!("{buddy_name}: Calling in {buddy_id} to take the helm!");
        let quip = react_quip
            .or_else(|| sanitize_quip(&format!("summoning {buddy_id}!")))
            .unwrap_or_else(|| "switching buddies!".to_owned());
        return BuddyAskResult {
            reply,
            pose: "reacting".to_owned(),
            quip,
            action: Some(WorkspaceAction::SelectBuddy { buddy_id }),
            brain_used: "code".to_owned(),
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(0),
        };
    }

    // 2. Specific biome switches (exact slugs & synonyms) run before generic minimal/pixel style intent.
    if let Some(biome) = match_biome_intent(&lower, &words, &ctx.available_biomes) {
        let reply = format!("{buddy_name}: Setting the workspace biome to {biome}!");
        let quip = react_quip
            .or_else(|| sanitize_quip(&format!("biome -> {biome}!")))
            .unwrap_or_else(|| "new biome incoming!".to_owned());
        return BuddyAskResult {
            reply,
            pose: "excited".to_owned(),
            quip,
            action: Some(WorkspaceAction::SetBiome { biome }),
            brain_used: "code".to_owned(),
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(0),
        };
    }

    // 3. Minimal/focus vs. playful/pixel style switches.
    if let Some(style) = match_mode_intent(&lower, &words) {
        let (biome, reply, default_quip, pose) = if style == "minimal" {
            let biome = find_installed_minimal_biome(&ctx.available_biomes)
                .unwrap_or_else(|| owo_packs::DEFAULT_BIOME_ID.to_owned());
            (
                biome.clone(),
                format!("{buddy_name}: Switching to clean minimal biome {biome}."),
                "minimal focus armed!".to_owned(),
                "cozy".to_owned(),
            )
        } else {
            let biome = find_installed_pixel_biome(&ctx.available_biomes)
                .unwrap_or_else(|| "ancient-temple".to_owned());
            (
                biome.clone(),
                format!("{buddy_name}: Switching to playful pixel biome {biome}!"),
                "pixel biome activated!".to_owned(),
                "excited".to_owned(),
            )
        };
        let quip = react_quip.unwrap_or(default_quip);
        return BuddyAskResult {
            reply,
            pose,
            quip,
            action: Some(WorkspaceAction::SetBiome { biome }),
            brain_used: "code".to_owned(),
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(0),
        };
    }

    // 4. Tamagotchi care actions (`pet` | `feed` | `play` | `nap` | `wake`).
    if let Some(care) = match_care_intent(&words) {
        let (reply, pose, default_quip) = match care {
            "pet" => (
                format!("{buddy_name}: *purr* Thanks for the pets!"),
                "happy",
                "*purr* thanks!",
            ),
            "feed" => (
                format!("{buddy_name}: Crunchy snack received! +energy."),
                "reacting",
                "snack time!",
            ),
            "play" => (
                format!("{buddy_name}: Let's play! Ready for action."),
                "excited",
                "playtime!",
            ),
            "nap" => (
                format!("{buddy_name}: Curling up for a quick recharge..."),
                "snoozing",
                "zzz...",
            ),
            _ => (
                format!("{buddy_name}: Wide awake and back on watch!"),
                "cozy",
                "wide awake!",
            ),
        };
        let quip = if care == "nap" {
            "zzz...".to_owned()
        } else {
            react_quip.unwrap_or_else(|| default_quip.to_owned())
        };
        return BuddyAskResult {
            reply,
            pose: pose.to_owned(),
            quip,
            action: Some(WorkspaceAction::Care {
                action: care.to_owned(),
            }),
            brain_used: "code".to_owned(),
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(0),
        };
    }

    // 5. Workspace UI navigation intents (`open_settings`, `show_tickets`, `show_artifacts`, `new_session`).
    if let Some((action, reply, default_quip)) =
        match_workspace_ui_intent(&lower, &words, buddy_name)
    {
        let quip = react_quip.unwrap_or_else(|| default_quip.to_owned());
        return BuddyAskResult {
            reply,
            pose: "reacting".to_owned(),
            quip,
            action: Some(action),
            brain_used: "code".to_owned(),
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(0),
        };
    }

    // 6. General conversational response in buddy's own voice.
    let quip = idle_quip
        .or(react_quip)
        .unwrap_or_else(|| "ready when you are!".to_owned());
    let reply = format!("{buddy_name}: {quip} Ask me to change biomes, open tickets/settings, or start a new session.");
    BuddyAskResult {
        reply: sanitize_reply(&reply),
        pose: "cozy".to_owned(),
        quip,
        action: None,
        brain_used: "code".to_owned(),
        latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(0),
    }
}

/// Immediate reaction plus whether its quip cleared dwell/alert gating and is eligible for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedReaction {
    pub reaction: BuddyReaction,
    pub shown: bool,
}

/// Deep Buddy brain owning mode, `LlmWorker`, persona/quips, loop guardrails, and ambient-quip
/// dwell/rewrite correlation (`code | local_llm | off`).
#[derive(Debug)]
pub struct BuddyBrain {
    kind: BrainKind,
    worker: LlmWorker,
    models_dir: PathBuf,
    voice_prompt: Option<String>,
    active_buddy_id: String,
    active_buddy_label: String,
    active_quips: Option<BuddyQuips>,
    quip_seq: u64,
    /// Ambient quip seed per trigger kind; advances only when that kind's line is shown.
    quip_seq_by_kind: BTreeMap<String, u64>,
    suppressed_self_logs: u64,
    rejected_cycles: u64,
    quip_min_dwell_ms: u64,
    active_quip_shown_at_ms: Option<u64>,
    active_quip_gen: u64,
    pending_llm_quip_gen: Option<u64>,
}

impl Default for BuddyBrain {
    fn default() -> Self {
        Self::new(BrainKind::Code)
    }
}

impl BuddyBrain {
    #[must_use]
    pub fn new(kind: BrainKind) -> Self {
        Self::new_with_models_dir(kind, PathBuf::from(MODELS_SUBDIR))
    }

    #[must_use]
    pub fn new_with_models_dir(kind: BrainKind, models_dir: PathBuf) -> Self {
        let mut worker = LlmWorker::new(models_dir.clone());
        if kind == BrainKind::LocalLlm {
            worker.set_enabled(true);
        }
        Self {
            kind,
            worker,
            models_dir,
            voice_prompt: None,
            active_buddy_id: "owo_bot".to_owned(),
            active_buddy_label: "OwO Bot".to_owned(),
            active_quips: None,
            quip_seq: 0,
            quip_seq_by_kind: BTreeMap::new(),
            suppressed_self_logs: 0,
            rejected_cycles: 0,
            quip_min_dwell_ms: 8_000,
            active_quip_shown_at_ms: None,
            active_quip_gen: 0,
            pending_llm_quip_gen: None,
        }
    }

    /// Constructs a [`BuddyBrain`] with a custom [`LlmBackend`] (for deterministic tests).
    pub fn with_backend(
        kind: BrainKind,
        models_dir: PathBuf,
        backend: Box<dyn LlmBackend>,
    ) -> Result<Self, BuddyError> {
        let mut brain = Self::new_with_models_dir(kind, models_dir);
        brain.set_backend(backend);
        Ok(brain)
    }

    /// Replaces the inference worker with one driven by `backend`.
    pub fn set_backend(&mut self, backend: Box<dyn LlmBackend>) {
        let worker = LlmWorker::with_backend(
            self.models_dir.clone(),
            crate::llm_worker::DEFAULT_MAX_MODEL_BYTES,
            crate::llm_worker::AMBIENT_COOLDOWN_MS,
            std::time::Duration::from_millis(crate::llm_worker::DEFAULT_AMBIENT_TIMEOUT_MS),
            std::time::Duration::from_millis(crate::llm_worker::DEFAULT_ASK_TIMEOUT_MS),
            backend,
        );
        self.set_worker(worker);
    }

    /// Replaces the underlying [`LlmWorker`] (for deterministic timeout/lazy tests).
    pub fn set_worker(&mut self, mut worker: LlmWorker) {
        worker.set_enabled(self.kind == BrainKind::LocalLlm);
        self.worker = worker;
        self.invalidate_pending_rewrite();
    }

    pub fn unload_with_reason(&mut self, reason: &str) {
        self.worker.unload_sync(reason);
        self.invalidate_pending_rewrite();
    }

    #[must_use]
    pub const fn kind(&self) -> BrainKind {
        self.kind
    }

    /// Switches active brain mode. Switching away from `LocalLlm` immediately unloads weights to
    /// `0 MB` RAM; switching to `LocalLlm` enables lazy/on-demand model loading.
    pub fn set_kind(&mut self, kind: BrainKind) {
        self.kind = kind;
        self.worker.set_enabled(kind == BrainKind::LocalLlm);
        if kind != BrainKind::LocalLlm {
            self.invalidate_pending_rewrite();
        }
    }

    pub fn set_voice_prompt(&mut self, prompt: Option<String>) -> Result<(), BuddyError> {
        if let Some(ref p) = prompt {
            validate_voice_prompt(p)?;
        }
        self.voice_prompt = prompt;
        Ok(())
    }

    /// Updates the active buddy's identity and `buddy.json` `quips` pools for `code_react` & `ask`.
    pub fn set_buddy_persona(
        &mut self,
        buddy_id: String,
        buddy_label: String,
        voice_prompt: Option<String>,
        quips: Option<BuddyQuips>,
    ) -> Result<(), BuddyError> {
        self.set_voice_prompt(voice_prompt)?;
        if self.active_buddy_id != buddy_id {
            self.invalidate_pending_rewrite();
        }
        self.active_buddy_id = buddy_id;
        self.active_buddy_label = buddy_label;
        self.active_quips = quips;
        Ok(())
    }

    pub fn set_buddy_quips(&mut self, quips: Option<BuddyQuips>) {
        self.active_quips = quips;
    }

    pub fn set_quip_min_dwell_ms(&mut self, ms: u64) {
        self.quip_min_dwell_ms = ms;
    }

    #[must_use]
    pub const fn quip_min_dwell_ms(&self) -> u64 {
        self.quip_min_dwell_ms
    }

    pub fn reload_models(&mut self) {
        self.worker.reload_models();
    }

    pub fn reload_models_sync(&mut self) {
        self.worker.reload_models_sync();
    }

    pub fn on_models_dir_changed(&mut self) {
        self.worker.on_models_dir_changed();
    }

    pub fn set_low_battery_fallback(&mut self, low_battery: bool) {
        self.worker.set_low_battery_fallback(low_battery);
        if low_battery {
            self.pending_llm_quip_gen = None;
            self.worker.cancel_pending_ambient();
        }
    }

    pub fn refresh_battery_status(&mut self) {
        if self.kind == BrainKind::LocalLlm {
            self.worker.refresh_battery_status();
            if self.worker.status().low_battery {
                self.pending_llm_quip_gen = None;
                self.worker.cancel_pending_ambient();
            }
        }
    }

    pub fn set_event_waker(&mut self, waker: Option<owo_ctl::FdPollerWaker>) {
        self.worker.set_event_waker(waker);
    }

    #[must_use]
    pub fn model_loaded(&self) -> bool {
        self.kind == BrainKind::LocalLlm && self.worker.model_loaded()
    }

    #[must_use]
    pub fn has_pending_ambient(&self) -> bool {
        self.kind == BrainKind::LocalLlm && self.worker.has_pending_ambient()
    }

    #[must_use]
    pub fn next_idle_unload_ms(&self, now_ms: u64) -> Option<u64> {
        if self.kind == BrainKind::LocalLlm {
            self.worker.next_idle_unload_ms(now_ms)
        } else {
            None
        }
    }

    #[must_use]
    pub fn llm_status(&self) -> LlmStatusSnapshot {
        let mut snap = self.worker.status();
        if self.kind != BrainKind::LocalLlm {
            snap.model_loaded = false;
            snap.inference_device = InferenceDevice::None;
            if snap.fallback_reason.is_none() {
                snap.fallback_reason = Some(format!("brain mode is {}", self.kind.as_str()));
            }
        }
        snap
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
        self.evaluate_at(event, 0)
    }

    /// Evaluates `event`, returning an immediate non-blocking reaction seeded from `buddy.json`
    /// `quips` by the event kind's own seed.
    pub fn evaluate_at(
        &mut self,
        event: &BrainEvent,
        _now_ms: u64,
    ) -> Result<Option<BuddyReaction>, BuddyError> {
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

        let seed = self.quip_seq_by_kind.get(&event.kind).copied().unwrap_or(0);
        Ok(match self.kind {
            BrainKind::Off => None,
            BrainKind::Code | BrainKind::LocalLlm => {
                code_react(event, self.active_quips.as_ref(), seed)
            }
        })
    }

    /// Evaluates `event`, applies dwell/alert gating, and queues LocalLlm enrichment when shown.
    pub fn observe_event(
        &mut self,
        event: &BrainEvent,
        now_ms: u64,
    ) -> Result<Option<ObservedReaction>, BuddyError> {
        let Some(reaction) = self.evaluate_at(event, now_ms)? else {
            return Ok(None);
        };
        let dwell_elapsed = self
            .active_quip_shown_at_ms
            .is_none_or(|shown| now_ms.saturating_sub(shown) >= self.quip_min_dwell_ms);
        let shown = reaction.quip.is_some() && (dwell_elapsed || is_alert_event_kind(&event.kind));
        if shown {
            self.note_quip_shown(event, &reaction, now_ms);
        }
        Ok(Some(ObservedReaction { reaction, shown }))
    }

    /// Records that `reaction`'s quip for `event` is now on screen: advances that kind's seed
    /// and queues coalesced background LLM enrichment when `LocalLlm` is active.
    pub fn note_quip_shown(&mut self, event: &BrainEvent, reaction: &BuddyReaction, now_ms: u64) {
        let seq = self.quip_seq_by_kind.entry(event.kind.clone()).or_insert(0);
        *seq = seq.wrapping_add(1);
        self.active_quip_gen = self.active_quip_gen.wrapping_add(1);
        self.active_quip_shown_at_ms = Some(now_ms);
        self.pending_llm_quip_gen = None;
        if self.kind == BrainKind::LocalLlm && self.worker.is_available_or_idle() {
            let quip_gen = self.active_quip_gen;
            let req = AmbientLlmRequest {
                service: event.service.clone(),
                event_kind: event.kind.clone(),
                message: event.message.clone(),
                buddy_label: self.active_buddy_label.clone(),
                voice_prompt: self.voice_prompt.clone(),
                base_pose: reaction.pose.clone(),
            };
            let _ = self.worker.submit_ambient_for_gen(req, now_ms, quip_gen);
            self.pending_llm_quip_gen = Some(quip_gen);
        } else {
            self.worker.cancel_pending_ambient();
        }
    }

    /// Records an external quip (`care` / `ask`) so a stale ambient rewrite cannot overwrite it.
    pub fn note_external_quip(&mut self, now_ms: u64) {
        self.active_quip_gen = self.active_quip_gen.wrapping_add(1);
        self.active_quip_shown_at_ms = Some(now_ms);
        self.pending_llm_quip_gen = None;
        self.worker.cancel_pending_ambient();
    }

    /// Clears the active bubble (`animate` / transient pose expiry) and drops pending rewrites.
    pub fn clear_active_quip(&mut self) {
        self.active_quip_gen = self.active_quip_gen.wrapping_add(1);
        self.active_quip_shown_at_ms = None;
        self.pending_llm_quip_gen = None;
        self.worker.cancel_pending_ambient();
    }

    fn invalidate_pending_rewrite(&mut self) {
        self.active_quip_gen = self.active_quip_gen.wrapping_add(1);
        self.pending_llm_quip_gen = None;
        self.worker.cancel_pending_ambient();
    }

    /// Polls for an ambient rewrite that still matches the active quip generation.
    pub fn poll_ambient_rewrite(
        &mut self,
        now_ms: u64,
        sleeping: bool,
    ) -> Option<AmbientLlmResult> {
        if self.kind != BrainKind::LocalLlm {
            return None;
        }
        let tagged = self.worker.poll_ambient_tagged(now_ms);
        if sleeping || self.worker.status().low_battery {
            return None;
        }
        let (result_gen, result) = tagged?;
        if self.pending_llm_quip_gen == Some(self.active_quip_gen)
            && result_gen == self.active_quip_gen
        {
            self.pending_llm_quip_gen = None;
            Some(result)
        } else {
            None
        }
    }

    /// Handles an interactive `buddy.ask` prompt via `LocalLlm` when loaded, seamlessly falling
    /// back to deterministic `code_ask` when weights are absent, degraded, or timed out.
    pub fn ask(
        &mut self,
        prompt: &str,
        workspace_context: Option<&Value>,
        available_biomes: &[String],
        available_buddies: &[String],
    ) -> BuddyAskResult {
        let seed = self.quip_seq;
        self.quip_seq = self.quip_seq.wrapping_add(1);

        let ctx = BuddyAskContext {
            buddy_id: self.active_buddy_id.clone(),
            buddy_label: self.active_buddy_label.clone(),
            voice_prompt: self.voice_prompt.clone(),
            quips: self.active_quips.clone(),
            available_biomes: resolve_available_biomes(available_biomes.iter().map(String::as_str)),
            available_buddies: available_buddies.to_vec(),
        };

        if self.kind == BrainKind::LocalLlm && self.worker.is_available_or_idle() {
            match self.ask_local_llm(prompt, workspace_context, &ctx, seed) {
                Ok(llm_res) => return llm_res,
                Err(reason) => {
                    eprintln!("owo-buddyd llm fallback: {reason}");
                    self.worker.record_fallback_reason(reason);
                }
            }
        }
        code_ask(prompt, workspace_context, &ctx, seed)
    }

    fn ask_local_llm(
        &mut self,
        prompt: &str,
        workspace_context: Option<&Value>,
        ctx: &BuddyAskContext,
        seed: u64,
    ) -> Result<BuddyAskResult, String> {
        let req = AskLlmRequest {
            prompt: prompt.to_owned(),
            workspace_context: workspace_context.cloned(),
            buddy_id: ctx.buddy_id.clone(),
            buddy_label: ctx.buddy_label.clone(),
            voice_prompt: self.voice_prompt.clone(),
            available_biomes: ctx.available_biomes.clone(),
            available_buddies: ctx.available_buddies.clone(),
        };
        let resp = self.worker.ask(req)?;
        let fallback_quip = ctx
            .quips
            .as_ref()
            .and_then(|q| pick_sanitized_quip(&q.react, seed))
            .unwrap_or_else(|| "on it!".to_owned());
        let (reply, pose, quip, action) = parse_and_validate_ask_json(
            &resp.raw_text,
            &ctx.available_biomes,
            workspace_context,
            &fallback_quip,
        )?;
        Ok(BuddyAskResult {
            reply,
            pose,
            quip,
            action,
            brain_used: "local_llm".to_owned(),
            latency_ms: resp.latency_ms,
        })
    }
}

/// Picks a deterministic, sanitized single-line `<= 40`-char quip from a `buddy.json` pool.
#[must_use]
pub fn pick_sanitized_quip(pool: &[String], seed: u64) -> Option<String> {
    if pool.is_empty() {
        return None;
    }
    let start = usize::try_from(seed % (pool.len() as u64)).unwrap_or(0);
    for offset in 0..pool.len() {
        let idx = (start + offset) % pool.len();
        if let Some(raw) = pool.get(idx) {
            if let Some(clean) = sanitize_quip(raw) {
                return Some(clean);
            }
        }
    }
    None
}

/// Fail-closed parser & validator for structured JSON emitted by `LocalLlm` during `buddy.ask`,
/// enforcing allowlists from `available_biomes` and optional `workspace_context` (`components`, `tiles`).
pub fn parse_and_validate_ask_json(
    raw: &str,
    available_biomes: &[String],
    workspace_context: Option<&Value>,
    fallback_quip: &str,
) -> Result<(String, String, String, Option<WorkspaceAction>), String> {
    let json_slice = extract_first_json_object(raw)
        .ok_or_else(|| "LLM output did not contain a JSON object".to_owned())?;
    let val: Value =
        serde_json::from_str(json_slice).map_err(|err| format!("invalid LLM JSON: {err}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "LLM JSON root must be an object".to_owned())?;

    let reply_raw = obj
        .get("reply")
        .and_then(Value::as_str)
        .ok_or_else(|| "LLM JSON missing string 'reply'".to_owned())?;
    let reply = sanitize_reply(reply_raw);
    if reply.is_empty() {
        return Err("LLM JSON 'reply' was empty after sanitization".to_owned());
    }

    let pose = obj
        .get("pose")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
        .filter(|p| VALID_POSES.contains(&p.as_str()))
        .unwrap_or_else(|| "reacting".to_owned());

    let quip = obj
        .get("quip")
        .and_then(Value::as_str)
        .and_then(sanitize_quip)
        .or_else(|| sanitize_quip(fallback_quip))
        .unwrap_or_else(|| "ready to help!".to_owned());

    let action = match obj.get("action") {
        None | Some(Value::Null) => None,
        Some(action_val) => serde_json::from_value::<WorkspaceAction>(action_val.clone())
            .ok()
            .and_then(|act| validate_workspace_action(act, available_biomes, workspace_context)),
    };

    Ok((reply, pose, quip, action))
}

fn is_biome_or_scheme_allowed(norm: &str, available_biomes: &[String]) -> bool {
    if norm.is_empty() {
        return false;
    }
    if available_biomes
        .iter()
        .any(|b| b.eq_ignore_ascii_case(norm))
    {
        return true;
    }
    let minimal_available = available_biomes
        .iter()
        .any(|b| b.eq_ignore_ascii_case(owo_packs::DEFAULT_BIOME_ID));
    minimal_available && owo_packs::builtin_color_scheme_by_id(norm).is_some()
}

/// Validates a parsed [`WorkspaceAction`] fail-closed against OwO allowlists and optional
/// `workspace_context` (`components` and `tiles`).
#[must_use]
pub fn validate_workspace_action(
    action: WorkspaceAction,
    available_biomes: &[String],
    workspace_context: Option<&Value>,
) -> Option<WorkspaceAction> {
    match action {
        WorkspaceAction::SetBiome { biome } => {
            let norm = biome.trim().to_ascii_lowercase();
            is_biome_or_scheme_allowed(&norm, available_biomes)
                .then_some(WorkspaceAction::SetBiome { biome: norm })
        }
        WorkspaceAction::SetMode { mode } => {
            // Translate legacy model-hallucinated `set_mode` fail-closed into an installed biome.
            let norm = mode.trim().to_ascii_lowercase();
            match norm.as_str() {
                "boring" => find_installed_minimal_biome(available_biomes)
                    .map(|biome| WorkspaceAction::SetBiome { biome }),
                "fun" => find_installed_pixel_biome(available_biomes)
                    .map(|biome| WorkspaceAction::SetBiome { biome }),
                _ => None,
            }
        }
        WorkspaceAction::SelectBuddy { buddy_id } => {
            let norm = buddy_id.trim().to_ascii_lowercase();
            is_valid_slug(&norm).then_some(WorkspaceAction::SelectBuddy { buddy_id: norm })
        }
        WorkspaceAction::Care { action } => {
            let norm = action.trim().to_ascii_lowercase();
            VALID_CARE_ACTIONS
                .contains(&norm.as_str())
                .then_some(WorkspaceAction::Care { action: norm })
        }
        WorkspaceAction::LaunchComponent { service_id } => {
            let norm = service_id.trim().to_ascii_lowercase();
            if norm.is_empty() {
                return None;
            }
            if let Some(components) = extract_context_components(workspace_context) {
                let matched = components
                    .into_iter()
                    .find(|c| matches_component_query(&norm, &c.service_id, &c.display_name))?;
                return Some(WorkspaceAction::LaunchComponent {
                    service_id: matched.service_id,
                });
            }
            // Fail closed when workspace_context omits `components`: allow only known first-party apps.
            let known = resolve_fallback_first_party_app(&norm)?;
            Some(WorkspaceAction::LaunchComponent {
                service_id: known.to_owned(),
            })
        }
        WorkspaceAction::UpsertTile {
            id,
            name,
            command,
            args,
            setup_commands,
            icon,
            set_as_default,
        } => {
            let clean_name = name.trim().to_owned();
            if clean_name.is_empty()
                || clean_name.len() > MAX_PRESET_NAME_LEN
                || contains_disallowed_control_chars(&clean_name)
            {
                return None;
            }
            let clean_id = match id {
                None => None,
                Some(raw) => {
                    let norm = raw.trim().to_ascii_lowercase();
                    if norm.is_empty() {
                        None
                    } else if is_valid_custom_preset_id(&norm) {
                        Some(norm)
                    } else {
                        return None;
                    }
                }
            };
            let clean_command = match command {
                None => None,
                Some(raw) => {
                    let trimmed = raw.trim().to_owned();
                    if trimmed.is_empty() {
                        None
                    } else if trimmed.len() > MAX_SETUP_CMD_LEN
                        || contains_disallowed_control_chars(&trimmed)
                    {
                        return None;
                    } else {
                        Some(trimmed)
                    }
                }
            };
            if args.len() > MAX_PRESET_ARGS {
                return None;
            }
            let mut clean_args = Vec::with_capacity(args.len());
            for arg in args {
                if arg.len() > MAX_SETUP_CMD_LEN || contains_disallowed_control_chars(&arg) {
                    return None;
                }
                clean_args.push(arg);
            }
            let mut clean_setup = Vec::new();
            for cmd in setup_commands {
                let trimmed = cmd.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed.len() > MAX_SETUP_CMD_LEN || contains_disallowed_control_chars(trimmed) {
                    return None;
                }
                clean_setup.push(trimmed.to_owned());
                if clean_setup.len() > MAX_PRESET_SETUP_COMMANDS {
                    return None;
                }
            }
            let clean_icon = match icon {
                None => None,
                Some(raw) => {
                    let norm = raw.trim().to_ascii_lowercase();
                    if norm.is_empty() {
                        None
                    } else if is_valid_preset_icon(&norm) {
                        Some(norm)
                    } else {
                        return None;
                    }
                }
            };
            if clean_command.is_none()
                && clean_args.is_empty()
                && clean_setup.is_empty()
                && clean_icon.is_none()
                && !set_as_default
            {
                return None;
            }
            Some(WorkspaceAction::UpsertTile {
                id: clean_id,
                name: clean_name,
                command: clean_command,
                args: clean_args,
                setup_commands: clean_setup,
                icon: clean_icon,
                set_as_default,
            })
        }
        WorkspaceAction::SetDefaultTile { tile_id } => {
            let norm = tile_id.trim().to_ascii_lowercase();
            if norm.is_empty() {
                return None;
            }
            if norm == "shell" {
                return Some(WorkspaceAction::SetDefaultTile {
                    tile_id: "shell".to_owned(),
                });
            }
            if let Some(tiles) = extract_context_tiles(workspace_context) {
                let found = tiles.iter().find(|t| {
                    t.id.eq_ignore_ascii_case(&norm) || t.name.eq_ignore_ascii_case(&norm)
                })?;
                return Some(WorkspaceAction::SetDefaultTile {
                    tile_id: found.id.clone(),
                });
            }
            is_valid_custom_preset_id(&norm)
                .then_some(WorkspaceAction::SetDefaultTile { tile_id: norm })
        }
        other @ (WorkspaceAction::OpenSettings
        | WorkspaceAction::ShowTickets
        | WorkspaceAction::ShowArtifacts
        | WorkspaceAction::NewSession) => Some(other),
    }
}

#[derive(Debug, Clone)]
struct ContextComponent {
    service_id: String,
    display_name: String,
}

#[derive(Debug, Clone)]
struct ContextTile {
    id: String,
    name: String,
}

fn extract_context_components(workspace_context: Option<&Value>) -> Option<Vec<ContextComponent>> {
    let arr = workspace_context?.get("components")?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str() {
            let sid = s.trim().to_ascii_lowercase();
            if owo_ctl::is_valid_service_id(&sid) {
                out.push(ContextComponent {
                    display_name: sid.clone(),
                    service_id: sid,
                });
            }
        } else if let Some(obj) = item.as_object() {
            let Some(sid) = obj
                .get("service_id")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| owo_ctl::is_valid_service_id(s))
            else {
                continue;
            };
            let display_name = obj
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&sid)
                .to_owned();
            out.push(ContextComponent {
                service_id: sid,
                display_name,
            });
        }
    }
    Some(out)
}

fn extract_context_tiles(workspace_context: Option<&Value>) -> Option<Vec<ContextTile>> {
    let ctx = workspace_context?;
    let arr = ctx
        .get("tiles")
        .or_else(|| ctx.get("presets"))?
        .as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str() {
            let id = s.trim().to_ascii_lowercase();
            if !id.is_empty() {
                out.push(ContextTile {
                    name: id.clone(),
                    id,
                });
            }
        } else if let Some(obj) = item.as_object() {
            let Some(id) = obj
                .get("id")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let name = obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&id)
                .to_owned();
            out.push(ContextTile { id, name });
        }
    }
    Some(out)
}

fn resolve_fallback_first_party_app(raw: &str) -> Option<&'static str> {
    let norm = raw.trim().to_ascii_lowercase();
    let stripped = norm
        .strip_prefix("owo-")
        .or_else(|| norm.strip_prefix("owo "))
        .unwrap_or(&norm)
        .trim();
    match stripped {
        "speak" => Some("speak"),
        "macros" => Some("macros"),
        "print" => Some("print"),
        "frame" => Some("frame"),
        "hw" | "hardware" => Some("hw"),
        "harness" => Some("harness"),
        _ => None,
    }
}

fn split_ascii_words(raw: &str) -> Vec<String> {
    raw.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

fn words_contain_phrase(words: &[&str], phrase: &str) -> bool {
    let needle = split_ascii_words(phrase);
    if needle.is_empty() || needle.len() > words.len() {
        return false;
    }
    words
        .windows(needle.len())
        .any(|win| win.iter().zip(needle.iter()).all(|(w, n)| *w == n.as_str()))
}

fn match_launch_component_intent(
    _lower: &str,
    words: &[&str],
    workspace_context: Option<&Value>,
) -> Option<(String, String)> {
    let has_strong_launch_verb = words.iter().any(|w| {
        matches!(
            *w,
            "launch" | "start" | "run" | "boot" | "spin" | "activate"
        )
    });
    let has_open_verb = words.contains(&"open");
    if !has_strong_launch_verb && !has_open_verb {
        return None;
    }
    // Never hijack core UI or session/tile creation prompts as component launches.
    if words.iter().any(|w| {
        matches!(
            *w,
            "tile"
                | "tiles"
                | "preset"
                | "presets"
                | "session"
                | "terminal"
                | "settings"
                | "tickets"
                | "artifacts"
        )
    }) {
        return None;
    }

    if let Some(components) = extract_context_components(workspace_context) {
        for comp in &components {
            let sid = comp.service_id.to_ascii_lowercase();
            let owo_prefixed = format!("owo-{sid}");
            let owo_spaced = format!("owo {sid}");
            let dname_words = split_ascii_words(&comp.display_name);
            let explicit_brand_match = words.contains(&owo_prefixed.as_str())
                || words_contain_phrase(words, &owo_spaced)
                || (dname_words.len() >= 2 && words_contain_phrase(words, &comp.display_name));
            let short_match = words.contains(&sid.as_str())
                || (!comp.display_name.is_empty()
                    && words_contain_phrase(words, &comp.display_name));
            if explicit_brand_match || (has_strong_launch_verb && short_match) {
                return Some((comp.service_id.clone(), comp.display_name.clone()));
            }
        }
        return None;
    }

    // Fallback when workspace_context.components was not provided (direct buddy.ask RPC):
    const KNOWN_APPS: &[(&str, &str)] = &[
        ("speak", "OwO Speak"),
        ("macros", "OwO Macros"),
        ("print", "OwO Print"),
        ("frame", "OwO Frame"),
    ];
    for &(sid, label) in KNOWN_APPS {
        let owo_prefixed = format!("owo-{sid}");
        let owo_spaced = format!("owo {sid}");
        if words.contains(&owo_prefixed.as_str())
            || words_contain_phrase(words, &owo_spaced)
            || (has_strong_launch_verb && words.contains(&sid))
        {
            return Some((sid.to_owned(), label.to_owned()));
        }
    }
    None
}

fn normalize_icon_synonym(raw: &str) -> Option<String> {
    let norm = raw.trim().to_ascii_lowercase();
    if is_valid_preset_icon(&norm) {
        return Some(norm);
    }
    let mapped = match norm.as_str() {
        "shell" | "term" | "code" | "console" | "cli" => "terminal",
        "wand" | "spark" | "assistant" | "ai" => "helper",
        "bot" | "robot" | "pet" | "agent" => "buddy",
        "dir" | "directory" | "workspace" => "folder",
        "file" | "doc" | "docs" | "log" | "logs" => "files",
        "issue" | "issues" | "task" | "tasks" => "ticket",
        "cog" | "settings" | "wrench" | "tool" | "tools" | "config" => "gear",
        "chip" | "cpu" | "hw" | "board" | "build" => "hardware",
        "macro" | "keyboard" | "key" | "keys" => "macros",
        "plugin" | "app" | "connect" | "socket" => "plug",
        _ => return None,
    };
    Some(mapped.to_owned())
}

#[derive(Debug, Clone)]
struct ParsedToken {
    text: String,
    quoted: bool,
}

fn tokenize_preserving_quotes(raw: &str) -> Vec<ParsedToken> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut current_quoted = false;
    let mut quote: Option<char> = None;
    for ch in raw.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            current_quoted = true;
        } else if ch.is_whitespace() || ch == ',' {
            if !current.is_empty() {
                tokens.push(ParsedToken {
                    text: std::mem::take(&mut current),
                    quoted: current_quoted,
                });
                current_quoted = false;
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(ParsedToken {
            text: current,
            quoted: current_quoted,
        });
    }
    tokens
}

fn strip_trailing_punct(tok: &ParsedToken) -> &str {
    if tok.quoted {
        tok.text.as_str()
    } else {
        tok.text.trim_end_matches(['.', '!', '?', ';'])
    }
}

fn split_tile_kv(tok: &ParsedToken) -> Option<(&str, &str)> {
    if tok.quoted {
        return None;
    }
    let text = strip_trailing_punct(tok);
    let (k, v) = text.split_once('=')?;
    match k.to_ascii_lowercase().as_str() {
        "name" | "title" | "command" | "cmd" | "script" | "setup" | "icon" | "default"
        | "set_as_default" => Some((k, v.trim())),
        _ => None,
    }
}

fn is_tile_clause_keyword(lower_tok: &str) -> bool {
    matches!(
        lower_tok,
        "script"
            | "command"
            | "cmd"
            | "run"
            | "running"
            | "exec"
            | "setup"
            | "icon"
            | "default"
            | "and"
            | "with"
            | "set"
            | "make"
            | "mark"
            | "as"
            | "to"
            | "use"
            | "using"
    )
}

fn is_default_tail_start(tokens: &[ParsedToken], idx: usize) -> bool {
    let Some(tok) = tokens.get(idx) else {
        return false;
    };
    if tok.quoted {
        return false;
    }
    let cur = strip_trailing_punct(tok).to_ascii_lowercase();
    if !matches!(cur.as_str(), "set" | "make" | "mark") {
        return false;
    }
    tokens.get(idx + 1).is_some_and(|next| {
        !next.quoted
            && matches!(
                strip_trailing_punct(next).to_ascii_lowercase().as_str(),
                "default" | "it" | "as" | "the"
            )
    })
}

fn match_upsert_tile_intent(
    raw_prompt: &str,
    lower: &str,
    words: &[&str],
    workspace_context: Option<&Value>,
) -> Option<WorkspaceAction> {
    let mentions_tile = words
        .iter()
        .any(|w| matches!(*w, "tile" | "tiles" | "preset" | "presets"));
    if !mentions_tile {
        return None;
    }
    let has_create_verb = words
        .iter()
        .any(|w| matches!(*w, "create" | "add" | "new" | "save"));
    let has_edit_verb = words
        .iter()
        .any(|w| matches!(*w, "edit" | "update" | "modify" | "change" | "make"));
    let has_tile_fields = words.iter().any(|w| {
        matches!(
            *w,
            "script" | "command" | "cmd" | "running" | "icon" | "setup"
        )
    }) || lower.contains("command=")
        || lower.contains("script=")
        || lower.contains("icon=")
        || lower.contains("setup=");

    if !has_create_verb && !has_edit_verb {
        return None;
    }
    // Pure "make/change default tile <id>" without create verbs or tile fields belongs to SetDefaultTile.
    if !has_create_verb && !has_tile_fields && words.contains(&"default") {
        return None;
    }

    let tokens = tokenize_preserving_quotes(raw_prompt);
    let mut name: Option<String> = None;
    let mut explicit_rename = false;
    let mut command: Option<String> = None;
    let mut setup_commands: Vec<String> = Vec::new();
    let mut icon: Option<String> = None;
    let mut set_as_default = false;

    let mut i = 0usize;
    while i < tokens.len() {
        let tok = &tokens[i];
        let text = strip_trailing_punct(tok);
        let tok_lower = text.to_ascii_lowercase();

        if let Some((k, val)) = split_tile_kv(tok) {
            match k.to_ascii_lowercase().as_str() {
                "name" | "title" if !val.is_empty() => {
                    name = Some(val.to_owned());
                    explicit_rename = true;
                }
                "command" | "cmd" | "script" if !val.is_empty() => command = Some(val.to_owned()),
                "setup" if !val.is_empty() => setup_commands.push(val.to_owned()),
                "icon" if !val.is_empty() => {
                    icon = Some(normalize_icon_synonym(val).unwrap_or_else(|| val.to_owned()));
                }
                "default" | "set_as_default" => {
                    set_as_default =
                        matches!(val.to_ascii_lowercase().as_str(), "true" | "1" | "yes");
                }
                _ => {}
            }
            i += 1;
            continue;
        }

        if !tok.quoted && tok_lower == "default" {
            let negated = i > 0
                && !tokens[i - 1].quoted
                && matches!(
                    strip_trailing_punct(&tokens[i - 1])
                        .to_ascii_lowercase()
                        .as_str(),
                    "not" | "no" | "non"
                );
            if !negated {
                set_as_default = true;
            }
            i += 1;
            continue;
        }

        if !tok.quoted
            && (matches!(tok_lower.as_str(), "named" | "called")
                || (matches!(tok_lower.as_str(), "tile" | "preset") && name.is_none()))
        {
            let mut j = i + 1;
            let mut renamed_here = matches!(tok_lower.as_str(), "named" | "called");
            if j < tokens.len()
                && !tokens[j].quoted
                && matches!(
                    strip_trailing_punct(&tokens[j])
                        .to_ascii_lowercase()
                        .as_str(),
                    "named" | "called"
                )
            {
                renamed_here = true;
                j += 1;
            }
            let mut parts = Vec::new();
            while j < tokens.len() {
                let cand_tok = &tokens[j];
                let candidate = strip_trailing_punct(cand_tok);
                let cand_lower = candidate.to_ascii_lowercase();
                if !cand_tok.quoted
                    && (split_tile_kv(cand_tok).is_some() || is_tile_clause_keyword(&cand_lower))
                {
                    break;
                }
                if !cand_tok.quoted
                    && matches!(cand_lower.as_str(), "the" | "a" | "an")
                    && parts.is_empty()
                {
                    j += 1;
                    continue;
                }
                parts.push(candidate.to_owned());
                j += 1;
            }
            if !parts.is_empty() {
                name = Some(parts.join(" "));
                explicit_rename = explicit_rename || renamed_here;
                i = j;
                continue;
            }
        }

        if !tok.quoted
            && matches!(
                tok_lower.as_str(),
                "script" | "command" | "cmd" | "running" | "run"
            )
        {
            let mut j = i + 1;
            let mut parts = Vec::new();
            while j < tokens.len() {
                let cand_tok = &tokens[j];
                let candidate = strip_trailing_punct(cand_tok);
                let cand_lower = candidate.to_ascii_lowercase();
                if !cand_tok.quoted {
                    if split_tile_kv(cand_tok).is_some()
                        || matches!(
                            cand_lower.as_str(),
                            "icon" | "setup" | "and" | "with" | "default"
                        )
                        || (!parts.is_empty() && is_default_tail_start(&tokens, j))
                    {
                        break;
                    }
                    if parts.is_empty() && matches!(cand_lower.as_str(), "to" | "is" | "as") {
                        j += 1;
                        continue;
                    }
                }
                parts.push(candidate.to_owned());
                j += 1;
            }
            if !parts.is_empty() {
                command = Some(parts.join(" "));
                i = j;
                continue;
            }
        }

        if !tok.quoted && tok_lower == "setup" {
            let mut j = i + 1;
            let mut parts = Vec::new();
            while j < tokens.len() {
                let cand_tok = &tokens[j];
                let candidate = strip_trailing_punct(cand_tok);
                let cand_lower = candidate.to_ascii_lowercase();
                if !cand_tok.quoted
                    && (split_tile_kv(cand_tok).is_some()
                        || matches!(
                            cand_lower.as_str(),
                            "icon" | "command" | "cmd" | "script" | "and" | "with" | "default"
                        )
                        || (!parts.is_empty() && is_default_tail_start(&tokens, j)))
                {
                    break;
                }
                parts.push(candidate.to_owned());
                j += 1;
            }
            if !parts.is_empty() {
                setup_commands.push(parts.join(" "));
                i = j;
                continue;
            }
        }

        if !tok.quoted && tok_lower == "icon" {
            let next_tok = tokens.get(i + 1);
            let next_opt = next_tok.map(strip_trailing_punct);
            let next_lower = next_opt.map(str::to_ascii_lowercase);
            let (val, advance) = match (next_tok, next_lower.as_deref()) {
                (Some(t), Some("to" | "as" | "is")) if !t.quoted => {
                    (tokens.get(i + 2).map(strip_trailing_punct), 3)
                }
                (Some(t), Some(w))
                    if t.quoted || (!is_tile_clause_keyword(w) && split_tile_kv(t).is_none()) =>
                {
                    (next_opt, 2)
                }
                _ => (None, 1),
            };
            if let Some(icon_raw) = val.filter(|s| !s.is_empty()) {
                icon =
                    Some(normalize_icon_synonym(icon_raw).unwrap_or_else(|| icon_raw.to_owned()));
                i += advance;
                continue;
            }
            // Handle "<icon_name> icon" phrasing (e.g. "use gear icon").
            if i > 0 {
                let prev = strip_trailing_punct(&tokens[i - 1]);
                if let Some(mapped) = normalize_icon_synonym(prev) {
                    icon = Some(mapped);
                }
            }
        }

        i += 1;
    }

    let raw_name = name?;
    let matched_existing = extract_context_tiles(workspace_context).and_then(|tiles| {
        tiles.into_iter().find(|t| {
            t.id.eq_ignore_ascii_case(&raw_name) || t.name.eq_ignore_ascii_case(&raw_name)
        })
    });
    let (id, final_name) = match matched_existing {
        Some(existing) => {
            let kept_name = if explicit_rename {
                raw_name
            } else {
                existing.name
            };
            (Some(existing.id), kept_name)
        }
        None => (None, raw_name),
    };
    let action = WorkspaceAction::UpsertTile {
        id,
        name: final_name,
        command,
        args: Vec::new(),
        setup_commands,
        icon,
        set_as_default,
    };
    validate_workspace_action(action, &[], workspace_context)
}

fn match_set_default_tile_intent(
    _lower: &str,
    words: &[&str],
    workspace_context: Option<&Value>,
) -> Option<String> {
    let mentions_tile = words.iter().any(|w| matches!(*w, "tile" | "preset"));
    let mentions_default = words.contains(&"default");
    if !mentions_tile || !mentions_default {
        return None;
    }
    if words.iter().any(|w| {
        matches!(
            *w,
            "create" | "add" | "new" | "edit" | "update" | "script" | "command" | "icon"
        )
    }) {
        return None;
    }
    if words.contains(&"shell") {
        return Some("shell".to_owned());
    }
    if let Some(tiles) = extract_context_tiles(workspace_context) {
        for tile in &tiles {
            let id_l = tile.id.to_ascii_lowercase();
            if words.contains(&id_l.as_str()) || words_contain_phrase(words, &tile.name) {
                return Some(tile.id.clone());
            }
        }
        return None;
    }
    // Extract target slug after "to" or before "default" when context tiles are absent.
    let stop: &[&str] = &[
        "set", "make", "mark", "change", "switch", "the", "my", "default", "tile", "preset", "to",
        "as", "please",
    ];
    let candidate = words
        .iter()
        .copied()
        .find(|w| !stop.contains(w) && is_valid_custom_preset_id(w))?;
    Some(candidate.to_owned())
}

fn extract_first_json_object(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut escaped = false;
    for (rel_idx, ch) in raw[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    let end = start + rel_idx + ch.len_utf8();
                    return Some(&raw[start..end]);
                }
            }
            _ => {}
        }
    }
    None
}

fn match_mode_intent(lower: &str, words: &[&str]) -> Option<&'static str> {
    let mentions_mode = words.contains(&"mode")
        || words.contains(&"theme")
        || words.contains(&"minimal")
        || lower.contains("distraction")
        || lower.contains("hide buddy")
        || lower.contains("bring buddy")
        || lower.contains("go boring")
        || lower.contains("go fun");
    if !mentions_mode {
        return None;
    }
    if words
        .iter()
        .any(|w| matches_fuzzy(w, &["boring", "focus", "quiet", "clean"]))
        || words.contains(&"minimal")
        || lower.contains("hide buddy")
        || lower.contains("distraction free")
    {
        return Some("minimal");
    }
    if words
        .iter()
        .any(|w| matches_fuzzy(w, &["fun", "playful", "pixel"]))
        || lower.contains("bring buddy")
    {
        return Some("pixel");
    }
    None
}

fn match_biome_intent(lower: &str, words: &[&str], available_biomes: &[String]) -> Option<String> {
    // Check explicit/dynamic loaded biomes first by exact slug match.
    for biome in available_biomes {
        let b_lower = biome.to_ascii_lowercase();
        let spaced = b_lower.replace('-', " ");
        if lower.contains(&b_lower) || lower.contains(&spaced) {
            return Some(b_lower);
        }
    }

    // When Biome #1 (`minimal`) is installed, also recognize its 5 built-in color scheme presets.
    if available_biomes
        .iter()
        .any(|b| b.eq_ignore_ascii_case(owo_packs::DEFAULT_BIOME_ID))
    {
        for scheme in owo_packs::builtin_color_schemes() {
            let s_lower = scheme.id.to_ascii_lowercase();
            let spaced = s_lower.replace('-', " ");
            if lower.contains(&s_lower) || lower.contains(&spaced) {
                return Some(s_lower);
            }
        }
    }

    const BIOME_SYNONYMS: &[(&str, &[&str])] = &[
        (
            "halloween",
            &[
                "halloween",
                "spooky",
                "spoky",
                "scary",
                "pumpkin",
                "ghost",
                "witch",
                "haunted",
                "goth",
            ],
        ),
        (
            "space",
            &[
                "space",
                "cosmic",
                "stars",
                "galaxy",
                "nebula",
                "orbit",
                "astronaut",
            ],
        ),
        (
            "ancient-temple",
            &["temple", "ancient", "ruins", "brazier", "stone", "torch"],
        ),
        (
            "christmas",
            &[
                "christmas",
                "xmas",
                "holiday",
                "winter",
                "snow",
                "festive",
                "santa",
            ],
        ),
        (
            "cozy-studio",
            &["cozy", "warm", "cabin", "lofi", "lo-fi", "amber"],
        ),
        (
            "high-contrast",
            &["high-contrast", "contrast", "wcag", "accessible", "hc"],
        ),
        (
            "deep-ocean",
            &[
                "ocean",
                "sea",
                "underwater",
                "aquarium",
                "reef",
                "aqua",
                "deep",
            ],
        ),
        (
            "sakura-shrine",
            &[
                "sakura", "cherry", "blossom", "shrine", "pink", "zen", "japan",
            ],
        ),
        (
            "cyber-arcade",
            &["cyber", "arcade", "neon", "retro", "synthwave", "cyberpunk"],
        ),
        (
            "enchanted-forest",
            &["forest", "woods", "nature", "moss", "enchanted", "trees"],
        ),
        (
            "fourth-of-july",
            &["july", "fourth", "4th", "fireworks", "patriotic"],
        ),
    ];

    for (biome_id, synonyms) in BIOME_SYNONYMS {
        if !is_biome_or_scheme_allowed(biome_id, available_biomes) {
            continue;
        }
        if words.iter().any(|w| matches_fuzzy(w, synonyms)) {
            return Some((*biome_id).to_owned());
        }
    }

    // Fuzzy match against dynamic biome IDs when user mentions theme/biome/vibe.
    if words
        .iter()
        .any(|w| matches_fuzzy(w, &["biome", "theme", "vibe", "background", "room"]))
    {
        for biome in available_biomes {
            let b_lower = biome.to_ascii_lowercase();
            for part in b_lower.split('-') {
                // Skip generic style tokens (`clean`, `dark`, `light`) so "clean theme" routes
                // to the default minimal biome (`slate-dark`) instead of hijacking `nord-clean`.
                if matches!(part, "clean" | "dark" | "light") {
                    continue;
                }
                if part.len() >= 4 && words.iter().any(|w| levenshtein(w, part) <= 2) {
                    return Some(b_lower);
                }
            }
        }
    }
    None
}

fn match_select_buddy_intent(
    lower: &str,
    words: &[&str],
    available_buddies: &[String],
) -> Option<String> {
    let asks_switch = words.iter().any(|w| {
        matches!(
            *w,
            "buddy" | "switch" | "select" | "pick" | "summon" | "swap" | "choose" | "companion"
        )
    }) || lower.contains("use ");
    if !asks_switch {
        return None;
    }
    for bid in available_buddies {
        let norm = bid.to_ascii_lowercase();
        if words.iter().any(|w| *w == norm) {
            return Some(norm);
        }
    }
    for &bid in KNOWN_BUDDIES {
        if words.contains(&bid) {
            return Some(bid.to_owned());
        }
    }
    None
}

fn match_care_intent(words: &[&str]) -> Option<&'static str> {
    if words
        .iter()
        .any(|w| matches!(*w, "pet" | "pat" | "boop" | "scratch"))
    {
        return Some("pet");
    }
    if words
        .iter()
        .any(|w| matches!(*w, "feed" | "snack" | "treat" | "food" | "hungry" | "eat"))
    {
        return Some("feed");
    }
    if words
        .iter()
        .any(|w| matches!(*w, "nap" | "sleep" | "snooze" | "bedtime" | "rest"))
    {
        return Some("nap");
    }
    if words
        .iter()
        .any(|w| matches!(*w, "wake" | "awake" | "morning"))
    {
        return Some("wake");
    }
    if words
        .iter()
        .any(|w| matches!(*w, "play" | "playtime" | "minigame"))
    {
        return Some("play");
    }
    None
}

fn match_workspace_ui_intent(
    lower: &str,
    words: &[&str],
    buddy_name: &str,
) -> Option<(WorkspaceAction, String, &'static str)> {
    if words
        .iter()
        .any(|w| matches_fuzzy(w, &["settings", "preferences", "config", "configure"]))
    {
        return Some((
            WorkspaceAction::OpenSettings,
            format!("{buddy_name}: Opening workspace settings."),
            "opening settings!",
        ));
    }
    if words
        .iter()
        .any(|w| matches_fuzzy(w, &["tickets", "issues", "backlog", "tasks"]))
    {
        return Some((
            WorkspaceAction::ShowTickets,
            format!("{buddy_name}: Pulling up your tickets board."),
            "showing tickets!",
        ));
    }
    if words
        .iter()
        .any(|w| matches_fuzzy(w, &["artifacts", "reports", "plans"]))
    {
        return Some((
            WorkspaceAction::ShowArtifacts,
            format!("{buddy_name}: Opening your artifacts drawer."),
            "showing artifacts!",
        ));
    }
    if lower.contains("new session")
        || lower.contains("new terminal")
        || lower.contains("new tab")
        || lower.contains("open terminal")
        || lower.contains("spawn shell")
    {
        return Some((
            WorkspaceAction::NewSession,
            format!("{buddy_name}: Starting a fresh terminal session!"),
            "fresh terminal ready!",
        ));
    }
    None
}

fn matches_fuzzy(word: &str, candidates: &[&str]) -> bool {
    const STOP_WORDS: &[&str] = &[
        "switch", "change", "select", "please", "make", "this", "that", "with", "from", "into",
        "open", "show", "mode", "buddy", "theme", "biome", "start", "turn",
    ];
    for &cand in candidates {
        if word == cand {
            return true;
        }
        if STOP_WORDS.contains(&word) {
            continue;
        }
        // Allow edit distance <= 1 for 5..6 char words (e.g. "spoky" -> "spooky") and <= 2 for >= 7 char words.
        let w_len = word.chars().count();
        let c_len = cand.chars().count();
        let max_dist = if w_len >= 7 && c_len >= 7 {
            2
        } else if w_len >= 5 && c_len >= 5 {
            1
        } else {
            0
        };
        if max_dist > 0 && levenshtein(word, cand) <= max_dist {
            return true;
        }
    }
    false
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    if a_chars.is_empty() {
        return b_chars.len();
    }
    if b_chars.is_empty() {
        return a_chars.len();
    }
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0usize; b_chars.len() + 1];
    for (i, &ac) in a_chars.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b_chars.iter().enumerate() {
            let cost = usize::from(ac != bc);
            let del = prev[j + 1] + 1;
            let ins = curr[j] + 1;
            let sub = prev[j] + cost;
            curr[j + 1] = del.min(ins).min(sub);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b_chars.len()]
}

fn is_valid_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_brain_never_emits_uninstalled_biome_from_synonyms() {
        let ctx_empty = BuddyAskContext {
            buddy_id: "pincer".to_owned(),
            buddy_label: "Pincer".to_owned(),
            available_biomes: Vec::new(),
            available_buddies: vec!["pincer".to_owned()],
            ..BuddyAskContext::default()
        };
        let reply = code_ask("make it spooky halloween", None, &ctx_empty, 1);
        assert_eq!(
            reply.action, None,
            "code_ask must not emit SetBiome when no biome packs are installed"
        );

        let ctx_installed = BuddyAskContext {
            available_biomes: vec!["halloween".to_owned()],
            ..ctx_empty
        };
        let installed_reply = code_ask("make it spooky halloween", None, &ctx_installed, 1);
        assert_eq!(
            installed_reply.action,
            Some(WorkspaceAction::SetBiome {
                biome: "halloween".to_owned()
            })
        );
    }

    #[test]
    fn code_brain_mode_intent_does_not_hijack_nominal_or_specific_biomes() {
        let ctx = BuddyAskContext {
            buddy_id: "pincer".to_owned(),
            buddy_label: "Pincer".to_owned(),
            available_biomes: vec![
                "ancient-temple".to_owned(),
                "halloween".to_owned(),
                "nord-clean".to_owned(),
                "slate-dark".to_owned(),
            ],
            available_buddies: vec!["pincer".to_owned()],
            ..BuddyAskContext::default()
        };
        assert_eq!(
            code_ask("are all systems nominal?", None, &ctx, 1).action,
            None,
            "ordinary word 'nominal' must not fuzzy-match minimal mode"
        );
        assert_eq!(
            code_ask("fun spooky theme", None, &ctx, 1).action,
            Some(WorkspaceAction::SetBiome {
                biome: "halloween".to_owned()
            }),
            "specific biome synonym 'spooky' must win over generic 'fun' style"
        );
        assert_eq!(
            code_ask("clean theme", None, &ctx, 1).action,
            Some(WorkspaceAction::SetBiome {
                biome: "slate-dark".to_owned()
            }),
            "'clean theme' must pick default minimal biome slate-dark"
        );
        assert_eq!(
            code_ask("switch to nord-clean", None, &ctx, 1).action,
            Some(WorkspaceAction::SetBiome {
                biome: "nord-clean".to_owned()
            }),
            "explicit slug 'nord-clean' must resolve to nord-clean"
        );
    }

    #[test]
    fn parse_and_validate_ask_json_rejects_adversarial_payloads() {
        let biomes = vec!["halloween".to_owned(), "slate-dark".to_owned()];
        let nested = r#"noise {"reply":"ok","pose":"happy","quip":"hi","action":{"type":"set_biome","biome":"halloween"},"extra":{"nested":{"brace":"}"}}} trailing"#;
        let parsed = parse_and_validate_ask_json(nested, &biomes, None, "fallback");
        assert!(parsed.is_ok(), "nested braces inside strings must parse");

        let escaped = r#"{"reply":"say \"hello\"","pose":"cozy","quip":"ok","action":null}"#;
        let escaped_parsed = parse_and_validate_ask_json(escaped, &biomes, None, "fallback");
        assert!(escaped_parsed.is_ok(), "escaped quotes must parse");

        let oversized = format!(
            "{{\"reply\":\"{}\",\"pose\":\"cozy\",\"quip\":\"ok\",\"action\":null}}",
            "x".repeat(400)
        );
        let oversized_parsed = parse_and_validate_ask_json(&oversized, &biomes, None, "fallback");
        assert!(oversized_parsed.is_ok());
        if let Ok((reply, _, _, _)) = oversized_parsed {
            assert!(reply.chars().count() <= crate::llm_worker::MAX_REPLY_CHARS);
        }

        let control =
            "{\"reply\":\"bad\\u0007reply\",\"pose\":\"cozy\",\"quip\":\"ok\",\"action\":null}";
        let control_parsed = parse_and_validate_ask_json(control, &biomes, None, "fallback");
        if let Ok((reply, _, quip, _)) = control_parsed {
            assert!(!reply.chars().any(char::is_control));
            assert!(!quip.chars().any(char::is_control));
        }

        let uninstalled = r#"{"reply":"nope","pose":"cozy","quip":"ok","action":{"type":"set_biome","biome":"not-installed"}}"#;
        let uninstalled_parsed =
            parse_and_validate_ask_json(uninstalled, &biomes, None, "fallback");
        assert!(uninstalled_parsed.is_ok());
        if let Ok(parsed) = uninstalled_parsed {
            assert_eq!(parsed.3, None);
        }

        assert!(extract_first_json_object("no braces here").is_none());
        assert!(parse_and_validate_ask_json("[]", &biomes, None, "fallback").is_err());
        assert!(
            parse_and_validate_ask_json(r#"{"pose":"cozy"}"#, &biomes, None, "fallback").is_err()
        );
    }

    #[test]
    fn seeded_interleaved_buddy_brain_state_transitions_preserve_all_invariants() {
        let mut brain = BuddyBrain::new(BrainKind::LocalLlm);
        brain.set_quip_min_dwell_ms(4_000);
        let mut seed = 0xC0FFEE_u64;
        let kinds = [
            "build_green",
            "error",
            "mux.output_error",
            "unknown.custom.event",
        ];
        for step in 0..64 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let now_ms = 10_000 + step * 250;
            match seed % 6 {
                0 => {
                    let kind = kinds[(seed as usize) % kinds.len()];
                    let observed = brain.observe_event(&BrainEvent::new("owod", kind), now_ms);
                    assert!(observed.is_ok());
                    if kind == "unknown.custom.event" {
                        assert!(observed.ok().flatten().is_none());
                    }
                }
                1 => brain.note_external_quip(now_ms),
                2 => brain.clear_active_quip(),
                3 => {
                    let _ = brain.poll_ambient_rewrite(now_ms, seed & 1 == 0);
                }
                4 => {
                    let next = if seed & 1 == 0 {
                        BrainKind::Code
                    } else {
                        BrainKind::LocalLlm
                    };
                    brain.set_kind(next);
                    if next != BrainKind::LocalLlm {
                        assert!(!brain.model_loaded());
                    }
                }
                _ => {
                    let cycle = brain.observe_event(
                        &BrainEvent::new("owod", "build_green").with_reaction_depth(1),
                        now_ms,
                    );
                    assert!(cycle.is_err());
                }
            }
            if brain.kind() != BrainKind::LocalLlm {
                assert!(!brain.has_pending_ambient());
            }
        }
        let self_log = brain.observe_event(&BrainEvent::new("buddy", "build_green"), 30_000);
        assert!(self_log.is_ok());
        assert!(self_log.ok().flatten().is_none());
        assert!(brain.suppressed_self_logs() >= 1);
    }
}
