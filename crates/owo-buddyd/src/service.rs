//! Core `owo-buddyd` (`service_id = "buddy"`) service orchestrator, `AbilityManifest`,
//! `< 4 KiB` bounded `StateTable` projections, `stream.open` `shm` mini-game frame streaming,
//! clean shutdown WAL checkpoint, and outbound-only `owod.sock` runner.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use owo_ctl::operate::{IdempotencyDecision, IdempotencyReservation};
use owo_ctl::{
    resolve_stream_fd_kind, write_frame, AbilityManifest, AudioCmd, Clock, CommandSpec, DaemonHost,
    DaemonSessionState, DaemonStepError, Envelope, ErrorCode, EventEmitParams, EventSpec,
    FdPollerWaker, ForwardedServiceCall, HelloParams, HostEvent, MacroLayerSpec, MacroLayerTrigger,
    PeerAuthPolicy, PendingStreamOpen, ReactorOptions, ReactorStep, RegisterParams, RiskTier,
    ServiceCallParams, ShmRegion, StatePublishParams, StepAction, StreamFdKind, SummaryState,
    SyncStep, UptimeClock, FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS, MAX_STATE_PAYLOAD_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::audio::{AudioController, AudioStatus};
use crate::brain::{
    resolve_available_biomes, BrainEvent, BrainKind, BuddyBrain, BuddyReaction, BUDDY_SERVICE_ID,
};
use crate::care::{CareAction, TamagotchiStats, DECAY_INTERVAL_MS, NAP_RECHARGE_INTERVAL_MS};
use crate::db::{BuddyDb, BuddyProfileRow, NewLedgerEntry, BUDDY_DB_FILENAME};
use crate::error::BuddyError;
use crate::hw_push::{
    parse_hw_display_state_delta, BuddyHwView, HwDisplayPusher, HwDisplayStateDelta, HwIntent,
    HwPushStatus, HwReply, OledBiomePalette,
};
use crate::llm_worker::{InferenceDevice, LlmBackend, MODELS_SUBDIR};
use crate::minigame::{
    create_minigame, MiniGame, MiniGameFrame, MiniGameInput, MiniGameStepOutcome, CRABBY_JUMP_ID,
};
use crate::props::{parse_prop_trigger_event, PropFsm, PropStateSnapshot, PropTransition};
use crate::watcher::{FsEventSource, ManualFsEventSource, PackIndexSnapshot, PackWatcher};

/// Retained `StateTable` key carrying the bounded `< 4 KiB` ambient buddy snapshot.
pub const STATE_KEY_AMBIENT: &str = "buddy.ambient";

/// Retained `StateTable` key carrying monotonic `pack_rev` and BLAKE3 asset index summary.
pub const STATE_KEY_PACK_INDEX: &str = "buddy.pack_index";

/// Retained `StateTable` key signaling active mini-game state (triggers `OwO Macros` `minigame` layer).
pub const STATE_KEY_MINIGAME: &str = "buddy.minigame";

/// Event topic emitted on `owod` for opt-in cross-surface [`AudioCmd`] cues.
pub const EVENT_TOPIC_AUDIO_CMD: &str = "buddy.audio.cmd";

/// Event topic emitted on `owod` whenever `pack_rev` advances monotonically.
pub const EVENT_TOPIC_PACK_UPDATED: &str = "buddy.pack.updated";

/// Default fallback buddy ID used when `~/.owo/buddy/global/buddies/` has no loaded buddies.
pub const FALLBACK_BUDDY_ID: &str = "owo_bot";

/// Upper bound on concurrently attached `stream.open` `shm` viewer mappings.
pub const MAX_SHM_STREAMS: usize = 16;

/// Fixed 30 Hz mini-game simulation step interval (`33 ms`).
const MINIGAME_STEP_MS: u64 = 33;

/// Duration before transient care/animate reactions auto-revert to `cozy` / `typing`.
const TRANSIENT_POSE_DURATION_MS: u64 = 2_500;

/// Config key for the minimum time a shown quip (with its pose and marker) stays on screen.
pub const CONFIG_KEY_QUIP_MIN_DWELL_MS: &str = "buddy.quip_min_dwell_ms";

/// Default [`CONFIG_KEY_QUIP_MIN_DWELL_MS`] (`8 s`).
pub const DEFAULT_QUIP_MIN_DWELL_MS: u64 = 8_000;

/// Accepted range for [`CONFIG_KEY_QUIP_MIN_DWELL_MS`].
const QUIP_MIN_DWELL_RANGE_MS: std::ops::RangeInclusive<u64> = 1_000..=60_000;

/// Hold window for the `CrabbyJump` `GAME OVER` banner before releasing Tier 2 -> Tier 1.
const MINIGAME_GAME_OVER_HOLD_MS: u64 = 3_000;

/// Maximum accepted `buddy.ask` prompt length in Unicode scalar characters.
const MAX_ASK_PROMPT_CHARS: usize = 1_000;

/// Reason why the live `owo-buddyd` daemon loop exited cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonExitReason {
    HubDraining,
    ShutdownSignal,
    HubDisconnected,
}

/// Configuration for initializing a [`BuddyService`].
#[derive(Debug, Clone)]
pub struct BuddyServiceConfig {
    pub buddy_root: PathBuf,
    /// Deprecated compatibility field retained until Wave B3 removes remaining test assignments;
    /// ignored by `BuddyService`.
    #[doc(hidden)]
    pub display_mode: String,
    pub buddy_enabled: bool,
    pub display_audio: bool,
    pub display_biome: String,
    pub display_color_scheme: String,
    pub display_custom_palette: Option<Value>,
    pub initial_brain: BrainKind,
    pub active_buddy_id: Option<String>,
    pub owner_pid: i32,
    pub owner_pidversion: i32,
}

impl BuddyServiceConfig {
    #[must_use]
    pub fn new(buddy_root: PathBuf) -> Self {
        let pid = i32::try_from(std::process::id()).unwrap_or(1).max(1);
        Self {
            buddy_root,
            display_mode: String::new(),
            buddy_enabled: false,
            display_audio: false,
            display_biome: owo_packs::DEFAULT_BIOME_ID.to_owned(),
            display_color_scheme: owo_packs::DEFAULT_COLOR_SCHEME_ID.to_owned(),
            display_custom_palette: None,
            initial_brain: BrainKind::Code,
            active_buddy_id: None,
            owner_pid: pid,
            owner_pidversion: 1,
        }
    }
}

/// Compact resolved biome palette published by `BuddyService` (`buddy.status` & `buddy.ambient`)
/// so `OwO Buddy.app` Studio themes chrome identically for custom user packs and canonical biomes
/// without holding `PackIndexSnapshot.biomes` in-process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedBiomePalette {
    pub id: String,
    pub label: String,
    pub bg_rgb: [u8; 3],
    pub panel_rgb: [u8; 3],
    pub track_rgb: [u8; 3],
    pub border_rgb: [u8; 3],
    pub accent_rgb: [u8; 3],
    pub accent2_rgb: [u8; 3],
    pub warn_rgb: [u8; 3],
    pub err_rgb: [u8; 3],
    pub text_rgb: [u8; 3],
    pub dim_rgb: [u8; 3],
}

impl PublishedBiomePalette {
    #[must_use]
    pub fn from_descriptor(desc: &owo_packs::BiomeDescriptor) -> Self {
        let p = &desc.palette;
        let to_arr = |c: owo_packs::Rgba8| [c.r, c.g, c.b];
        Self {
            id: desc.id.clone(),
            label: desc.name.to_ascii_uppercase(),
            bg_rgb: to_arr(p.bg),
            panel_rgb: to_arr(p.panel),
            track_rgb: to_arr(p.panel2),
            border_rgb: to_arr(p.border),
            accent_rgb: to_arr(p.accent),
            accent2_rgb: to_arr(p.accent2),
            warn_rgb: to_arr(p.warn),
            err_rgb: to_arr(p.err),
            text_rgb: to_arr(p.text),
            dim_rgb: to_arr(p.muted),
        }
    }
}

/// Bounded `< 4 KiB` ambient `StateTable` projection (`STATE_KEY_AMBIENT`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmbientBuddyState {
    pub pack_rev: u64,
    pub index_blake3: String,
    pub display_biome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_color_scheme: Option<String>,
    pub buddy_enabled: bool,
    #[serde(default)]
    pub habitat_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_biome_palette: Option<PublishedBiomePalette>,
    pub active_buddy_id: String,
    pub active_buddy_label: String,
    pub pose: String,
    pub animation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quip: Option<String>,
    pub brain: BrainKind,
    pub model_loaded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    pub inference_device: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_latency_ms: Option<u64>,
    pub stats: TamagotchiStats,
    #[serde(default)]
    pub hearts: u8,
    pub sleeping: bool,
    pub audio_muted: bool,
    pub hw_display_active: bool,
    pub minigame_active: bool,
    pub prop_states: Vec<PropStateSnapshot>,
}

/// Bounded `< 4 KiB` pack-index projection (`STATE_KEY_PACK_INDEX`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackIndexSummary {
    pub pack_rev: u64,
    pub index_blake3: String,
    pub buddy_ids: Vec<String>,
    pub prop_ids: Vec<String>,
    pub biome_ids: Vec<String>,
    pub gear_count: usize,
    pub audio_pack_count: usize,
    pub asset_count: usize,
    pub lkg_fallback_count: u64,
    pub notice_count: usize,
}

/// Bounded `buddy.minigame` state payload triggering `OwO Macros` `minigame` context layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MiniGameStateProjection {
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_id: Option<String>,
    pub score: u64,
    pub high_score: u64,
    pub tick: u64,
    pub shm_seq: u64,
}

/// Full status snapshot returned by `buddy.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuddyStatusResult {
    pub service_id: String,
    pub version: String,
    pub buddy_enabled: bool,
    pub display_biome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_color_scheme: Option<String>,
    #[serde(default)]
    pub habitat_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_biome_palette: Option<PublishedBiomePalette>,
    pub active_buddy_id: String,
    pub brain: BrainKind,
    pub model_loaded: bool,
    pub model_name: Option<String>,
    pub inference_device: String,
    pub fallback_reason: Option<String>,
    pub last_latency_ms: Option<u64>,
    pub suppressed_self_logs: u64,
    pub rejected_cycles: u64,
    pub pack_index: PackIndexSummary,
    pub stats: TamagotchiStats,
    #[serde(default)]
    pub hearts: u8,
    pub audio: AudioStatus,
    pub hw: HwPushStatus,
    pub minigame: MiniGameStateProjection,
    pub props: Vec<PropStateSnapshot>,
}

/// Side effects produced by a [`BuddyService`] action, tick, or event for emission to `owod`.
#[derive(Debug, Clone, Default)]
pub struct BuddyEffects {
    pub state_dirty: bool,
    pub pack_updated: bool,
    pub audio_cmds: Vec<AudioCmd>,
    pub hw_calls: Vec<HwIntent>,
    pub config_set_entries: Vec<(String, Value)>,
    pub hub_draining: bool,
    pub refresh_config: bool,
}

/// Combined response + side effects returned by [`BuddyService::dispatch_action`].
#[derive(Debug, Clone)]
pub struct BuddyActionOutcome {
    pub result: Map<String, Value>,
    pub effects: BuddyEffects,
}

/// Builds the canonical `AbilityManifest` advertised by `owo-buddyd` (`service_id = "buddy"`).
#[must_use]
pub fn build_ability_manifest() -> AbilityManifest {
    let empty_obj = || {
        let mut m = Map::new();
        m.insert("type".into(), Value::String("object".into()));
        m
    };
    let cmd = |action: &str, desc: &str, risk: RiskTier, idempotent: bool| CommandSpec {
        name: format!("{BUDDY_SERVICE_ID}.{action}"),
        description: desc.to_owned(),
        input_schema: empty_obj(),
        output_schema: empty_obj(),
        risk_tier: risk,
        requires_approval: false,
        async_job: false,
        idempotent,
        deprecated: false,
        since_version: Some("2.0.0".to_owned()),
        reversibility: None,
        extra: Map::new(),
    };

    AbilityManifest {
        commands: vec![
            cmd(
                "status",
                "Return buddy status, pack_rev, BLAKE3 index summary, brain, stats, props, audio, and HW push gating.",
                RiskTier::ReadOnly,
                true,
            ),
            cmd(
                "animate",
                "Trigger any named buddy animation slug with graceful fallback -> idle -> first resolution.",
                RiskTier::Write,
                false,
            ),
            cmd(
                "set_brain",
                "Switch active BuddyBrain cleanly across code | local_llm | off.",
                RiskTier::Write,
                true,
            ),
            cmd(
                "care",
                "Apply a non-punishing soft-floor Tamagotchi care action (pet | feed | play | nap | wake).",
                RiskTier::Write,
                false,
            ),
            cmd(
                "prop_event",
                "Deliver a declarative prop FSM trigger event (e.g., double_tap on temple-brazier).",
                RiskTier::Write,
                false,
            ),
            cmd(
                "minigame_start",
                "Start a compiled Rust mini-game (e.g., crabby-jump) and activate shm / Tier 2 frames.",
                RiskTier::Write,
                false,
            ),
            cmd(
                "minigame_input",
                "Dispatch low-latency input to the active mini-game and stream the next frame.",
                RiskTier::Write,
                false,
            ),
            cmd(
                "minigame_stop",
                "Stop the active mini-game, persist score/XP to buddy.db ledger, and release Tier 2 lease.",
                RiskTier::Write,
                true,
            ),
            cmd(
                "pack_reload",
                "Force an immediate fail-closed rescan of ~/.owo/buddy/ and update pack_rev on valid changes.",
                RiskTier::Write,
                true,
            ),
            cmd(
                "config_sync",
                "Apply display.biome, buddy.enabled, buddy.brain, or display.audio config updates.",
                RiskTier::Write,
                true,
            ),
            cmd(
                "observe_log",
                "Evaluate an observed control-plane log event with self-log suppression and reaction_depth == 0.",
                RiskTier::Write,
                false,
            ),
            cmd(
                "list",
                "List loaded buddy packs, active buddy ID, stats, and loaded gear packs.",
                RiskTier::ReadOnly,
                true,
            ),
            cmd(
                "select",
                "Switch active buddy by buddy_id, persist kv_state['buddy.active'], and reload profile.",
                RiskTier::Write,
                true,
            ),
            cmd(
                "equip",
                "Equip or unequip a validated gear pack on a buddy slot and persist equipped_gear_json.",
                RiskTier::Write,
                true,
            ),
            cmd(
                "ask",
                "Ask the active buddy a question or workspace intent (biomes, apps, tiles); returns reply, pose, quip, and optional action.",
                RiskTier::ReadOnly,
                false,
            ),
        ],
        events: vec![
            EventSpec {
                topic: EVENT_TOPIC_AUDIO_CMD.to_owned(),
                description: "Opt-in cross-surface AudioCmd gated on display.audio and Speak Listening hard-mute.".to_owned(),
                payload_schema: Some(empty_obj()),
                extra: Map::new(),
            },
            EventSpec {
                topic: EVENT_TOPIC_PACK_UPDATED.to_owned(),
                description: "Monotonic pack_rev + BLAKE3 asset index publication from the sole FSEvents watcher.".to_owned(),
                payload_schema: Some(empty_obj()),
                extra: Map::new(),
            },
        ],
        surfaces: Vec::new(),
        macro_layers: vec![MacroLayerSpec {
            layer_id: "minigame".to_owned(),
            when_state: MacroLayerTrigger {
                service_id: BUDDY_SERVICE_ID.to_owned(),
                key: STATE_KEY_MINIGAME.to_owned(),
                summary_state: Some(SummaryState::Working),
                equals: None,
                extra: Map::new(),
            },
            ttl_ms: Some(300_000),
            priority: Some(2),
            extra: Map::new(),
        }],
        extra: Map::new(),
    }
}

/// Authoritative in-process state machine for `owo-buddyd` (`service_id = "buddy"`).
pub struct BuddyService {
    clock: Arc<dyn Clock + Send + Sync>,
    buddy_root: PathBuf,
    db: Option<BuddyDb>,
    watcher: PackWatcher,
    brain: BuddyBrain,
    audio: AudioController,
    hw: HwDisplayPusher,
    display_biome: String,
    display_color_scheme: String,
    display_custom_palette: Option<Value>,
    buddy_enabled: bool,
    active_buddy_id: String,
    active_buddy_label: String,
    equipped_gear: BTreeMap<String, String>,
    pose: String,
    animation: String,
    marker: Option<String>,
    quip: Option<String>,
    transient_pose_until_ms: Option<u64>,
    stats: TamagotchiStats,
    sleeping: bool,
    last_care_tick_ms: u64,
    last_observed_llm_state: (bool, InferenceDevice, Option<String>),
    props: BTreeMap<String, PropFsm>,
    active_minigame: Option<Box<dyn MiniGame>>,
    last_minigame_tick_ms: u64,
    minigame_game_over_until_ms: Option<u64>,
    minigame_score_recorded: bool,
    minigame_high_score: u64,
    shm_streams: BTreeMap<u32, ShmRegion>,
    last_shm_seq: u64,
    owner_pid: i32,
    owner_pidversion: i32,
    last_session_wakeups: u64,
}

impl BuddyService {
    /// Constructs a [`BuddyService`] using an injectable [`Clock`] and [`FsEventSource`].
    pub fn with_watcher_source(
        config: BuddyServiceConfig,
        clock: Arc<dyn Clock + Send + Sync>,
        source: Box<dyn FsEventSource>,
    ) -> Result<Self, BuddyError> {
        let now_ms = clock.now_ms();
        let db_path = config.buddy_root.join(BUDDY_DB_FILENAME);
        let db = BuddyDb::open(&db_path)?;
        let watcher =
            PackWatcher::with_source(config.buddy_root.clone(), Arc::clone(&clock), source)?;

        let audio = AudioController::default();

        let persisted_active = match config.active_buddy_id {
            Some(id) => id,
            None => db
                .kv_get("buddy.active")?
                .and_then(|v| v.as_str().map(str::to_owned))
                .filter(|s| is_valid_pack_slug(s))
                .unwrap_or_else(|| FALLBACK_BUDDY_ID.to_owned()),
        };

        let persisted_color_scheme = if config.display_color_scheme == owo_packs::DEFAULT_COLOR_SCHEME_ID {
            db.kv_get("display.color_scheme")?
                .and_then(|v| v.as_str().map(|s| s.trim().to_ascii_lowercase()))
                .filter(|s| owo_packs::is_valid_color_scheme_slug(s))
                .unwrap_or(config.display_color_scheme)
        } else {
            config.display_color_scheme
        };
        let persisted_custom_palette = match config.display_custom_palette {
            Some(pal) => Some(pal),
            None => db
                .kv_get("display.custom_palette")?
                .filter(|v| v.is_object() && owo_packs::validate_custom_palette_value(v).is_ok()),
        };

        let models_dir = config.buddy_root.join(MODELS_SUBDIR);
        let mut brain = BuddyBrain::new_with_models_dir(config.initial_brain, models_dir);
        brain.set_quip_min_dwell_ms(DEFAULT_QUIP_MIN_DWELL_MS);
        let initial_llm = brain.llm_status();
        let last_observed_llm_state = (
            initial_llm.model_loaded,
            initial_llm.inference_device,
            initial_llm.fallback_reason,
        );

        let mut svc = Self {
            clock,
            buddy_root: config.buddy_root,
            db: Some(db),
            watcher,
            brain,
            audio,
            hw: HwDisplayPusher::default(),
            display_biome: config.display_biome,
            display_color_scheme: persisted_color_scheme,
            display_custom_palette: persisted_custom_palette,
            buddy_enabled: config.buddy_enabled,
            active_buddy_id: persisted_active,
            active_buddy_label: "OwO Bot".to_owned(),
            equipped_gear: BTreeMap::new(),
            pose: "cozy".to_owned(),
            animation: "typing".to_owned(),
            marker: None,
            quip: None,
            transient_pose_until_ms: None,
            stats: TamagotchiStats::default(),
            sleeping: false,
            last_care_tick_ms: now_ms,
            last_observed_llm_state,
            props: BTreeMap::new(),
            active_minigame: None,
            last_minigame_tick_ms: now_ms,
            minigame_game_over_until_ms: None,
            minigame_score_recorded: false,
            minigame_high_score: 0,
            shm_streams: BTreeMap::new(),
            last_shm_seq: 0,
            owner_pid: config.owner_pid,
            owner_pidversion: config.owner_pidversion,
            last_session_wakeups: 0,
        };

        svc.sync_from_pack_snapshot(now_ms)?;
        let _ = svc
            .audio
            .set_display_audio_enabled(config.display_audio, svc.habitat_active());
        svc.load_or_init_profile()?;
        Ok(svc)
    }

    /// Constructs a production [`BuddyService`] backed by macOS `FSEvents` and [`UptimeClock`].
    #[cfg(target_os = "macos")]
    pub fn new_live(config: BuddyServiceConfig) -> Result<Self, BuddyError> {
        let clock: Arc<dyn Clock + Send + Sync> = Arc::new(UptimeClock::new());
        let source = crate::watcher::MacOsFsEventsSource::start(&config.buddy_root)?;
        Self::with_watcher_source(config, clock, Box::new(source))
    }

    /// Constructs a deterministic [`BuddyService`] using a [`ManualFsEventSource`] (for tests or
    /// one-shot `--self-check`).
    pub fn new_manual(
        config: BuddyServiceConfig,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<(Self, ManualFsEventSource), BuddyError> {
        let source = ManualFsEventSource::new();
        let svc = Self::with_watcher_source(config, clock, Box::new(source.clone()))?;
        Ok((svc, source))
    }

    #[must_use]
    pub const fn pack_rev(&self) -> u64 {
        self.watcher.pack_rev()
    }

    #[must_use]
    pub const fn pack_snapshot(&self) -> &PackIndexSnapshot {
        self.watcher.snapshot()
    }

    /// Returns `true` when the active biome permits the visual Buddy habitat diorama.
    #[must_use]
    pub fn active_biome_shows_habitat(&self) -> bool {
        let normalized = self.display_biome.trim().to_ascii_lowercase();
        let snap = self.watcher.snapshot();
        if let Some(biome) = snap
            .biomes
            .get(&self.display_biome)
            .or_else(|| snap.biomes.get(&normalized))
        {
            return biome.effective_show_habitat();
        }
        !crate::brain::is_minimal_biome_slug(&normalized)
    }

    /// Returns `true` iff both `buddy.enabled` is `true` and the active biome shows the habitat.
    #[must_use]
    pub fn habitat_active(&self) -> bool {
        self.buddy_enabled && self.active_biome_shows_habitat()
    }

    /// Resolves the active biome descriptor once from `PackIndexSnapshot.biomes` / `owo-packs`,
    /// honoring `display.biome`, `display.color_scheme`, saved `$OWO_HOME/global/palettes/*.json`,
    /// and validated `display.custom_palette`.
    #[must_use]
    pub fn active_biome_descriptor(&self) -> owo_packs::BiomeDescriptor {
        let normalized = self.display_biome.trim().to_ascii_lowercase();
        let snap = self.watcher.snapshot();
        let loaded = snap
            .biomes
            .get(&self.display_biome)
            .or_else(|| snap.biomes.get(&normalized));
        let named_schemes = self
            .buddy_root
            .parent()
            .map(owo_packs::load_custom_color_schemes_for_owo_home)
            .unwrap_or_default();
        owo_packs::resolve_biome_with_scheme(
            &self.display_biome,
            Some(&self.display_color_scheme),
            self.display_custom_palette.as_ref(),
            loaded,
            &named_schemes,
        )
    }

    #[must_use]
    pub const fn brain_kind(&self) -> BrainKind {
        self.brain.kind()
    }

    /// Injects a deterministic [`LlmBackend`] for tests through the single brain seam.
    pub fn set_llm_backend(&mut self, backend: Box<dyn LlmBackend>) {
        self.brain.set_backend(backend);
    }

    /// Replaces the underlying [`crate::llm_worker::LlmWorker`] (timeout/lazy tests).
    pub fn set_llm_worker(&mut self, worker: crate::llm_worker::LlmWorker) {
        self.brain.set_worker(worker);
    }

    /// Synchronously loads local LLM weights if `LocalLlm` is active (used by `--self-check`).
    pub fn reload_llm_models_sync(&mut self) {
        if self.brain.kind() == BrainKind::LocalLlm {
            self.brain.reload_models_sync();
        }
    }

    /// Sets an explicit low-battery fallback flag on the active `LocalLlm` worker.
    pub fn set_low_battery_fallback(&mut self, low_battery: bool) {
        self.brain.set_low_battery_fallback(low_battery);
    }

    #[must_use]
    pub const fn stats(&self) -> TamagotchiStats {
        self.stats
    }

    #[must_use]
    pub fn equipped_gear(&self) -> &BTreeMap<String, String> {
        &self.equipped_gear
    }

    #[must_use]
    pub fn hw_status(&self) -> HwPushStatus {
        self.hw.status()
    }

    /// Generation of the in-flight hardware lease acquire, if one is outstanding.
    #[must_use]
    pub fn hw_lease_acquire_generation(&self) -> Option<u64> {
        self.hw.inflight_lease_acquire_generation()
    }

    #[must_use]
    pub fn shm_stream_count(&self) -> usize {
        self.shm_streams.len()
    }

    /// Registers a validated `stream.open` `shm` [`ShmRegion`] to receive 30–60 Hz interactive
    /// mini-game frames. Fails cleanly without mutating state if the stream cap is reached or the
    /// mapping is undersized.
    pub fn attach_shm_stream(
        &mut self,
        stream_id: u32,
        region: ShmRegion,
    ) -> Result<(), BuddyError> {
        if !self.shm_streams.contains_key(&stream_id) && self.shm_streams.len() >= MAX_SHM_STREAMS {
            return Err(BuddyError::Conflict(format!(
                "max concurrent shm streams ({MAX_SHM_STREAMS}) reached"
            )));
        }
        if let Some(ref game) = self.active_minigame {
            let bytes = game.render_frame().encode_shm_bytes()?;
            let seq = region.write_slot(&bytes, 1)?;
            self.last_shm_seq = seq;
        }
        self.shm_streams.insert(stream_id, region);
        Ok(())
    }

    /// Removes a closed or failing `shm` stream mapping.
    pub fn detach_shm_stream(&mut self, stream_id: u32) {
        let _ = self.shm_streams.remove(&stream_id);
    }

    fn current_minigame_frame(&self) -> Option<crate::minigame::MiniGameFrame> {
        self.active_minigame
            .as_ref()
            .map(|game| game.render_frame())
    }

    fn hw_view<'a>(
        &'a self,
        minigame_frame: Option<&'a crate::minigame::MiniGameFrame>,
        biome_palette: &'a OledBiomePalette,
    ) -> BuddyHwView<'a> {
        BuddyHwView {
            habitat_active: self.habitat_active(),
            minigame_frame,
            buddy_id: &self.active_buddy_id,
            buddy_label: &self.active_buddy_label,
            pose: &self.pose,
            animation: &self.animation,
            biome_id: &self.display_biome,
            biome_palette,
            quip: self.quip.as_deref(),
            stats: self.stats,
            buddy_root: &self.buddy_root,
            snapshot: self.watcher.snapshot(),
            owner_pid: self.owner_pid,
            owner_pidversion: self.owner_pidversion,
            now_ms: self.clock.now_ms(),
        }
    }

    fn with_hw_pusher<R>(
        &mut self,
        op: impl FnOnce(&mut HwDisplayPusher, &BuddyHwView<'_>) -> R,
    ) -> R {
        let frame = self.current_minigame_frame();
        let habitat_active = self.habitat_active();
        let resolved_palette = habitat_active
            .then(|| OledBiomePalette::from_descriptor(&self.active_biome_descriptor()));
        let biome_palette = resolved_palette
            .as_ref()
            .unwrap_or_else(|| crate::hw_push::default_oled_palette());
        let now_ms = self.clock.now_ms();
        let view = BuddyHwView {
            habitat_active,
            minigame_frame: frame.as_ref(),
            buddy_id: &self.active_buddy_id,
            buddy_label: &self.active_buddy_label,
            pose: &self.pose,
            animation: &self.animation,
            biome_id: &self.display_biome,
            biome_palette,
            quip: self.quip.as_deref(),
            stats: self.stats,
            buddy_root: &self.buddy_root,
            snapshot: self.watcher.snapshot(),
            owner_pid: self.owner_pid,
            owner_pidversion: self.owner_pidversion,
            now_ms,
        };
        op(&mut self.hw, &view)
    }

    fn apply_hw_intents(
        &mut self,
        effects: &mut BuddyEffects,
        reset_anim: bool,
    ) -> Result<(), BuddyError> {
        let hw_calls = self.with_hw_pusher(|hw, view| hw.sync(view, reset_anim))?;
        effects.hw_calls.extend(hw_calls);
        Ok(())
    }

    /// Applies a typed hardware reply through the single `HwDisplayPusher` seam.
    pub fn handle_hw_reply(&mut self, reply: HwReply) -> Result<BuddyEffects, BuddyError> {
        let hw_calls = self.with_hw_pusher(|hw, view| hw.on_reply(reply, view))?;
        Ok(BuddyEffects {
            hw_calls,
            ..BuddyEffects::default()
        })
    }

    /// Applies a parsed `hw.display_active` observation through `HwDisplayPusher`.
    fn apply_hw_display_state_delta(
        &mut self,
        delta: HwDisplayStateDelta,
    ) -> Result<BuddyEffects, BuddyError> {
        let mut effects = BuddyEffects::default();
        self.audio.set_hw_overlay_muted(delta.audio_muted);
        effects.state_dirty = true;
        effects.hw_calls =
            self.with_hw_pusher(|hw, view| hw.on_display_state_delta(delta, view))?;
        Ok(effects)
    }

    /// Updates observed `OwO Speak` `Listening` state (fail-closed hard-mute across surfaces).
    pub fn set_speak_listening(&mut self, listening: bool) -> BuddyEffects {
        let mut effects = BuddyEffects::default();
        let cmds = self.audio.set_speak_listening(listening);
        if !cmds.is_empty() {
            effects.audio_cmds.extend(cmds);
            effects.state_dirty = true;
        }
        effects
    }

    /// Cleanly checkpoints `buddy.db` WAL (`PRAGMA wal_checkpoint(TRUNCATE)`), closes the DB,
    /// unloads `LocalLlm`, disposes audio, and releases any HW lease on daemon shutdown.
    pub fn shutdown_cleanly(&mut self) -> Result<(bool, BuddyEffects), BuddyError> {
        let mut effects = BuddyEffects::default();
        self.brain.unload_with_reason("daemon shutdown");
        effects.audio_cmds.extend(self.audio.dispose());
        effects.hw_calls.extend(self.hw.shutdown());
        self.active_minigame = None;
        self.minigame_game_over_until_ms = None;
        self.minigame_score_recorded = false;
        self.transient_pose_until_ms = None;
        self.shm_streams.clear();
        let checkpointed = if let Some(db) = self.db.take() {
            db.checkpoint_and_close()?
        } else {
            true
        };
        Ok((checkpointed, effects))
    }

    fn apply_habitat_transition(
        &mut self,
        was_active: bool,
        effects: &mut BuddyEffects,
    ) -> Result<(), BuddyError> {
        let is_active = self.habitat_active();
        if was_active && !is_active {
            effects
                .audio_cmds
                .extend(self.audio.set_habitat_active(false));
            self.transient_pose_until_ms = None;
            self.quip = None;
            self.brain.clear_active_quip();
            self.active_minigame = None;
            self.minigame_game_over_until_ms = None;
            self.minigame_score_recorded = false;
            effects.state_dirty = true;
            self.apply_hw_intents(effects, true)?;
        } else if !was_active && is_active {
            effects
                .audio_cmds
                .extend(self.audio.set_habitat_active(true));
            self.last_care_tick_ms = self.clock.now_ms();
            effects.state_dirty = true;
            self.apply_hw_intents(effects, true)?;
        }
        Ok(())
    }

    /// Advances periodic daemon timers (sole FSEvents `80 ms + 120 ms` debounce, prop `auto_next`,
    /// soft-floor Tamagotchi decay/recharge, HW lease TTL renewal, and 30 Hz mini-game ticks).
    pub fn tick(&mut self) -> Result<BuddyEffects, BuddyError> {
        let mut effects = BuddyEffects::default();
        let now_ms = self.clock.now_ms();
        let mut ambient_visual_dirty = false;

        // 1. Sole FSEvents watcher debounced scan (packs + `~/.owo/buddy/models/`).
        // Capture `was_habitat_active` BEFORE `watcher.poll()` mutates the biome pack snapshot.
        let was_habitat_active = self.habitat_active();
        if self.watcher.poll()?.is_some() {
            self.sync_from_pack_snapshot(now_ms)?;
            self.apply_habitat_transition(was_habitat_active, &mut effects)?;
            effects.pack_updated = true;
            effects.state_dirty = true;
            ambient_visual_dirty = true;
        }
        if self.watcher.take_models_changed() && self.brain.kind() == BrainKind::LocalLlm {
            // Refresh resident weights or re-arm lazy 0 MB standby on model-dir updates.
            self.brain.on_models_dir_changed();
            effects.state_dirty = true;
        }

        // 1b. Non-blocking drain of any completed background `LocalLlm` ambient quip + battery check.
        // The LLM line rewrites the line it was requested for, and only while that line is still
        // up and the buddy is awake; otherwise it is dropped.
        // shortcut: it rewrites without restarting the dwell, so LocalLlm text can change twice
        // per dwell; restart the dwell here if that reads as flicker live.
        if let Some(llm_quip) = self
            .brain
            .poll_ambient_rewrite(now_ms, self.sleeping || !self.habitat_active())
        {
            if self.quip.is_some() {
                self.quip = Some(llm_quip.quip);
                effects.state_dirty = true;
                ambient_visual_dirty = true;
            }
        }
        let llm_snap = self.brain.llm_status();
        let observed_llm_state = (
            llm_snap.model_loaded,
            llm_snap.inference_device,
            llm_snap.fallback_reason,
        );
        if observed_llm_state != self.last_observed_llm_state {
            self.last_observed_llm_state = observed_llm_state;
            effects.state_dirty = true;
        }

        // 2. Declarative prop FSM `auto_next` timers.
        for fsm in self.props.values_mut() {
            if let Some(tr) = fsm.tick(now_ms) {
                effects.state_dirty = true;
                ambient_visual_dirty = true;
                if let Some(ref cue) = tr.audio_cue {
                    if let Some(cmd) = self.audio.play_cue(cue.clone(), None, Some(tr.prop_id)) {
                        effects.audio_cmds.push(cmd);
                    }
                }
            }
        }

        // 2b. Auto-revert transient care/animate reactions cleanly to `cozy` / `typing`.
        if let Some(until_ms) = self.transient_pose_until_ms {
            if now_ms >= until_ms {
                self.transient_pose_until_ms = None;
                if !self.sleeping {
                    self.pose = "cozy".to_owned();
                    self.animation = self.resolve_animation_slug("typing");
                    self.quip = None;
                    self.brain.clear_active_quip();
                    self.marker = None;
                    effects.state_dirty = true;
                    ambient_visual_dirty = true;
                }
            }
        }

        // 3. Soft-floor Tamagotchi decay (5m awake) / nap recharge (30s sleeping).
        // Inactive habitat resets the watermark so paused time never bursts on resume.
        let paused = !self.habitat_active();
        if paused {
            self.last_care_tick_ms = now_ms;
        } else {
            let interval = if self.sleeping {
                NAP_RECHARGE_INTERVAL_MS
            } else {
                DECAY_INTERVAL_MS
            };
            let elapsed_care = now_ms.saturating_sub(self.last_care_tick_ms);
            if elapsed_care >= interval {
                let whole_steps = elapsed_care / interval;
                let consumed_ms = whole_steps.saturating_mul(interval);
                let delta = self.stats.tick_elapsed(consumed_ms, false, self.sleeping);
                self.last_care_tick_ms = self.last_care_tick_ms.saturating_add(consumed_ms);
                if delta.delta_happiness != 0 || delta.delta_energy != 0 || delta.delta_hearts != 0
                {
                    self.persist_profile()?;
                    effects.state_dirty = true;
                    ambient_visual_dirty = true;
                }
            }
        }

        // 4+6. Hardware lease renewal, tier reconciliation, and ambient cadence live in HwDisplayPusher.
        effects
            .hw_calls
            .extend(self.with_hw_pusher(|hw, view| hw.tick(view))?);

        // 5. Active mini-game fixed 30 Hz step + GAME OVER hold expiration -> Tier 1 resume.
        if let Some(until_ms) = self.minigame_game_over_until_ms {
            if now_ms >= until_ms {
                self.minigame_game_over_until_ms = None;
                self.active_minigame = None;
                self.minigame_score_recorded = false;
                effects.state_dirty = true;
                self.apply_hw_intents(&mut effects, true)?;
            }
        } else {
            let dt_mg = now_ms.saturating_sub(self.last_minigame_tick_ms);
            if dt_mg >= MINIGAME_STEP_MS {
                if let Some(ref mut game) = self.active_minigame {
                    if game.is_running() {
                        let step = game.tick(dt_mg, now_ms);
                        let steps = (dt_mg / MINIGAME_STEP_MS).clamp(1, 8);
                        self.last_minigame_tick_ms = if dt_mg > MINIGAME_STEP_MS * 8 {
                            now_ms
                        } else {
                            self.last_minigame_tick_ms
                                .saturating_add(steps.saturating_mul(MINIGAME_STEP_MS))
                        };
                        self.apply_minigame_step(&step, &mut effects)?;
                    }
                }
            }
        }

        if ambient_visual_dirty {
            self.apply_hw_intents(&mut effects, false)?;
        }

        Ok(effects)
    }

    /// Attaches (or detaches) an [`FdPollerWaker`] to `FSEvents` and `LlmWorker` so background
    /// pack changes, ambient quip completions, and memory-pressure evictions wake the daemon
    /// reactor immediately (`0 Hz` idle CPU).
    pub fn set_event_waker(&mut self, waker: Option<FdPollerWaker>) {
        self.watcher.set_event_waker(waker.clone());
        self.brain.set_event_waker(waker);
    }

    /// Queries macOS IOKit power-source status (`IOPSCopyPowerSourcesInfo`, zero `pmset` forks).
    pub fn refresh_battery_status(&mut self) {
        self.brain.refresh_battery_status();
    }

    /// Returns the number of reactor wait returns observed in the most recent live session.
    #[must_use]
    pub const fn last_session_wakeups(&self) -> u64 {
        self.last_session_wakeups
    }

    /// Computes the exact next timer deadline for [`owo_ctl::EventReactor::wait`], returning `None`
    /// (indefinite `kqueue` wait, **0 timer wakeups**) when completely idle.
    #[must_use]
    pub(crate) fn idle_poll_timeout(&self) -> Option<Duration> {
        let now_ms = self.clock.now_ms();
        let mut next_ms: Option<u64> = None;
        let mut clamp_min = |ms: u64| {
            let clamped = ms.max(1);
            next_ms = Some(match next_ms {
                Some(cur) => cur.min(clamped),
                None => clamped,
            });
        };

        if self.active_minigame.is_some() {
            clamp_min(16);
        } else if self.watcher.debounce_pending() {
            clamp_min(20);
        } else if self.transient_pose_until_ms.is_some()
            || self.minigame_game_over_until_ms.is_some()
            || self.brain.has_pending_ambient()
        {
            clamp_min(100);
        }
        let frame = self.current_minigame_frame();
        let view = self.hw_view(frame.as_ref(), crate::hw_push::default_oled_palette());
        if let Some(hw_deadline) = self.hw.next_deadline_ms(&view) {
            clamp_min(hw_deadline);
        }
        if let Some(idle_ms) = self.brain.next_idle_unload_ms(now_ms) {
            clamp_min(idle_ms);
        }

        next_ms.map(Duration::from_millis)
    }

    /// Evaluates an observed log event through [`BuddyBrain`] (enforcing self-log
    /// suppression, `reaction_depth == 0`, `_ => None` wildcard, and `habitat_active()` gating).
    pub fn observe_log_event(
        &mut self,
        event: &BrainEvent,
    ) -> Result<(Option<BuddyReaction>, BuddyEffects), BuddyError> {
        let mut effects = BuddyEffects::default();
        if !self.habitat_active() {
            return Ok((None, effects));
        }
        let now_ms = self.clock.now_ms();
        let normalized_event;
        let eval_event = if event.kind == "mux.output_success" {
            let mut cloned = event.clone();
            cloned.kind = "mux.output_ok".to_owned();
            normalized_event = cloned;
            &normalized_event
        } else {
            event
        };
        let observed = self.brain.observe_event(eval_event, now_ms)?;
        let Some(observed) = observed else {
            return Ok((None, effects));
        };
        let react = observed.reaction;
        let shown = observed.shown;
        if shown {
            self.pose.clone_from(&react.pose);
            self.animation = self.resolve_animation_slug(&react.animation);
            self.marker.clone_from(&react.marker);
            self.quip.clone_from(&react.quip);
            self.transient_pose_until_ms = None;
        }

        if react.xp_delta > 0 || react.happiness_delta != 0 {
            let delta = self.stats.apply(react.happiness_delta, 0, react.xp_delta);
            self.persist_profile()?;
            if let Some(ref db) = self.db {
                let _ = db.append_ledger(&NewLedgerEntry {
                    buddy_id: &self.active_buddy_id,
                    kind: &format!("brain:{}", event.kind),
                    delta_happiness: delta.delta_happiness,
                    delta_energy: delta.delta_energy,
                    delta_xp: delta.delta_xp,
                    score: None,
                    metadata: serde_json::json!({ "service": event.service }),
                })?;
            }
        }

        if let Some(cue) = react.audio_cue.as_ref().filter(|_| shown) {
            if let Some(cmd) = self.audio.play_cue(cue.clone(), None, None) {
                effects.audio_cmds.push(cmd);
            }
        }

        // Propagate build_green / build_fail / macro.fired to loaded declarative prop FSMs.
        let prop_event = match eval_event.kind.as_str() {
            "build_green" | "mux.output_ok" | "pty.command_ok" | "mux.ticket_done" => {
                Some(owo_packs::PropTriggerEvent::BuildGreen)
            }
            "build_fail" | "error" | "mux.output_error" | "pty.command_error" => {
                Some(owo_packs::PropTriggerEvent::BuildFail)
            }
            "macro.fired" => Some(owo_packs::PropTriggerEvent::MacroFire),
            _ => None,
        };
        if let Some(pev) = prop_event {
            let now_ms = self.clock.now_ms();
            for fsm in self.props.values_mut() {
                if let Some(tr) = fsm.handle_event(pev, now_ms) {
                    if let Some(ref cue) = tr.audio_cue {
                        if let Some(cmd) = self.audio.play_cue(cue.clone(), None, Some(tr.prop_id))
                        {
                            effects.audio_cmds.push(cmd);
                        }
                    }
                }
            }
        }

        // Ambient HW projection is owned by HwDisplayPusher; skip it while a mini-game owns Tier 2.
        if self.active_minigame.is_none() {
            self.apply_hw_intents(&mut effects, false)?;
        }

        effects.state_dirty = true;
        Ok((Some(react), effects))
    }

    /// Builds the bounded `< 4 KiB` ambient `StateTable` projection (`buddy.ambient`).
    #[must_use]
    pub fn ambient_state(&self) -> AmbientBuddyState {
        let snap = self.watcher.snapshot();
        let llm = self.brain.llm_status();
        let props: Vec<PropStateSnapshot> =
            self.props.values().take(8).map(PropFsm::snapshot).collect();
        let active_biome_palette = Some(PublishedBiomePalette::from_descriptor(
            &self.active_biome_descriptor(),
        ));
        AmbientBuddyState {
            pack_rev: snap.pack_rev,
            index_blake3: snap.index_blake3.clone(),
            display_biome: self.display_biome.chars().take(64).collect(),
            display_color_scheme: Some(self.display_color_scheme.chars().take(32).collect()),
            buddy_enabled: self.buddy_enabled,
            habitat_active: self.habitat_active(),
            active_biome_palette,
            active_buddy_id: self.active_buddy_id.clone(),
            active_buddy_label: self.active_buddy_label.clone(),
            pose: self.pose.clone(),
            animation: self.animation.clone(),
            marker: self.marker.clone(),
            quip: self.quip.as_ref().map(|q| q.chars().take(64).collect()),
            brain: self.brain.kind(),
            model_loaded: llm.model_loaded,
            model_name: llm.model_name.map(|s| s.chars().take(64).collect()),
            inference_device: llm.inference_device.as_str().to_owned(),
            fallback_reason: llm.fallback_reason.map(|s| s.chars().take(80).collect()),
            last_latency_ms: llm.last_latency_ms,
            stats: self.stats,
            hearts: self.stats.hearts,
            sleeping: self.sleeping,
            audio_muted: self.audio.is_effectively_muted(),
            hw_display_active: self.hw.hw_display_active(),
            minigame_active: self
                .active_minigame
                .as_ref()
                .is_some_and(|g| g.is_running()),
            prop_states: props,
        }
    }

    /// Serializes `buddy.ambient` into a JSON object map guaranteed `< 4 KiB`.
    pub fn ambient_state_map(&self) -> Result<Map<String, Value>, BuddyError> {
        let mut state = self.ambient_state();
        loop {
            let encoded = serde_json::to_vec(&state)
                .map_err(|err| BuddyError::json("serialize buddy.ambient", err))?;
            if encoded.len() < MAX_STATE_PAYLOAD_BYTES {
                return to_json_map(&state);
            }
            if !state.prop_states.is_empty() {
                state.prop_states.pop();
            } else if state.fallback_reason.is_some() {
                state.fallback_reason = None;
            } else if state.quip.is_some() {
                state.quip = None;
            } else if state.active_biome_palette.is_some() {
                state.active_biome_palette = None;
            } else {
                state.display_biome.truncate(32);
                return to_json_map(&state);
            }
        }
    }

    /// Builds the bounded `< 4 KiB` pack index summary (`buddy.pack_index`).
    #[must_use]
    pub fn pack_index_summary(&self) -> PackIndexSummary {
        let snap = self.watcher.snapshot();
        PackIndexSummary {
            pack_rev: snap.pack_rev,
            index_blake3: snap.index_blake3.clone(),
            buddy_ids: snap.buddies.keys().take(32).cloned().collect(),
            prop_ids: snap.props.keys().take(16).cloned().collect(),
            biome_ids: snap.biomes.keys().take(64).cloned().collect(),
            gear_count: snap.gear.len(),
            audio_pack_count: snap.audio_packs.len(),
            asset_count: snap.assets.len(),
            lkg_fallback_count: self.watcher.lkg_fallback_count(),
            notice_count: snap.notices.len(),
        }
    }

    /// Serializes `buddy.pack_index` into a JSON object map guaranteed `< 4 KiB`.
    pub fn pack_index_state_map(&self) -> Result<Map<String, Value>, BuddyError> {
        let mut summary = self.pack_index_summary();
        loop {
            let encoded = serde_json::to_vec(&summary)
                .map_err(|err| BuddyError::json("serialize buddy.pack_index", err))?;
            if encoded.len() < MAX_STATE_PAYLOAD_BYTES {
                return to_json_map(&summary);
            }
            if !summary.biome_ids.is_empty() {
                summary.biome_ids.pop();
            } else if !summary.prop_ids.is_empty() {
                summary.prop_ids.pop();
            } else if !summary.buddy_ids.is_empty() {
                summary.buddy_ids.pop();
            } else {
                return to_json_map(&summary);
            }
        }
    }

    /// Builds the `buddy.minigame` state projection triggering `OwO Macros` `minigame` layer.
    #[must_use]
    pub fn minigame_state(&self) -> MiniGameStateProjection {
        match &self.active_minigame {
            Some(game) => {
                let frame = game.render_frame();
                MiniGameStateProjection {
                    active: game.is_running(),
                    game_id: Some(frame.game_id),
                    score: frame.score,
                    high_score: self.minigame_high_score.max(frame.score),
                    tick: frame.tick,
                    shm_seq: self.last_shm_seq,
                }
            }
            None => MiniGameStateProjection {
                active: false,
                game_id: None,
                score: 0,
                high_score: self.minigame_high_score,
                tick: 0,
                shm_seq: self.last_shm_seq,
            },
        }
    }

    /// Builds the full `buddy.status` response.
    #[must_use]
    pub fn status(&self) -> BuddyStatusResult {
        let llm = self.brain.llm_status();
        let active_biome_palette = Some(PublishedBiomePalette::from_descriptor(
            &self.active_biome_descriptor(),
        ));
        BuddyStatusResult {
            service_id: BUDDY_SERVICE_ID.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            buddy_enabled: self.buddy_enabled,
            display_biome: self.display_biome.clone(),
            display_color_scheme: Some(self.display_color_scheme.clone()),
            habitat_active: self.habitat_active(),
            active_biome_palette,
            active_buddy_id: self.active_buddy_id.clone(),
            brain: self.brain.kind(),
            model_loaded: llm.model_loaded,
            model_name: llm.model_name,
            inference_device: llm.inference_device.as_str().to_owned(),
            fallback_reason: llm.fallback_reason,
            last_latency_ms: llm.last_latency_ms,
            suppressed_self_logs: self.brain.suppressed_self_logs(),
            rejected_cycles: self.brain.rejected_cycles(),
            pack_index: self.pack_index_summary(),
            stats: self.stats,
            hearts: self.stats.hearts,
            audio: self.audio.status(),
            hw: self.hw.status(),
            minigame: self.minigame_state(),
            props: self.props.values().map(PropFsm::snapshot).collect(),
        }
    }

    /// Dispatches a `service.call("buddy", action, arguments)` request.
    pub fn dispatch_action(
        &mut self,
        action: &str,
        arguments: &Map<String, Value>,
    ) -> Result<BuddyActionOutcome, BuddyError> {
        let stripped = action.strip_prefix("buddy.").unwrap_or(action);
        let _metric =
            owo_ctl::metrics::span("buddy", "buddy.action").with_field("action", stripped);
        match stripped {
            "status" => Ok(BuddyActionOutcome {
                result: to_json_map(&self.status())?,
                effects: BuddyEffects::default(),
            }),
            "animate" => self.action_animate(arguments),
            "set_brain" => self.action_set_brain(arguments),
            "care" => self.action_care(arguments),
            "prop_event" => self.action_prop_event(arguments),
            "minigame_start" => self.action_minigame_start(arguments),
            "minigame_input" => self.action_minigame_input(arguments),
            "minigame_stop" => self.action_minigame_stop(),
            "pack_reload" => self.action_pack_reload(),
            "config_sync" => self.action_config_sync(arguments),
            "observe_log" => self.action_observe_log(arguments),
            "list" => self.action_list(),
            "select" => self.action_select(arguments),
            "equip" => self.action_equip(arguments),
            "ask" => self.action_ask(arguments),
            other => Err(BuddyError::NotFound(format!(
                "unknown buddy action '{other}'"
            ))),
        }
    }

    fn action_animate(
        &mut self,
        args: &Map<String, Value>,
    ) -> Result<BuddyActionOutcome, BuddyError> {
        let requested = args
            .get("animation")
            .and_then(Value::as_str)
            .ok_or_else(|| BuddyError::InvalidParams("missing string 'animation'".into()))?;
        if requested.is_empty() || requested.len() > 32 {
            return Err(BuddyError::InvalidParams(
                "animation slug length must be 1..=32".into(),
            ));
        }
        let now_ms = self.clock.now_ms();
        let resolved = self.resolve_animation_slug(requested);
        self.animation.clone_from(&resolved);
        self.pose = match resolved.as_str() {
            "snoozing" => "snoozing",
            "alarmed" => "alarmed",
            "typing" | "idle" => "working",
            _ => "reacting",
        }
        .to_owned();
        self.quip = None;
        self.brain.clear_active_quip();
        self.marker = None;
        self.transient_pose_until_ms =
            if matches!(resolved.as_str(), "snoozing" | "typing" | "idle") {
                None
            } else {
                Some(now_ms.saturating_add(TRANSIENT_POSE_DURATION_MS))
            };

        let mut effects = BuddyEffects {
            state_dirty: true,
            ..BuddyEffects::default()
        };
        if self.active_minigame.is_none() {
            self.apply_hw_intents(&mut effects, true)?;
        }

        let mut result = Map::new();
        result.insert("requested".into(), Value::String(requested.to_owned()));
        result.insert("resolved".into(), Value::String(resolved));
        result.insert(
            "buddy_id".into(),
            Value::String(self.active_buddy_id.clone()),
        );
        Ok(BuddyActionOutcome { result, effects })
    }

    fn action_list(&self) -> Result<BuddyActionOutcome, BuddyError> {
        let snap = self.watcher.snapshot();
        let mut buddies = Vec::new();
        let mut seen_fallback = false;

        for (id, buddy) in &snap.buddies {
            if id == FALLBACK_BUDDY_ID {
                seen_fallback = true;
            }
            let is_active = id == &self.active_buddy_id;
            let (stats, equipped_gear) = if is_active {
                (self.stats, self.equipped_gear.clone())
            } else if let Some(row) = self
                .db
                .as_ref()
                .and_then(|db| db.get_profile(id).ok().flatten())
            {
                (row.stats, row.equipped_gear)
            } else {
                (TamagotchiStats::default(), BTreeMap::new())
            };
            buddies.push(serde_json::json!({
                "id": id,
                "label": buddy.label,
                "trait": buddy.trait_label,
                "bio": buddy.bio,
                "active": is_active,
                "stats": stats,
                "equipped_gear": equipped_gear,
            }));
        }

        if !seen_fallback {
            let is_active = self.active_buddy_id == FALLBACK_BUDDY_ID;
            let (stats, equipped_gear) = if is_active {
                (self.stats, self.equipped_gear.clone())
            } else if let Some(row) = self
                .db
                .as_ref()
                .and_then(|db| db.get_profile(FALLBACK_BUDDY_ID).ok().flatten())
            {
                (row.stats, row.equipped_gear)
            } else {
                (TamagotchiStats::default(), BTreeMap::new())
            };
            buddies.push(serde_json::json!({
                "id": FALLBACK_BUDDY_ID,
                "label": "OwO Bot",
                "trait": "Fallback",
                "bio": "Built-in fallback OwO companion.",
                "active": is_active,
                "stats": stats,
                "equipped_gear": equipped_gear,
            }));
        }

        let gear: Vec<Value> = snap
            .gear
            .values()
            .map(|g| {
                serde_json::json!({
                    "id": g.id,
                    "label": g.label,
                    "slot": g.slot,
                    "socket": g.socket,
                })
            })
            .collect();

        let mut result = Map::new();
        result.insert(
            "active_buddy_id".into(),
            Value::String(self.active_buddy_id.clone()),
        );
        result.insert("buddies".into(), Value::Array(buddies));
        result.insert(
            "equipped_gear".into(),
            serde_json::to_value(&self.equipped_gear)
                .map_err(|err| BuddyError::json("serialize equipped_gear", err))?,
        );
        result.insert("gear".into(), Value::Array(gear));
        Ok(BuddyActionOutcome {
            result,
            effects: BuddyEffects::default(),
        })
    }

    fn action_select(
        &mut self,
        args: &Map<String, Value>,
    ) -> Result<BuddyActionOutcome, BuddyError> {
        let buddy_id = args
            .get("buddy_id")
            .and_then(Value::as_str)
            .ok_or_else(|| BuddyError::InvalidParams("missing string 'buddy_id'".into()))?;
        if !is_valid_pack_slug(buddy_id) {
            return Err(BuddyError::InvalidParams(format!(
                "invalid buddy_id '{buddy_id}'"
            )));
        }

        let loaded_buddy = self.watcher.snapshot().buddies.get(buddy_id).cloned();
        if loaded_buddy.is_none() && buddy_id != FALLBACK_BUDDY_ID {
            return Err(BuddyError::NotFound(format!(
                "buddy '{buddy_id}' is not loaded"
            )));
        }

        self.active_buddy_id = buddy_id.to_owned();
        if let Some(buddy) = loaded_buddy {
            self.active_buddy_label.clone_from(&buddy.label);
            self.brain.set_buddy_persona(
                buddy.id,
                buddy.label,
                buddy.voice_prompt,
                Some(buddy.quips),
            )?;
        } else {
            self.active_buddy_label = "OwO Bot".to_owned();
            self.brain.set_buddy_persona(
                FALLBACK_BUDDY_ID.to_owned(),
                "OwO Bot".to_owned(),
                None,
                None,
            )?;
        }
        self.load_or_init_profile()?;
        if let Some(ref db) = self.db {
            db.kv_set("buddy.active", &Value::String(self.active_buddy_id.clone()))?;
        }

        let mut effects = BuddyEffects {
            state_dirty: true,
            ..BuddyEffects::default()
        };
        if self.active_minigame.is_none() {
            self.apply_hw_intents(&mut effects, true)?;
        }

        let mut result = Map::new();
        result.insert(
            "active_buddy_id".into(),
            Value::String(self.active_buddy_id.clone()),
        );
        result.insert(
            "label".into(),
            Value::String(self.active_buddy_label.clone()),
        );
        result.insert(
            "stats".into(),
            serde_json::to_value(self.stats)
                .map_err(|err| BuddyError::json("serialize stats", err))?,
        );
        result.insert(
            "equipped_gear".into(),
            serde_json::to_value(&self.equipped_gear)
                .map_err(|err| BuddyError::json("serialize equipped_gear", err))?,
        );
        Ok(BuddyActionOutcome { result, effects })
    }

    fn action_equip(
        &mut self,
        args: &Map<String, Value>,
    ) -> Result<BuddyActionOutcome, BuddyError> {
        let slot = args
            .get("slot")
            .and_then(Value::as_str)
            .ok_or_else(|| BuddyError::InvalidParams("missing string 'slot'".into()))?;
        if !is_valid_pack_slug(slot) {
            return Err(BuddyError::InvalidParams(format!(
                "invalid gear slot '{slot}'"
            )));
        }

        let new_gear_id: Option<String> = match args.get("gear_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(gid)) => {
                if !is_valid_pack_slug(gid) {
                    return Err(BuddyError::InvalidParams(format!(
                        "invalid gear_id '{gid}'"
                    )));
                }
                let Some(gear_pack) = self.watcher.snapshot().gear.get(gid) else {
                    return Err(BuddyError::NotFound(format!("gear '{gid}' is not loaded")));
                };
                if gear_pack.slot != slot {
                    return Err(BuddyError::InvalidParams(format!(
                        "gear '{gid}' belongs to slot '{}', not '{slot}'",
                        gear_pack.slot
                    )));
                }
                Some(gid.clone())
            }
            Some(_) => {
                return Err(BuddyError::InvalidParams(
                    "gear_id must be a string or null".into(),
                ));
            }
        };

        match &new_gear_id {
            Some(gid) => {
                self.equipped_gear.insert(slot.to_owned(), gid.clone());
            }
            None => {
                self.equipped_gear.remove(slot);
            }
        }
        self.persist_profile()?;

        let mut effects = BuddyEffects {
            state_dirty: true,
            ..BuddyEffects::default()
        };
        if self.active_minigame.is_none() {
            self.apply_hw_intents(&mut effects, true)?;
        }

        let mut result = Map::new();
        result.insert(
            "buddy_id".into(),
            Value::String(self.active_buddy_id.clone()),
        );
        result.insert("slot".into(), Value::String(slot.to_owned()));
        result.insert(
            "gear_id".into(),
            new_gear_id.map_or(Value::Null, Value::String),
        );
        result.insert(
            "equipped_gear".into(),
            serde_json::to_value(&self.equipped_gear)
                .map_err(|err| BuddyError::json("serialize equipped_gear", err))?,
        );
        Ok(BuddyActionOutcome { result, effects })
    }

    fn action_ask(&mut self, args: &Map<String, Value>) -> Result<BuddyActionOutcome, BuddyError> {
        let raw_prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .ok_or_else(|| BuddyError::InvalidParams("missing string 'prompt'".into()))?;
        let trimmed = raw_prompt.trim();
        let prompt_chars = trimmed.chars().count();
        if prompt_chars == 0 || prompt_chars > MAX_ASK_PROMPT_CHARS {
            return Err(BuddyError::InvalidParams(format!(
                "prompt length {prompt_chars} must be 1..={MAX_ASK_PROMPT_CHARS} chars"
            )));
        }

        let workspace_context = match args.get("workspace_context") {
            None | Some(Value::Null) => None,
            Some(v @ Value::Object(_)) => Some(v),
            Some(_) => {
                return Err(BuddyError::InvalidParams(
                    "workspace_context must be a JSON object or null".into(),
                ));
            }
        };

        let available_biomes =
            resolve_available_biomes(self.watcher.snapshot().biomes.keys().map(String::as_str));
        let available_buddies: Vec<String> =
            self.watcher.snapshot().buddies.keys().cloned().collect();

        let ask_res = self.brain.ask(
            trimmed,
            workspace_context,
            &available_biomes,
            &available_buddies,
        );

        let mut effects = BuddyEffects::default();
        if self.habitat_active() {
            let now_ms = self.clock.now_ms();
            self.pose.clone_from(&ask_res.pose);
            let target_anim = match ask_res.pose.as_str() {
                "snoozing" => "snoozing",
                "alarmed" => "alarmed",
                "working" | "thinking" => "typing",
                _ => "waving",
            };
            self.animation = self.resolve_animation_slug(target_anim);
            self.quip = Some(ask_res.quip.clone());
            self.brain.note_external_quip(now_ms);
            self.marker = None;
            self.transient_pose_until_ms = Some(now_ms.saturating_add(TRANSIENT_POSE_DURATION_MS));
            effects.state_dirty = true;
            if self.active_minigame.is_none() {
                self.apply_hw_intents(&mut effects, true)?;
            }
        } else {
            let llm_snap = self.brain.llm_status();
            let observed = (
                llm_snap.model_loaded,
                llm_snap.inference_device,
                llm_snap.fallback_reason,
            );
            if observed != self.last_observed_llm_state {
                self.last_observed_llm_state = observed;
                effects.state_dirty = true;
            }
        }

        Ok(BuddyActionOutcome {
            result: to_json_map(&ask_res)?,
            effects,
        })
    }

    fn action_set_brain(
        &mut self,
        args: &Map<String, Value>,
    ) -> Result<BuddyActionOutcome, BuddyError> {
        let raw = args
            .get("brain")
            .and_then(Value::as_str)
            .ok_or_else(|| BuddyError::InvalidParams("missing string 'brain'".into()))?;
        let kind = BrainKind::parse(raw)?;
        self.brain.set_kind(kind);
        if let Some(ref db) = self.db {
            db.kv_set("buddy.brain", &Value::String(kind.as_str().to_owned()))?;
        }
        let mut result = Map::new();
        result.insert("brain".into(), Value::String(kind.as_str().to_owned()));
        Ok(BuddyActionOutcome {
            result,
            effects: BuddyEffects {
                state_dirty: true,
                config_set_entries: vec![(
                    "buddy.brain".to_owned(),
                    Value::String(kind.as_str().to_owned()),
                )],
                ..BuddyEffects::default()
            },
        })
    }

    fn action_care(&mut self, args: &Map<String, Value>) -> Result<BuddyActionOutcome, BuddyError> {
        let action_str = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| BuddyError::InvalidParams("missing string 'action'".into()))?;
        let care_action: CareAction = serde_json::from_value(Value::String(action_str.to_owned()))
            .map_err(|_| {
                BuddyError::InvalidParams(format!(
                    "invalid care action '{action_str}' (expected pet | feed | play | nap | wake)"
                ))
            })?;

        let now_ms = self.clock.now_ms();
        let delta = self.stats.apply_action(care_action);
        match care_action {
            CareAction::Nap => {
                if !self.sleeping {
                    self.last_care_tick_ms = now_ms;
                }
                self.sleeping = true;
                self.pose = "snoozing".to_owned();
                self.animation = self.resolve_animation_slug("snoozing");
                self.quip = Some("zzz...".to_owned());
                self.marker = Some("zzz".to_owned());
                self.transient_pose_until_ms = None;
            }
            CareAction::Wake => {
                if self.sleeping {
                    self.last_care_tick_ms = now_ms;
                }
                self.sleeping = false;
                self.pose = if delta.already_full {
                    "excited".to_owned()
                } else {
                    "cozy".to_owned()
                };
                self.animation = self.resolve_animation_slug("waving");
                self.quip = Some("wide awake!".to_owned());
                self.marker = if delta.already_full {
                    Some("sparkle".to_owned())
                } else {
                    None
                };
                self.transient_pose_until_ms =
                    Some(now_ms.saturating_add(TRANSIENT_POSE_DURATION_MS));
            }
            CareAction::Pet => {
                if self.sleeping {
                    self.last_care_tick_ms = now_ms;
                }
                self.sleeping = false;
                self.pose = if delta.already_full {
                    "excited".to_owned()
                } else {
                    "happy".to_owned()
                };
                self.animation = self.resolve_animation_slug("waving");
                self.quip = Some("*purr* thanks!".to_owned());
                self.marker = Some(if delta.already_full {
                    "sparkle".to_owned()
                } else {
                    "heart".to_owned()
                });
                self.transient_pose_until_ms =
                    Some(now_ms.saturating_add(TRANSIENT_POSE_DURATION_MS));
            }
            CareAction::Feed => {
                if self.sleeping {
                    self.last_care_tick_ms = now_ms;
                }
                self.sleeping = false;
                self.pose = if delta.already_full {
                    "excited".to_owned()
                } else {
                    "reacting".to_owned()
                };
                self.animation = self.resolve_animation_slug("waving");
                self.quip = Some("fed +15 energy!".to_owned());
                self.marker = Some(if delta.already_full {
                    "sparkle".to_owned()
                } else {
                    "snack".to_owned()
                });
                self.transient_pose_until_ms =
                    Some(now_ms.saturating_add(TRANSIENT_POSE_DURATION_MS));
            }
            CareAction::Play => {
                if self.sleeping {
                    self.last_care_tick_ms = now_ms;
                }
                self.sleeping = false;
                self.pose = "excited".to_owned();
                self.animation = self.resolve_animation_slug("waving");
                self.quip = Some("playtime +5 xp!".to_owned());
                self.marker = Some("sparkle".to_owned());
                self.transient_pose_until_ms =
                    Some(now_ms.saturating_add(TRANSIENT_POSE_DURATION_MS));
            }
        }
        self.brain.note_external_quip(now_ms);

        self.persist_profile()?;
        if let Some(ref db) = self.db {
            let _ = db.append_ledger(&NewLedgerEntry {
                buddy_id: &self.active_buddy_id,
                kind: &format!("care:{action_str}"),
                delta_happiness: delta.delta_happiness,
                delta_energy: delta.delta_energy,
                delta_xp: delta.delta_xp,
                score: None,
                metadata: Value::Object(Map::new()),
            })?;
        }

        let mut effects = BuddyEffects {
            state_dirty: true,
            ..BuddyEffects::default()
        };
        if let Some(cmd) = self
            .audio
            .play_cue(format!("buddy.care.{action_str}"), None, None)
        {
            effects.audio_cmds.push(cmd);
        }
        if self.active_minigame.is_none() {
            self.apply_hw_intents(&mut effects, true)?;
        }

        Ok(BuddyActionOutcome {
            result: to_json_map(&delta)?,
            effects,
        })
    }

    fn action_prop_event(
        &mut self,
        args: &Map<String, Value>,
    ) -> Result<BuddyActionOutcome, BuddyError> {
        let prop_id = args
            .get("prop_id")
            .and_then(Value::as_str)
            .ok_or_else(|| BuddyError::InvalidParams("missing string 'prop_id'".into()))?;
        let event_str = args
            .get("event")
            .and_then(Value::as_str)
            .ok_or_else(|| BuddyError::InvalidParams("missing string 'event'".into()))?;
        let event = parse_prop_trigger_event(event_str)?;
        let now_ms = self.clock.now_ms();

        let fsm = self
            .props
            .get_mut(prop_id)
            .ok_or_else(|| BuddyError::NotFound(format!("prop '{prop_id}' is not loaded")))?;
        let transition: Option<PropTransition> = fsm.handle_event(event, now_ms);
        let snapshot = fsm.snapshot();

        // Interacting with a biome prop fills Buddy's hearts (+1, clamped at HEARTS_MAX).
        let heart_delta = self.stats.fill_heart(0, 1);
        self.persist_profile()?;
        let mut effects = BuddyEffects {
            state_dirty: true,
            ..BuddyEffects::default()
        };
        if !self.sleeping {
            if heart_delta.already_full {
                self.pose = "excited".to_owned();
                self.animation = self.resolve_animation_slug("waving");
                self.marker = Some("sparkle".to_owned());
                self.transient_pose_until_ms =
                    Some(now_ms.saturating_add(TRANSIENT_POSE_DURATION_MS));
            } else {
                self.pose = "happy".to_owned();
                self.marker = Some("heart".to_owned());
                self.transient_pose_until_ms =
                    Some(now_ms.saturating_add(TRANSIENT_POSE_DURATION_MS));
            }
        }
        if let Some(ref tr) = transition {
            if let Some(ref cue) = tr.audio_cue {
                if let Some(cmd) = self
                    .audio
                    .play_cue(cue.clone(), None, Some(tr.prop_id.clone()))
                {
                    effects.audio_cmds.push(cmd);
                }
            }
        }
        if self.active_minigame.is_none() {
            self.apply_hw_intents(&mut effects, true)?;
        }

        let mut result = Map::new();
        result.insert("transitioned".into(), Value::Bool(transition.is_some()));
        result.insert(
            "transition".into(),
            serde_json::to_value(&transition)
                .map_err(|err| BuddyError::json("serialize prop transition", err))?,
        );
        result.insert(
            "snapshot".into(),
            serde_json::to_value(&snapshot)
                .map_err(|err| BuddyError::json("serialize prop snapshot", err))?,
        );
        result.insert("hearts".into(), Value::from(self.stats.hearts));
        result.insert(
            "stats".into(),
            serde_json::to_value(self.stats)
                .map_err(|err| BuddyError::json("serialize buddy stats", err))?,
        );
        Ok(BuddyActionOutcome { result, effects })
    }

    fn action_minigame_start(
        &mut self,
        args: &Map<String, Value>,
    ) -> Result<BuddyActionOutcome, BuddyError> {
        if !self.habitat_active() {
            return Err(BuddyError::Conflict(
                "cannot start mini-game while visual Buddy habitat is inactive".into(),
            ));
        }
        let game_id = args
            .get("game_id")
            .and_then(Value::as_str)
            .unwrap_or(CRABBY_JUMP_ID);
        let now_ms = self.clock.now_ms();
        let seed = args
            .get("seed")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| now_ms.max(1));

        let mut game = create_minigame(game_id)?;
        game.reset(seed);
        let frame = game.render_frame();

        if let Some(ref db) = self.db {
            self.minigame_high_score = db.high_score(&self.active_buddy_id, game.id())?;
        }

        let mut effects = BuddyEffects {
            state_dirty: true,
            ..BuddyEffects::default()
        };
        self.last_minigame_tick_ms = now_ms;
        self.minigame_game_over_until_ms = None;
        self.minigame_score_recorded = false;
        self.active_minigame = Some(game);
        self.publish_minigame_frame(&frame, &mut effects)?;

        Ok(BuddyActionOutcome {
            result: to_json_map(&frame)?,
            effects,
        })
    }

    fn action_minigame_input(
        &mut self,
        args: &Map<String, Value>,
    ) -> Result<BuddyActionOutcome, BuddyError> {
        let raw_input = args
            .get("input")
            .or_else(|| args.get("key"))
            .and_then(Value::as_str)
            .ok_or_else(|| BuddyError::InvalidParams("missing string 'input'".into()))?;
        let input = MiniGameInput::parse(raw_input)?;
        let now_ms = self.clock.now_ms();

        // While holding the GAME OVER banner, K1/K2 retries in place on Tier 2 and K3/quit exits.
        if self.minigame_game_over_until_ms.is_some() {
            let mut effects = BuddyEffects {
                state_dirty: true,
                ..BuddyEffects::default()
            };
            match input {
                MiniGameInput::Jump | MiniGameInput::Action => {
                    let frame = {
                        let game = self.active_minigame.as_mut().ok_or_else(|| {
                            BuddyError::Conflict("no active mini-game running".into())
                        })?;
                        game.reset(now_ms.max(1));
                        game.render_frame()
                    };
                    self.minigame_game_over_until_ms = None;
                    self.minigame_score_recorded = false;
                    self.last_minigame_tick_ms = now_ms;
                    self.publish_minigame_frame(&frame, &mut effects)?;
                    let step = MiniGameStepOutcome {
                        frame,
                        audio_cue: None,
                        ended: false,
                        xp_awarded: 0,
                    };
                    return Ok(BuddyActionOutcome {
                        result: to_json_map(&step)?,
                        effects,
                    });
                }
                MiniGameInput::Quit => {
                    let frame = self
                        .active_minigame
                        .take()
                        .ok_or_else(|| BuddyError::Conflict("no active mini-game running".into()))?
                        .render_frame();
                    self.minigame_game_over_until_ms = None;
                    self.minigame_score_recorded = false;
                    self.apply_hw_intents(&mut effects, true)?;
                    let step = MiniGameStepOutcome {
                        frame,
                        audio_cue: None,
                        ended: true,
                        xp_awarded: 0,
                    };
                    return Ok(BuddyActionOutcome {
                        result: to_json_map(&step)?,
                        effects,
                    });
                }
                MiniGameInput::Left | MiniGameInput::Right | MiniGameInput::Pause => {
                    let frame = self
                        .active_minigame
                        .as_ref()
                        .ok_or_else(|| BuddyError::Conflict("no active mini-game running".into()))?
                        .render_frame();
                    let step = MiniGameStepOutcome {
                        frame,
                        audio_cue: None,
                        ended: false,
                        xp_awarded: 0,
                    };
                    return Ok(BuddyActionOutcome {
                        result: to_json_map(&step)?,
                        effects: BuddyEffects::default(),
                    });
                }
            }
        }

        let step = {
            let game = self
                .active_minigame
                .as_mut()
                .ok_or_else(|| BuddyError::Conflict("no active mini-game running".into()))?;
            game.on_input(input, now_ms)
        };

        let mut effects = BuddyEffects {
            state_dirty: true,
            ..BuddyEffects::default()
        };
        self.apply_minigame_step(&step, &mut effects)?;

        Ok(BuddyActionOutcome {
            result: to_json_map(&step)?,
            effects,
        })
    }

    fn action_minigame_stop(&mut self) -> Result<BuddyActionOutcome, BuddyError> {
        let mut effects = BuddyEffects {
            state_dirty: true,
            ..BuddyEffects::default()
        };
        let stopped_score = if let Some(game) = self.active_minigame.take() {
            let score = game.score();
            if !self.minigame_score_recorded {
                let game_id = game.id().to_owned();
                let xp = (score / 5).max(1);
                self.record_minigame_finish(&game_id, score, xp)?;
            }
            Some(score)
        } else {
            None
        };
        self.minigame_game_over_until_ms = None;
        self.minigame_score_recorded = false;
        self.apply_hw_intents(&mut effects, true)?;
        let mut result = Map::new();
        result.insert("stopped".into(), Value::Bool(stopped_score.is_some()));
        if let Some(score) = stopped_score {
            result.insert("score".into(), Value::from(score));
        }
        Ok(BuddyActionOutcome { result, effects })
    }

    fn action_pack_reload(&mut self) -> Result<BuddyActionOutcome, BuddyError> {
        let now_ms = self.clock.now_ms();
        // Capture `was_habitat_active` BEFORE `force_rescan()` mutates the biome pack snapshot.
        let was_habitat_active = self.habitat_active();
        let bumped = self.watcher.force_rescan()?;
        let models_changed = self.watcher.take_models_changed();
        let mut effects = BuddyEffects {
            state_dirty: bumped.is_some() || models_changed,
            pack_updated: bumped.is_some(),
            ..BuddyEffects::default()
        };
        if bumped.is_some() {
            self.sync_from_pack_snapshot(now_ms)?;
            self.apply_habitat_transition(was_habitat_active, &mut effects)?;
        }
        if models_changed && self.brain.kind() == BrainKind::LocalLlm {
            self.brain.on_models_dir_changed();
        }
        let summary = self.pack_index_summary();
        Ok(BuddyActionOutcome {
            result: to_json_map(&summary)?,
            effects,
        })
    }

    fn action_config_sync(
        &mut self,
        args: &Map<String, Value>,
    ) -> Result<BuddyActionOutcome, BuddyError> {
        let effects = self.apply_config_map(args)?;
        let mut result = Map::new();
        result.insert(
            "brain".into(),
            Value::String(self.brain.kind().as_str().to_owned()),
        );
        result.insert("buddy_enabled".into(), Value::Bool(self.buddy_enabled));
        result.insert("habitat_active".into(), Value::Bool(self.habitat_active()));
        result.insert(
            "display_audio".into(),
            Value::Bool(self.audio.status().display_audio_enabled),
        );
        result.insert(
            "display_biome".into(),
            Value::String(self.display_biome.clone()),
        );
        result.insert(
            "active_buddy_id".into(),
            Value::String(self.active_buddy_id.clone()),
        );
        Ok(BuddyActionOutcome { result, effects })
    }

    fn action_observe_log(
        &mut self,
        args: &Map<String, Value>,
    ) -> Result<BuddyActionOutcome, BuddyError> {
        let event: BrainEvent =
            serde_json::from_value(Value::Object(args.clone())).map_err(|err| {
                BuddyError::InvalidParams(format!("invalid observe_log params: {err}"))
            })?;
        let (reaction, effects) = self.observe_log_event(&event)?;
        let mut result = Map::new();
        result.insert("reacted".into(), Value::Bool(reaction.is_some()));
        result.insert(
            "reaction".into(),
            serde_json::to_value(&reaction)
                .map_err(|err| BuddyError::json("serialize buddy reaction", err))?,
        );
        Ok(BuddyActionOutcome { result, effects })
    }

    /// Applies generic `config_kv` keys (`display.biome`, `buddy.enabled`, `buddy.brain`,
    /// `display.audio`, `buddy.active` / `buddy.species`); legacy `display.mode` keys are ignored.
    pub fn apply_config_map(
        &mut self,
        cfg: &Map<String, Value>,
    ) -> Result<BuddyEffects, BuddyError> {
        let mut effects = BuddyEffects::default();
        let was_habitat_active = self.habitat_active();
        let mut biome_changed = false;
        let mut enabled_changed = false;
        let mut brain_changed = false;
        let mut buddy_changed = false;

        if let Some(biome) = cfg.get("display.biome").and_then(Value::as_str) {
            let len = biome.chars().count();
            if len == 0 || len > 64 {
                return Err(BuddyError::InvalidParams(
                    "display.biome length must be 1..=64".into(),
                ));
            }
            let (effective_biome, legacy_scheme) = if let Some(specific) =
                owo_packs::resolve_legacy_minimal_scheme_override(biome)
            {
                (owo_packs::DEFAULT_BIOME_ID, Some(specific))
            } else if owo_packs::is_builtin_minimal_biome(biome) {
                (owo_packs::DEFAULT_BIOME_ID, None)
            } else {
                (biome, None)
            };
            if self.display_biome != effective_biome {
                self.display_biome = effective_biome.to_owned();
                biome_changed = true;
                effects.state_dirty = true;
            }
            if !cfg.contains_key("display.color_scheme") {
                if let Some(inferred) = legacy_scheme {
                    if self.display_color_scheme != inferred {
                        self.display_color_scheme = inferred.to_owned();
                        biome_changed = true;
                        effects.state_dirty = true;
                    }
                }
            }
        }
        if let Some(scheme) = cfg.get("display.color_scheme").and_then(Value::as_str) {
            let norm = scheme.trim().to_ascii_lowercase();
            if owo_packs::is_valid_color_scheme_slug(&norm) && self.display_color_scheme != norm {
                self.display_color_scheme = norm;
                biome_changed = true;
                effects.state_dirty = true;
            }
        }
        if let Some(custom_val) = cfg.get("display.custom_palette") {
            if custom_val.is_null() {
                if self.display_custom_palette.is_some() {
                    self.display_custom_palette = None;
                    biome_changed = true;
                    effects.state_dirty = true;
                }
            } else if owo_packs::validate_custom_palette_value(custom_val).is_ok() {
                if self.display_custom_palette.as_ref() != Some(custom_val) {
                    self.display_custom_palette = Some(custom_val.clone());
                    biome_changed = true;
                    effects.state_dirty = true;
                }
            } else {
                eprintln!(
                    "owo-buddyd: ignoring invalid display.custom_palette (failed WCAG AA / color check); keeping LKG"
                );
            }
        }
        if let Some(enabled) = cfg.get("buddy.enabled").and_then(Value::as_bool) {
            if self.buddy_enabled != enabled {
                self.buddy_enabled = enabled;
                enabled_changed = true;
                effects.state_dirty = true;
            }
        }
        if let Some(brain_str) = cfg.get("buddy.brain").and_then(Value::as_str) {
            let parsed = BrainKind::parse(brain_str)?;
            if self.brain.kind() != parsed {
                self.brain.set_kind(parsed);
                brain_changed = true;
                effects.state_dirty = true;
            }
        }
        // owod does not schema-check manifest keys, so a bad stored value is logged and ignored
        // rather than failing config apply (which would stop the daemon on every start).
        if let Some(raw) = cfg.get(CONFIG_KEY_QUIP_MIN_DWELL_MS) {
            match raw
                .as_u64()
                .filter(|ms| QUIP_MIN_DWELL_RANGE_MS.contains(ms))
            {
                Some(ms) => self.brain.set_quip_min_dwell_ms(ms),
                None => eprintln!(
                    "owo-buddyd: ignoring invalid {CONFIG_KEY_QUIP_MIN_DWELL_MS} {raw} \
                     (expected ms in {}..={}); keeping {} ms",
                    QUIP_MIN_DWELL_RANGE_MS.start(),
                    QUIP_MIN_DWELL_RANGE_MS.end(),
                    self.brain.quip_min_dwell_ms()
                ),
            }
        }
        if let Some(audio_on) = cfg.get("display.audio").and_then(Value::as_bool) {
            let cmds = self
                .audio
                .set_display_audio_enabled(audio_on, self.habitat_active());
            if !cmds.is_empty() {
                effects.audio_cmds.extend(cmds);
            }
            effects.state_dirty = true;
        }
        if let Some(active) = cfg
            .get("buddy.active")
            .or_else(|| cfg.get("buddy.species"))
            .and_then(Value::as_str)
        {
            let valid_slug = !active.is_empty()
                && active.len() <= 64
                && active
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
            if valid_slug && self.active_buddy_id != active {
                self.active_buddy_id = active.to_owned();
                if self.watcher.snapshot().buddies.contains_key(active) {
                    let now_ms = self.clock.now_ms();
                    self.sync_from_pack_snapshot(now_ms)?;
                } else {
                    self.active_buddy_label = format_buddy_label(active);
                }
                self.load_or_init_profile()?;
                buddy_changed = true;
                effects.state_dirty = true;
            }
        }

        if let Some(ref db) = self.db {
            if biome_changed {
                db.kv_set("display.biome", &Value::String(self.display_biome.clone()))?;
                db.kv_set(
                    "display.color_scheme",
                    &Value::String(self.display_color_scheme.clone()),
                )?;
                db.kv_set(
                    "display.custom_palette",
                    self.display_custom_palette
                        .as_ref()
                        .unwrap_or(&Value::Null),
                )?;
            }
            if brain_changed {
                db.kv_set(
                    "buddy.brain",
                    &Value::String(self.brain.kind().as_str().to_owned()),
                )?;
            }
            if buddy_changed {
                db.kv_set("buddy.active", &Value::String(self.active_buddy_id.clone()))?;
            }
        }

        self.apply_habitat_transition(was_habitat_active, &mut effects)?;

        if biome_changed || enabled_changed || buddy_changed {
            self.apply_hw_intents(&mut effects, buddy_changed)?;
        }

        Ok(effects)
    }

    fn apply_minigame_step(
        &mut self,
        step: &MiniGameStepOutcome,
        effects: &mut BuddyEffects,
    ) -> Result<(), BuddyError> {
        if let Some(ref cue) = step.audio_cue {
            if let Some(cmd) =
                self.audio
                    .play_cue(cue.clone(), None, Some(step.frame.game_id.clone()))
            {
                effects.audio_cmds.push(cmd);
            }
        }
        self.publish_minigame_frame(&step.frame, effects)?;
        if step.ended {
            if !self.minigame_score_recorded {
                let score = step.frame.score;
                let game_id = step.frame.game_id.clone();
                self.record_minigame_finish(&game_id, score, step.xp_awarded)?;
                self.minigame_score_recorded = true;
            }
            if step.frame.game_over {
                let now_ms = self.clock.now_ms();
                self.minigame_game_over_until_ms =
                    Some(now_ms.saturating_add(MINIGAME_GAME_OVER_HOLD_MS));
                effects.state_dirty = true;
            } else {
                self.active_minigame = None;
                self.minigame_game_over_until_ms = None;
                self.minigame_score_recorded = false;
                effects.state_dirty = true;
                self.apply_hw_intents(effects, true)?;
            }
        }
        Ok(())
    }

    fn publish_minigame_frame(
        &mut self,
        frame: &MiniGameFrame,
        effects: &mut BuddyEffects,
    ) -> Result<(), BuddyError> {
        if !self.shm_streams.is_empty() {
            let encoded = frame.encode_shm_bytes()?;
            let mut failed_ids = Vec::new();
            for (&stream_id, region) in &self.shm_streams {
                match region.write_slot(&encoded, 1) {
                    Ok(seq) => self.last_shm_seq = seq,
                    Err(_) => failed_ids.push(stream_id),
                }
            }
            // Drop any undersized or broken viewer stream without crashing the daemon.
            for id in failed_ids {
                let _ = self.shm_streams.remove(&id);
            }
        }
        let _ = frame;
        self.apply_hw_intents(effects, false)?;
        Ok(())
    }

    fn record_minigame_finish(
        &mut self,
        game_id: &str,
        score: u64,
        xp_awarded: u64,
    ) -> Result<(), BuddyError> {
        self.minigame_high_score = self.minigame_high_score.max(score);
        let delta = self.stats.apply(6, -5, xp_awarded);
        self.persist_profile()?;
        if let Some(ref db) = self.db {
            let _ = db.append_ledger(&NewLedgerEntry {
                buddy_id: &self.active_buddy_id,
                kind: &format!("minigame:{game_id}"),
                delta_happiness: delta.delta_happiness,
                delta_energy: delta.delta_energy,
                delta_xp: delta.delta_xp,
                score: Some(score),
                metadata: serde_json::json!({ "game_id": game_id }),
            })?;
        }
        Ok(())
    }

    fn sync_from_pack_snapshot(&mut self, now_ms: u64) -> Result<(), BuddyError> {
        let snap = self.watcher.snapshot().clone();

        if let Some(buddy) = snap
            .buddies
            .get(&self.active_buddy_id)
            .or_else(|| snap.buddies.values().next())
        {
            self.active_buddy_id.clone_from(&buddy.id);
            self.active_buddy_label.clone_from(&buddy.label);
            self.brain.set_buddy_persona(
                buddy.id.clone(),
                buddy.label.clone(),
                buddy.voice_prompt.clone(),
                Some(buddy.quips.clone()),
            )?;
        } else {
            self.active_buddy_id = FALLBACK_BUDDY_ID.to_owned();
            self.active_buddy_label = "OwO Bot".to_owned();
            self.brain.set_buddy_persona(
                FALLBACK_BUDDY_ID.to_owned(),
                "OwO Bot".to_owned(),
                None,
                None,
            )?;
        }

        // Rebuild PropFsm when a prop pack is new or its definition changed; preserve state otherwise.
        let mut next_props = BTreeMap::new();
        for (prop_id, prop_pack) in &snap.props {
            if let Some(existing) = self.props.remove(prop_id) {
                if existing.pack() == prop_pack {
                    next_props.insert(prop_id.clone(), existing);
                    continue;
                }
            }
            next_props.insert(prop_id.clone(), PropFsm::new(prop_pack.clone(), now_ms)?);
        }
        self.props = next_props;
        Ok(())
    }

    fn resolve_animation_slug(&self, requested: &str) -> String {
        let Some(buddy) = self.watcher.snapshot().buddies.get(&self.active_buddy_id) else {
            return requested.to_owned();
        };
        if buddy.sprite.animations.contains_key(requested) {
            return requested.to_owned();
        }
        if requested == "celebrate" && buddy.sprite.animations.contains_key("waving") {
            return "waving".to_owned();
        }
        if buddy.sprite.animations.contains_key("typing") {
            return "typing".to_owned();
        }
        if buddy.sprite.animations.contains_key("idle") {
            return "idle".to_owned();
        }
        buddy
            .sprite
            .animations
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| requested.to_owned())
    }

    fn load_or_init_profile(&mut self) -> Result<(), BuddyError> {
        let Some(ref db) = self.db else {
            return Ok(());
        };
        if let Some(row) = db.get_profile(&self.active_buddy_id)? {
            self.stats = row.stats.clamped();
            self.equipped_gear = row.equipped_gear;
        } else {
            self.equipped_gear.clear();
            self.persist_profile()?;
        }
        Ok(())
    }

    fn persist_profile(&self) -> Result<(), BuddyError> {
        let Some(ref db) = self.db else {
            return Ok(());
        };
        db.upsert_profile(&BuddyProfileRow {
            buddy_id: self.active_buddy_id.clone(),
            label: self.active_buddy_label.clone(),
            stats: self.stats.clamped(),
            equipped_gear: self.equipped_gear.clone(),
            updated_ts_ms: crate::db::now_unix_ms(),
        })
    }

    /// Processes an incoming `owod` notification envelope (`config.changed`, `events.event`,
    /// `event.emit`, `events.emit`, `state.delta`, `log.record`, `stream.close`, `hub.draining`).
    pub fn handle_notify(
        &mut self,
        method: &str,
        params: &Map<String, Value>,
    ) -> Result<BuddyEffects, BuddyError> {
        match method {
            "hub.draining" => Ok(BuddyEffects {
                hub_draining: true,
                ..BuddyEffects::default()
            }),
            "stream.close" => {
                if let Some(id) = params
                    .get("stream_id")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                {
                    self.detach_shm_stream(id);
                }
                Ok(BuddyEffects::default())
            }
            "config.changed" => {
                if let Some(Value::Object(patch)) =
                    params.get("config").or_else(|| params.get("patch"))
                {
                    return self.apply_config_map(patch);
                }
                Ok(BuddyEffects {
                    refresh_config: true,
                    ..BuddyEffects::default()
                })
            }
            "state.delta" => {
                let svc_id = params.get("service_id").and_then(Value::as_str);
                let key = params
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let payload = params.get("payload").and_then(Value::as_object);
                self.apply_watched_state_entry(svc_id, key, payload)
            }
            "events.event" | "event.emit" | "events.emit" => {
                let topic = params
                    .get("topic")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if topic == "config.changed" {
                    if let Some(Value::Object(patch)) = params
                        .get("payload")
                        .and_then(Value::as_object)
                        .and_then(|p| p.get("config").or_else(|| p.get("patch")))
                    {
                        return self.apply_config_map(patch);
                    }
                    return Ok(BuddyEffects {
                        refresh_config: true,
                        ..BuddyEffects::default()
                    });
                }
                if is_speak_status_topic(topic) {
                    let listening =
                        extract_speak_listening(params.get("payload").and_then(Value::as_object));
                    return Ok(self.set_speak_listening(listening));
                }
                if topic.starts_with("mux.") || topic.starts_with("pty.") {
                    let payload_obj = params.get("payload").and_then(Value::as_object);
                    let source_service = params
                        .get("source_service")
                        .or_else(|| params.get("service"))
                        .and_then(Value::as_str)
                        .unwrap_or(if topic.starts_with("pty.") {
                            "ptyd"
                        } else {
                            "mux"
                        });
                    let depth = parse_reaction_depth_fail_closed(params, payload_obj);
                    let summary = extract_sanitized_event_summary(params, payload_obj);
                    let event = BrainEvent::new(source_service, topic)
                        .with_message(summary)
                        .with_reaction_depth(depth);
                    return match self.observe_log_event(&event) {
                        Ok((_, effects)) => Ok(effects),
                        Err(BuddyError::CycleDetected(_)) => Ok(BuddyEffects::default()),
                        Err(err) => Err(err),
                    };
                }
                Ok(BuddyEffects::default())
            }
            "log.record" => {
                let service_name = params
                    .get("service")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let raw_kind = params
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let payload_obj = params.get("payload").and_then(Value::as_object);
                // When `owod` emits `LogKind::Event` ("event"), extract semantic event slug from
                // `payload.event` (e.g. `"macro.fired"`, `"build_green"`, `"build_fail"`).
                let effective_kind = if raw_kind == "event" {
                    payload_obj
                        .and_then(|p| p.get("event").or_else(|| p.get("topic")))
                        .and_then(Value::as_str)
                        .unwrap_or(raw_kind)
                } else {
                    raw_kind
                };
                let message = params
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let depth = parse_reaction_depth_fail_closed(params, payload_obj);
                let event = BrainEvent::new(service_name, effective_kind)
                    .with_message(message)
                    .with_reaction_depth(depth);
                match self.observe_log_event(&event) {
                    Ok((_, effects)) => Ok(effects),
                    Err(BuddyError::CycleDetected(_)) => Ok(BuddyEffects::default()),
                    Err(err) => Err(err),
                }
            }
            _ => Ok(BuddyEffects::default()),
        }
    }

    fn apply_watched_state_entry(
        &mut self,
        service_id: Option<&str>,
        key: &str,
        payload: Option<&Map<String, Value>>,
    ) -> Result<BuddyEffects, BuddyError> {
        if key == "hw.display_active" && matches!(service_id, None | Some("hw")) {
            // When `hw` explicitly reports `terminal_connected`, gate ambient push on an actual
            // connected physical/virtual/sim display so disconnected hosts emit zero `hw.draw` RPCs.
            let delta = parse_hw_display_state_delta(payload);
            return self.apply_hw_display_state_delta(delta);
        }
        if is_speak_status_state_key(service_id, key) {
            let listening = extract_speak_listening(payload);
            return Ok(self.set_speak_listening(listening));
        }
        Ok(BuddyEffects::default())
    }
}

fn is_speak_status_topic(topic: &str) -> bool {
    matches!(topic, "speak.status" | "speak.state")
}

fn is_speak_status_state_key(service_id: Option<&str>, key: &str) -> bool {
    match service_id {
        Some("speak") => matches!(key, "speak.status" | "speak.state" | "status"),
        None => matches!(key, "speak.status" | "speak.state"),
        _ => false,
    }
}

fn extract_speak_listening(payload: Option<&Map<String, Value>>) -> bool {
    payload
        .and_then(|p| p.get("state").or_else(|| p.get("status")))
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("listening"))
}

fn extract_sanitized_event_summary(
    params: &Map<String, Value>,
    payload: Option<&Map<String, Value>>,
) -> String {
    const KEYS: &[&str] = &["summary", "message", "command", "biome", "title", "status"];
    let raw = payload
        .and_then(|p| {
            KEYS.iter()
                .find_map(|k| p.get(*k).and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            params
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();
    crate::llm_worker::sanitize_ambient_summary(raw, crate::llm_worker::MAX_AMBIENT_SUMMARY_CHARS)
}

/// Fail-closed `reaction_depth` extractor: saturates `u64` (`>= 255 -> 255`), checks both
/// top-level and `payload.reaction_depth`, and returns `u8::MAX` if present with a non-integer type.
fn parse_reaction_depth_fail_closed(
    params: &Map<String, Value>,
    payload: Option<&Map<String, Value>>,
) -> u8 {
    let raw = params
        .get("reaction_depth")
        .or_else(|| payload.and_then(|p| p.get("reaction_depth")));
    match raw {
        None | Some(Value::Null) => 0,
        Some(Value::Number(num)) => match num.as_u64() {
            Some(v) => v.min(u64::from(u8::MAX)) as u8,
            None => u8::MAX,
        },
        Some(_) => u8::MAX,
    }
}

#[derive(Debug, Clone)]
enum PendingOutboundReq {
    ConfigGet,
    HwLeaseAcquire { tier: u8, generation: u64 },
    HwAssetUpload { digest: String },
    HwDraw { lease_id: String },
    HwLeaseRelease,
}

/// Runs the outbound-only `owo-buddyd` (`service_id = "buddy"`) service loop over `owod.sock`,
/// reconnecting via `owo_ctl::ProductDaemonRunner` on hub hangup/EOF or `hub.draining` and
/// exiting cleanly only on explicit shutdown (SIGTERM or `lifecycle.quit`) or fail-closed on
/// security/fatal errors.
pub fn run_owod_service_loop(
    socket_path: &Path,
    service: Arc<Mutex<BuddyService>>,
    shutdown: Arc<AtomicBool>,
) -> Result<DaemonExitReason, BuddyError> {
    run_owod_service_loop_with_stop(socket_path, service, &shutdown)
}

/// Same as [`run_owod_service_loop`], accepting any `&AtomicBool` shutdown flag (such as a
/// process-global `SIGINT`/`SIGTERM` static).
pub fn run_owod_service_loop_with_stop(
    socket_path: &Path,
    service: Arc<Mutex<BuddyService>>,
    shutdown: &AtomicBool,
) -> Result<DaemonExitReason, BuddyError> {
    run_owod_service_loop_with_wake(socket_path, service, shutdown, None)
}

/// Runs `owo-buddyd` against `owod.sock` on a zero-wakeup [`owo_ctl::EventReactor`] with an optional
/// async-signal-safe [`owo_ctl::WakePipe`] read descriptor (`0 Hz` indefinite `kqueue` wait
/// when idle, woken by `owod.sock`, `FSEvents`, `LlmWorker`, `IOPS` power callback, and
/// `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE`).
pub fn run_owod_service_loop_with_wake(
    socket_path: &Path,
    service: Arc<Mutex<BuddyService>>,
    shutdown: &AtomicBool,
    wake_fd: Option<RawFd>,
) -> Result<DaemonExitReason, BuddyError> {
    let mut exit_reason = DaemonExitReason::ShutdownSignal;
    let mut last_logged_err: Option<String> = None;
    let mut runner = owo_ctl::ProductDaemonRunner::new_uptime(
        owo_ctl::BackoffConfig::default(),
        0x4255_4444_u64 ^ u64::from(std::process::id()),
    )
    .with_socket_path(socket_path);

    let runner_exit = runner.run_stateful(
        shutdown,
        &mut exit_reason,
        |_, session_state| match connect_buddy_session(socket_path, &service, session_state) {
            Ok(live) => {
                last_logged_err = None;
                Ok(live)
            }
            Err(BuddyError::Ctl(err)) => {
                let msg = err.to_string();
                if last_logged_err.as_deref() != Some(msg.as_str()) {
                    eprintln!("owo-buddyd: hub connect/register failed: {msg}");
                    last_logged_err = Some(msg);
                }
                Err(DaemonStepError::Ctl(err))
            }
            Err(err) => Err(DaemonStepError::Fatal(err)),
        },
        |exit_reason, session_state, mut live| {
            if let Some(exit) = live.host.take_pending_exit() {
                live.host.save_session_state(session_state);
                if matches!(exit, owo_ctl::SessionExit::Shutdown) {
                    *exit_reason = DaemonExitReason::ShutdownSignal;
                }
                return Ok(exit);
            }
            let res = serve_buddy_session_inner(&mut live, &service, shutdown, wake_fd, exit_reason);
            live.host.save_session_state(session_state);
            match res {
                Ok(exit) => Ok(exit),
                Err(BuddyError::Ctl(err)) if err.is_peer_closed() => {
                    Ok(owo_ctl::SessionExit::Disconnected)
                }
                Err(BuddyError::Ctl(err)) => Err(DaemonStepError::Ctl(err)),
                Err(err) => Err(DaemonStepError::Fatal(err)),
            }
        },
    )?;

    if runner_exit == owo_ctl::RunnerExit::SecurityHalted {
        let err = BuddyError::Ctl(owo_ctl::CtlError::PeerAuth(
            runner.last_error().map_or_else(
                || "hub peer security check failed".to_owned(),
                ToString::to_string,
            ),
        ));
        return Err(err);
    }
    if exit_reason == DaemonExitReason::ShutdownSignal {
        if let Ok(mut guard) = service.lock() {
            let _ = guard.shutdown_cleanly();
        }
    }
    Ok(exit_reason)
}

#[derive(Debug, Default, Clone, Copy)]
struct HubObservedKeys {
    brain: bool,
    color_scheme: bool,
    custom_palette: bool,
}

fn apply_authoritative_hub_config_map(
    service: &mut BuddyService,
    cfg_map: &Map<String, Value>,
    saw: &mut HubObservedKeys,
) -> Result<BuddyEffects, BuddyError> {
    let mut patched: Option<Map<String, Value>> = None;

    if cfg_map.contains_key("buddy.brain") {
        saw.brain = true;
    } else if saw.brain {
        saw.brain = false;
        patched
            .get_or_insert_with(|| cfg_map.clone())
            .insert(
                "buddy.brain".into(),
                Value::String(BrainKind::Code.as_str().to_owned()),
            );
    }

    if cfg_map.contains_key("display.color_scheme") {
        saw.color_scheme = true;
    } else if saw.color_scheme {
        saw.color_scheme = false;
        let inferred = cfg_map
            .get("display.biome")
            .and_then(Value::as_str)
            .and_then(owo_packs::resolve_legacy_minimal_scheme_override)
            .unwrap_or(owo_packs::DEFAULT_COLOR_SCHEME_ID);
        patched
            .get_or_insert_with(|| cfg_map.clone())
            .insert(
                "display.color_scheme".into(),
                Value::String(inferred.to_owned()),
            );
    }

    if cfg_map.contains_key("display.custom_palette") {
        saw.custom_palette = true;
    } else if saw.custom_palette {
        saw.custom_palette = false;
        patched
            .get_or_insert_with(|| cfg_map.clone())
            .insert("display.custom_palette".into(), Value::Null);
    }

    service.apply_config_map(patched.as_ref().unwrap_or(cfg_map))
}

/// Live `owod.sock` session state owned by [`run_owod_service_loop_with_wake`].
struct BuddyLiveSession {
    /// Persistent full-duplex `owod.sock` connection host.
    host: DaemonHost<std::os::unix::net::UnixStream>,
    /// In-flight asynchronous outbound requests keyed by odd request ID.
    pending_reqs: HashMap<u64, PendingOutboundReq>,
    /// Hub-assigned client ID used to suppress our own `config.changed` echoes.
    self_client_id: String,
    /// Highest `config_rev` observed or committed on this session.
    last_applied_config_rev: u64,
    /// Tracks hub-observed keys so `owo config undo` / `rollback 0` deletions revert cleanly.
    saw_hub_keys: HubObservedKeys,
}

fn connect_buddy_session(
    socket_path: &Path,
    service: &Arc<Mutex<BuddyService>>,
    session_state: &mut DaemonSessionState,
) -> Result<BuddyLiveSession, BuddyError> {
    let pid = std::process::id().max(1);
    let hello = HelloParams::product(
        BUDDY_SERVICE_ID,
        env!("CARGO_PKG_VERSION"),
        &["commands", "state", "events", "config.set"],
        &[FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS],
    );
    let (host, (pending_reqs, self_client_id, last_applied_config_rev, saw_hub_keys)) =
        DaemonHost::connect_and_init_with_state(
            socket_path,
            Duration::from_secs(5),
            &PeerAuthPolicy::default(),
            &hello,
            session_state,
            |host| -> Result<_, BuddyError> {
                host.set_drain_unexpected_stream_fds(false);
                let self_client_id = host
                    .hello()
                    .client_id
                    .clone()
                    .unwrap_or_else(|| hello.client.instance_id.clone());

                // 1. Subscribe to `config.changed`, `speak.*`, `mux.*`, and `pty.*` BEFORE initial
                //    `config.get` so writes committed during handshake are never missed.
                let ev_sub_out = match host.subscribe_events_with_cursor(vec![
                    "config.changed".to_owned(),
                    "speak.*".to_owned(),
                    "mux.*".to_owned(),
                    "pty.*".to_owned(),
                ]) {
                    Ok(out) => out,
                    Err(_) if host.has_pending_exit() => {
                        return Ok((
                            HashMap::new(),
                            self_client_id,
                            host.hello().snapshot.config_rev,
                            HubObservedKeys::default(),
                        ));
                    }
                    Err(err) => return Err(BuddyError::Ctl(err)),
                };

                // 2. Fetch initial config before registering so biome / buddy.enabled / brain are live,
                //    preserving any HW lease release / audio stop effects on reconnect.
                let mut startup_hw_effects = BuddyEffects::default();
                let cfg_res = match host.call("config.get", Map::new()) {
                    Ok(res) => res,
                    Err(_) if host.has_pending_exit() => {
                        return Ok((
                            HashMap::new(),
                            self_client_id,
                            host.hello().snapshot.config_rev,
                            HubObservedKeys::default(),
                        ));
                    }
                    Err(err) => return Err(BuddyError::Ctl(err)),
                };
                let mut last_applied_config_rev = cfg_res
                    .get("config_rev")
                    .and_then(Value::as_u64)
                    .unwrap_or(host.hello().snapshot.config_rev);
                let mut saw_hub_keys = HubObservedKeys::default();
                if let Some(Value::Object(cfg_map)) = cfg_res.get("config") {
                    let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                    let cfg_eff =
                        apply_authoritative_hub_config_map(&mut guard, cfg_map, &mut saw_hub_keys)?;
                    startup_hw_effects.hw_calls.extend(cfg_eff.hw_calls);
                    startup_hw_effects.audio_cmds.extend(cfg_eff.audio_cmds);
                }

                let mut log_sub = Map::new();
                log_sub.insert(
                    "exclude_service".into(),
                    Value::String(BUDDY_SERVICE_ID.to_owned()),
                );
                match host.call("log.subscribe", log_sub) {
                    Ok(_) => {}
                    Err(_) if host.has_pending_exit() => {
                        return Ok((
                            HashMap::new(),
                            self_client_id,
                            last_applied_config_rev,
                            saw_hub_keys,
                        ));
                    }
                    Err(err) => return Err(BuddyError::Ctl(err)),
                }

                for service_id in ["hw", "speak"] {
                    let watch_out = match host.watch_state_with_cursor(
                        Some(service_id.to_owned()),
                        None,
                        None,
                    ) {
                        Ok(out) => out,
                        Err(_) if host.has_pending_exit() => {
                            return Ok((
                                HashMap::new(),
                                self_client_id,
                                last_applied_config_rev,
                                saw_hub_keys,
                            ));
                        }
                        Err(err) => return Err(BuddyError::Ctl(err)),
                    };
                    let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                    for entry in &watch_out.result.snapshot {
                        let eff = guard.apply_watched_state_entry(
                            Some(entry.service_id.as_str()),
                            &entry.key,
                            Some(&entry.payload),
                        )?;
                        startup_hw_effects.hw_calls.extend(eff.hw_calls);
                        startup_hw_effects.audio_cmds.extend(eff.audio_cmds);
                    }
                }
                if ev_sub_out.resync_required {
                    match host.resync_state_and_config(&[
                        (Some("hw".to_owned()), None),
                        (Some("speak".to_owned()), None),
                    ]) {
                        Ok(snap) => {
                            let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                            for entry in &snap.state_entries {
                                let eff = guard.apply_watched_state_entry(
                                    Some(entry.service_id.as_str()),
                                    &entry.key,
                                    Some(&entry.payload),
                                )?;
                                startup_hw_effects.hw_calls.extend(eff.hw_calls);
                                startup_hw_effects.audio_cmds.extend(eff.audio_cmds);
                            }
                            if let Some(cfg_map) = snap.config.as_ref() {
                                let cfg_eff = apply_authoritative_hub_config_map(
                                    &mut guard,
                                    cfg_map,
                                    &mut saw_hub_keys,
                                )?;
                                startup_hw_effects.hw_calls.extend(cfg_eff.hw_calls);
                                startup_hw_effects.audio_cmds.extend(cfg_eff.audio_cmds);
                            }
                            if let Some(rev) = snap.config_rev {
                                last_applied_config_rev = last_applied_config_rev.max(rev);
                            }
                        }
                        Err(_) if host.has_pending_exit() => {
                            return Ok((
                                HashMap::new(),
                                self_client_id,
                                last_applied_config_rev,
                                saw_hub_keys,
                            ));
                        }
                        Err(err) if owo_ctl::is_security_error(&err) => {
                            return Err(BuddyError::Ctl(err));
                        }
                        Err(_) => {}
                    }
                }

                // 5. Register `service_id = "buddy"` + `AbilityManifest` LAST so `service.call` cannot race
                // with the startup `host.call(...)` exchanges above.
                let reg = RegisterParams {
                    service_id: BUDDY_SERVICE_ID.to_owned(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    abilities: build_ability_manifest(),
                    capabilities: vec![
                        "commands".into(),
                        "state".into(),
                        "events".into(),
                        "config.set".into(),
                    ],
                    pid,
                    host_id: None,
                    extra: Map::new(),
                };
                if let Err(err) = host.register(&reg).map(|_| ()) {
                    if host.has_pending_exit() {
                        return Ok((
                            HashMap::new(),
                            self_client_id,
                            last_applied_config_rev,
                            saw_hub_keys,
                        ));
                    }
                    return Err(BuddyError::Ctl(err));
                }

                let mut pending_reqs: HashMap<u64, PendingOutboundReq> = HashMap::new();

                let max_frame_bytes = host.max_frame_bytes();
                {
                    let guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                    publish_all_states(host.stream_mut(), &guard, max_frame_bytes)?;
                }
                let _ = host.publish_config_applied(BUDDY_SERVICE_ID, last_applied_config_rev);
                flush_effects(host, service, &startup_hw_effects, &mut pending_reqs)?;

                Ok((
                    pending_reqs,
                    self_client_id,
                    last_applied_config_rev,
                    saw_hub_keys,
                ))
            },
        )?;

    Ok(BuddyLiveSession {
        host,
        pending_reqs,
        self_client_id,
        last_applied_config_rev,
        saw_hub_keys,
    })
}

fn send_clean_self_stop(host: &mut DaemonHost<std::os::unix::net::UnixStream>) {
    let mut params = Map::new();
    params.insert(
        "service_id".into(),
        Value::String(BUDDY_SERVICE_ID.to_owned()),
    );
    params.insert("self_stop".into(), Value::Bool(true));
    let _ = host
        .stream_mut()
        .set_read_timeout(Some(Duration::from_secs(1)));
    let _ = host
        .stream_mut()
        .set_write_timeout(Some(Duration::from_secs(1)));
    if let Err(err) = host.call("service.stop", params) {
        if !err.is_peer_closed() {
            eprintln!("owo-buddyd: clean service.stop failed (continuing exit): {err}");
        }
    }
}

/// Returns `true` when an incoming `config.changed` notification is an echo of our own
/// already-applied `config.set` at or below `last_applied_config_rev`.
fn is_self_config_changed_echo(
    method: &str,
    params: &Map<String, Value>,
    self_client_id: &str,
    last_applied_config_rev: u64,
) -> bool {
    let payload = match method {
        "config.changed" => Some(params),
        "events.event" | "event.emit" | "events.emit"
            if params.get("topic").and_then(Value::as_str) == Some("config.changed") =>
        {
            params.get("payload").and_then(Value::as_object)
        }
        _ => None,
    };
    let Some(obj) = payload else {
        return false;
    };
    let origin = obj.get("origin_client_id").and_then(Value::as_str);
    let rev = obj.get("config_rev").and_then(Value::as_u64);
    origin == Some(self_client_id) && rev.is_some_and(|r| r <= last_applied_config_rev)
}

/// Validates owner-side hub `config.set` entries before mutating local daemon state (`PROG-064`).
fn validate_owner_config_write(
    action: &str,
    arguments: &Map<String, Value>,
) -> Result<Vec<(String, Value)>, BuddyError> {
    let stripped = action.strip_prefix("buddy.").unwrap_or(action);
    if stripped != "set_brain" {
        return Ok(Vec::new());
    }
    let raw = arguments
        .get("brain")
        .and_then(Value::as_str)
        .ok_or_else(|| BuddyError::InvalidParams("missing string 'brain'".into()))?;
    let kind = BrainKind::parse(raw)?;
    Ok(vec![(
        "buddy.brain".to_owned(),
        Value::String(kind.as_str().to_owned()),
    )])
}

/// Serializes owner-scoped `config.set` parameters tagged with `client_id` for echo suppression
/// and optional optimistic `expected_rev` concurrency guard.
fn build_owner_config_set_params(
    entries: &[(String, Value)],
    client_id: &str,
    expected_rev: Option<u64>,
) -> Map<String, Value> {
    let items: Vec<Value> = entries
        .iter()
        .map(|(k, v)| serde_json::json!({ "key": k, "value": v }))
        .collect();
    let mut params = Map::new();
    params.insert("entries".into(), Value::Array(items));
    params.insert("client_id".into(), Value::String(client_id.to_owned()));
    if let Some(rev) = expected_rev {
        params.insert("expected_rev".into(), Value::from(rev));
    }
    params
}

fn serve_buddy_session_inner(
    session: &mut BuddyLiveSession,
    service: &Arc<Mutex<BuddyService>>,
    shutdown: &AtomicBool,
    wake_fd: Option<RawFd>,
    exit_reason: &mut DaemonExitReason,
) -> Result<owo_ctl::SessionExit, BuddyError> {
    let host = &mut session.host;
    let pending_reqs = &mut session.pending_reqs;
    let self_client_id = session.self_client_id.as_str();
    let last_applied_config_rev = &mut session.last_applied_config_rev;
    let saw_hub_keys = &mut session.saw_hub_keys;

    let power_dirty = Arc::new(AtomicBool::new(true));
    #[cfg(target_os = "macos")]
    let mut _power_watcher: Option<
        crate::llm_worker::macos_power_and_pressure::PowerSourceWatcher,
    > = None;

    struct WakerCleanupGuard<'a>(&'a Arc<Mutex<BuddyService>>);
    impl Drop for WakerCleanupGuard<'_> {
        fn drop(&mut self) {
            if let Ok(mut guard) = self.0.lock() {
                guard.set_event_waker(None);
            }
        }
    }
    let session_wakeups = Arc::new(std::sync::atomic::AtomicU64::new(0));
    struct WakeupsRecordGuard<'a> {
        service: &'a Arc<Mutex<BuddyService>>,
        counter: Arc<std::sync::atomic::AtomicU64>,
    }
    impl Drop for WakeupsRecordGuard<'_> {
        fn drop(&mut self) {
            if let Ok(mut guard) = self.service.lock() {
                guard.last_session_wakeups = self.counter.load(Ordering::Acquire);
            }
        }
    }
    let _wakeups_guard = WakeupsRecordGuard {
        service,
        counter: Arc::clone(&session_wakeups),
    };
    let _waker_cleanup = WakerCleanupGuard(service);

    let mut lifecycle_quit = false;
    let outcome = host.run_reactor_with_options::<BuddyError, _, _>(
        shutdown,
        ReactorOptions {
            wake_fd,
            extra_fds: &[],
            wakeups_counter: Some(&session_wakeups),
        },
        |waker| {
            #[cfg(target_os = "macos")]
            {
                _power_watcher =
                    crate::llm_worker::macos_power_and_pressure::PowerSourceWatcher::start(
                        waker.clone(),
                        Arc::clone(&power_dirty),
                    );
            }
            if let Ok(mut guard) = service.lock() {
                guard.set_event_waker(Some(waker));
            }
        },
        |host, step| match step {
            ReactorStep::Tick => {
                let tick_effects = {
                    let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                    if power_dirty.swap(false, Ordering::AcqRel) {
                        guard.refresh_battery_status();
                    }
                    guard.tick()?
                };
                flush_effects(host, service, &tick_effects, pending_reqs)?;
                let poll_timeout = {
                    let guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                    guard.idle_poll_timeout()
                };
                let effective_timeout = if wake_fd.is_some() {
                    poll_timeout
                } else {
                    let cap = Duration::from_millis(50);
                    Some(poll_timeout.map_or(cap, |t| t.min(cap)))
                };
                Ok(StepAction::Wait(effective_timeout))
            }
            ReactorStep::ExtraFd { .. } => Ok(StepAction::Continue),
            ReactorStep::Event(host_ev) => match host_ev {
                HostEvent::Exit(exit) => {
                    if matches!(exit, owo_ctl::SessionExit::Shutdown) {
                        lifecycle_quit = true;
                    }
                    Ok(StepAction::Exit(exit))
                }
                HostEvent::StreamOpen(PendingStreamOpen { notify, fd, .. }) => {
                    if resolve_stream_fd_kind(&notify) == Some(StreamFdKind::Shm) {
                        if let Ok(region) = ShmRegion::map_from_fd(&fd, true) {
                            let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                            let _ = guard.attach_shm_stream(notify.stream_id, region);
                        }
                    } else {
                        drop(fd);
                    }
                    Ok(StepAction::Continue)
                }
                HostEvent::Notify {
                    method,
                    params,
                    sync,
                    ..
                } => {
                    if method == "stream.open" {
                        return Ok(StepAction::Continue);
                    }
                    if matches!(sync, SyncStep::ResyncRequired) {
                        let snap = host.resync_state_and_config(&[
                            (Some("hw".to_owned()), None),
                            (Some("speak".to_owned()), None),
                        ])?;
                        let mut resync_effects = BuddyEffects::default();
                        {
                            let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                            for entry in &snap.state_entries {
                                let eff = guard.apply_watched_state_entry(
                                    Some(entry.service_id.as_str()),
                                    &entry.key,
                                    Some(&entry.payload),
                                )?;
                                resync_effects.hw_calls.extend(eff.hw_calls);
                                resync_effects.audio_cmds.extend(eff.audio_cmds);
                            }
                            if let Some(cfg_map) = snap.config.as_ref() {
                                match apply_authoritative_hub_config_map(
                                    &mut guard,
                                    cfg_map,
                                    saw_hub_keys,
                                ) {
                                    Ok(cfg_eff) => {
                                        resync_effects.hw_calls.extend(cfg_eff.hw_calls);
                                        resync_effects.audio_cmds.extend(cfg_eff.audio_cmds);
                                        resync_effects.state_dirty |= cfg_eff.state_dirty;
                                        if let Some(rev) = snap.config_rev {
                                            *last_applied_config_rev =
                                                (*last_applied_config_rev).max(rev);
                                            let _ = host.publish_config_applied(
                                                BUDDY_SERVICE_ID,
                                                *last_applied_config_rev,
                                            );
                                        }
                                    }
                                    Err(err) => {
                                        let _ = host.publish_config_apply_error(
                                            BUDDY_SERVICE_ID,
                                            snap.config_rev,
                                            &err.to_string(),
                                        );
                                    }
                                }
                            } else if let Some(rev) = snap.config_rev {
                                *last_applied_config_rev = (*last_applied_config_rev).max(rev);
                                let _ = host.publish_config_applied(
                                    BUDDY_SERVICE_ID,
                                    *last_applied_config_rev,
                                );
                            }
                        }
                        flush_effects(host, service, &resync_effects, pending_reqs)?;
                    } else if is_self_config_changed_echo(
                        &method,
                        &params,
                        self_client_id,
                        *last_applied_config_rev,
                    ) {
                        return Ok(StepAction::Continue);
                    } else {
                        let effects = {
                            let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                            guard.handle_notify(&method, &params)?
                        };
                        flush_effects(host, service, &effects, pending_reqs)?;
                    }
                    Ok(StepAction::Continue)
                }
                HostEvent::Request { id, method, params } => {
                    if method == "service.call" {
                        let call = match ForwardedServiceCall::from_params_map(params) {
                            Ok(c) => c,
                            Err(err) => {
                                host.reply_err(id, err.to_error_object())?;
                                return Ok(StepAction::Continue);
                            }
                        };
                        let now_mono_ms = UptimeClock::new().now_ms();
                        let idem_token: Option<IdempotencyReservation> =
                            if let Some(key) = call.idempotency_key.as_deref() {
                                match host.idempotency_mut().begin(
                                    &call.caller_identity(),
                                    &call.action,
                                    key,
                                    &call.arguments,
                                    now_mono_ms,
                                ) {
                                    IdempotencyDecision::Execute(tok) => Some(tok),
                                    IdempotencyDecision::ReplayOk(cached) => {
                                        host.reply_ok(id, cached)?;
                                        return Ok(StepAction::Continue);
                                    }
                                    IdempotencyDecision::ReplayErr(err_obj)
                                    | IdempotencyDecision::Conflict(err_obj)
                                    | IdempotencyDecision::InFlight(err_obj) => {
                                        host.reply_err(id, err_obj)?;
                                        return Ok(StepAction::Continue);
                                    }
                                }
                            } else {
                                None
                            };

                        // Validate and commit hub-owned `buddy.*` config BEFORE mutating local
                        // brain/weights or `buddy.db` (`PROG-064`) so a rejected `config.set` leaves
                        // local state completely untouched and never triggers spurious model unloads.
                        let pre_config_entries =
                            match validate_owner_config_write(&call.action, &call.arguments) {
                                Ok(entries) => entries,
                                Err(err) => {
                                    let err_obj = err.to_error_object();
                                    if let Some(tok) = idem_token {
                                        host.idempotency_mut().complete_err(
                                            tok,
                                            err_obj.clone(),
                                            now_mono_ms,
                                        );
                                    }
                                    host.reply_err(id, err_obj)?;
                                    return Ok(StepAction::Continue);
                                }
                            };
                        let mut need_config_resync = false;
                        if !pre_config_entries.is_empty() {
                            let mut attempted_rev = (*last_applied_config_rev > 0)
                                .then_some(*last_applied_config_rev);
                            let mut config_set_res = None;
                            for attempt in 0..2u8 {
                                let cfg_params = build_owner_config_set_params(
                                    &pre_config_entries,
                                    self_client_id,
                                    attempted_rev,
                                );
                                match host.call("config.set", cfg_params) {
                                    Ok(cfg_res) => {
                                        config_set_res = Some(Ok(cfg_res));
                                        break;
                                    }
                                    Err(owo_ctl::CtlError::Remote(err_obj))
                                        if err_obj.code == ErrorCode::Conflict && attempt == 0 =>
                                    {
                                        // Only retry when Conflict supplies a concrete `current_rev`;
                                        // never fall back to unguarded `expected_rev: None`.
                                        let Some(cur_rev) = err_obj
                                            .data
                                            .as_ref()
                                            .and_then(|d| d.get("current_rev"))
                                            .and_then(Value::as_u64)
                                        else {
                                            config_set_res = Some(Err(owo_ctl::CtlError::Remote(
                                                err_obj.with_retryable(true),
                                            )));
                                            break;
                                        };
                                        attempted_rev = Some(cur_rev);
                                        need_config_resync = true;
                                    }
                                    Err(err) => {
                                        config_set_res = Some(Err(err));
                                        break;
                                    }
                                }
                            }
                            match config_set_res.unwrap_or_else(|| {
                                Err(owo_ctl::CtlError::Remote(owo_ctl::ErrorObject::new(
                                    ErrorCode::Conflict,
                                    "config.set conflict",
                                )))
                            }) {
                                Ok(cfg_res) => {
                                    saw_hub_keys.brain = true;
                                    if let Some(rev) =
                                        cfg_res.get("config_rev").and_then(Value::as_u64)
                                    {
                                        let prev_rev = *last_applied_config_rev;
                                        *last_applied_config_rev = prev_rev.max(rev);
                                        if rev > prev_rev.saturating_add(1)
                                            || pending_reqs
                                                .values()
                                                .any(|p| matches!(p, PendingOutboundReq::ConfigGet))
                                        {
                                            need_config_resync = true;
                                        }
                                    }
                                }
                                Err(owo_ctl::CtlError::Remote(err_obj)) => {
                                    let security_ctl = owo_ctl::CtlError::Remote(err_obj.clone());
                                    if owo_ctl::is_security_error(&security_ctl) {
                                        if let Some(tok) = idem_token {
                                            host.idempotency_mut().abort(tok);
                                        }
                                        return Err(BuddyError::Ctl(security_ctl));
                                    }
                                    if let Some(tok) = idem_token {
                                        host.idempotency_mut().complete_err(
                                            tok,
                                            err_obj.clone(),
                                            now_mono_ms,
                                        );
                                    }
                                    host.reply_err(id, err_obj)?;
                                    return Ok(StepAction::Continue);
                                }
                                Err(err) => {
                                    if let Some(tok) = idem_token {
                                        host.idempotency_mut().abort(tok);
                                    }
                                    if let Some(exit) = host.take_pending_exit() {
                                        if matches!(exit, owo_ctl::SessionExit::Shutdown) {
                                            lifecycle_quit = true;
                                        }
                                        return Ok(StepAction::Exit(exit));
                                    }
                                    return Err(BuddyError::Ctl(err));
                                }
                            }
                        }

                        let dispatch_res = match service.lock() {
                            Ok(mut guard) => guard.dispatch_action(&call.action, &call.arguments),
                            Err(_) => {
                                if let Some(tok) = idem_token {
                                    host.idempotency_mut().abort(tok);
                                }
                                return Err(BuddyError::LockPoisoned);
                            }
                        };

                        let done_ms = UptimeClock::new().now_ms();
                        match dispatch_res {
                            Ok(mut outcome) => {
                                // Commit idempotency immediately after state mutation succeeds so an
                                // outbound write/disconnect error in `flush_effects` cannot leave an
                                // un-evictable `InFlight` reservation across reconnects.
                                if let Some(tok) = idem_token {
                                    host.idempotency_mut().complete_ok(
                                        tok,
                                        outcome.result.clone(),
                                        done_ms,
                                    );
                                }
                                if !pre_config_entries.is_empty() {
                                    let _ = host.publish_config_applied(
                                        BUDDY_SERVICE_ID,
                                        *last_applied_config_rev,
                                    );
                                }
                                if need_config_resync {
                                    outcome.effects.refresh_config = true;
                                }
                                flush_effects(host, service, &outcome.effects, pending_reqs)?;
                                host.reply_ok(id, outcome.result)?;
                            }
                            Err(err) => {
                                let err_obj = err.to_error_object();
                                if let Some(tok) = idem_token {
                                    host.idempotency_mut().complete_err(
                                        tok,
                                        err_obj.clone(),
                                        done_ms,
                                    );
                                }
                                host.reply_err(id, err_obj)?;
                            }
                        }
                    } else {
                        host.reply_err(
                            id,
                            owo_ctl::ErrorObject::new(
                                ErrorCode::MethodNotFound,
                                format!("owo-buddyd does not handle direct method '{method}'"),
                            ),
                        )?;
                    }
                    Ok(StepAction::Continue)
                }
                HostEvent::Response(Envelope::ResOk { id, result }) => {
                    match pending_reqs.remove(&id) {
                        Some(PendingOutboundReq::ConfigGet) => {
                            let rev = result.get("config_rev").and_then(Value::as_u64);
                            if rev.is_some_and(|r| r < *last_applied_config_rev) {
                                // A concurrent external change may sit between `r` and our partial owner
                                // `config.set`; re-fetch once at `>= last_applied_config_rev` so no
                                // external key is ever dropped.
                                if !pending_reqs
                                    .values()
                                    .any(|p| matches!(p, PendingOutboundReq::ConfigGet))
                                {
                                    let req_id = host.send_request("config.get", Map::new())?;
                                    pending_reqs.insert(req_id, PendingOutboundReq::ConfigGet);
                                }
                                return Ok(StepAction::Continue);
                            }
                            if let Some(Value::Object(cfg_map)) = result.get("config") {
                                let apply_res = {
                                    let mut guard =
                                        service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                                    apply_authoritative_hub_config_map(
                                        &mut guard,
                                        cfg_map,
                                        saw_hub_keys,
                                    )
                                };
                                match apply_res {
                                    Ok(effects) => {
                                        if let Some(r) = rev {
                                            *last_applied_config_rev =
                                                (*last_applied_config_rev).max(r);
                                            let _ = host.publish_config_applied(
                                                BUDDY_SERVICE_ID,
                                                *last_applied_config_rev,
                                            );
                                        }
                                        flush_effects(host, service, &effects, pending_reqs)?;
                                    }
                                    Err(err) => {
                                        let _ = host.publish_config_apply_error(
                                            BUDDY_SERVICE_ID,
                                            rev,
                                            &err.to_string(),
                                        );
                                    }
                                }
                            } else if let Some(r) = rev {
                                *last_applied_config_rev = (*last_applied_config_rev).max(r);
                                let _ = host.publish_config_applied(
                                    BUDDY_SERVICE_ID,
                                    *last_applied_config_rev,
                                );
                            }
                        }
                        Some(PendingOutboundReq::HwLeaseAcquire { tier, generation }) => {
                            if let Some(lease_id) = result.get("lease_id").and_then(Value::as_str) {
                                let resolved_tier = result
                                    .get("tier")
                                    .and_then(Value::as_u64)
                                    .and_then(|v| u8::try_from(v).ok())
                                    .unwrap_or(tier);
                                let effects = {
                                    let mut guard =
                                        service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                                    guard.handle_hw_reply(HwReply::LeaseAcquired {
                                        requested_tier: tier,
                                        resolved_tier,
                                        lease_id: lease_id.to_owned(),
                                        generation,
                                    })?
                                };
                                flush_effects(host, service, &effects, pending_reqs)?;
                            }
                        }
                        Some(
                            PendingOutboundReq::HwAssetUpload { .. }
                            | PendingOutboundReq::HwDraw { .. }
                            | PendingOutboundReq::HwLeaseRelease,
                        )
                        | None => {}
                    }
                    Ok(StepAction::Continue)
                }
                HostEvent::Response(Envelope::ResErr { id, error }) => {
                    let security_ctl = owo_ctl::CtlError::Remote(error.clone());
                    if owo_ctl::is_security_error(&security_ctl) {
                        return Err(BuddyError::Ctl(security_ctl));
                    }
                    match pending_reqs.remove(&id) {
                        Some(PendingOutboundReq::HwAssetUpload { digest }) => {
                            let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                            let _ = guard.handle_hw_reply(HwReply::AssetUploadFailed { digest })?;
                        }
                        Some(PendingOutboundReq::HwLeaseAcquire { tier, generation }) => {
                            let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                            let _ = guard.handle_hw_reply(HwReply::LeaseAcquireFailed {
                                requested_tier: tier,
                                generation,
                            })?;
                        }
                        Some(PendingOutboundReq::HwDraw { lease_id }) => {
                            let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                            let _ = guard.handle_hw_reply(HwReply::DrawFailed { lease_id })?;
                        }
                        Some(PendingOutboundReq::ConfigGet) => {
                            let _ = host.publish_config_apply_error(
                                BUDDY_SERVICE_ID,
                                None,
                                &error.message,
                            );
                        }
                        Some(PendingOutboundReq::HwLeaseRelease) | None => {}
                    }
                    Ok(StepAction::Continue)
                }
                HostEvent::Response(_) => Ok(StepAction::Continue),
            },
        },
    )?;

    session_wakeups.store(outcome.wakeups, Ordering::Release);
    drop(_wakeups_guard);

    if matches!(outcome.exit, owo_ctl::SessionExit::Shutdown) {
        if let Ok((_, shut_effects)) = service
            .lock()
            .map_err(|_| BuddyError::LockPoisoned)
            .and_then(|mut guard| guard.shutdown_cleanly())
        {
            let _ = flush_effects(host, service, &shut_effects, pending_reqs);
        }
        if !lifecycle_quit && shutdown.load(Ordering::Acquire) {
            send_clean_self_stop(host);
        }
        *exit_reason = DaemonExitReason::ShutdownSignal;
    }
    Ok(outcome.exit)
}

fn flush_effects<S: io::Read + io::Write>(
    host: &mut DaemonHost<S>,
    service: &Arc<Mutex<BuddyService>>,
    effects: &BuddyEffects,
    pending_reqs: &mut HashMap<u64, PendingOutboundReq>,
) -> Result<(), BuddyError> {
    let max_frame_bytes = host.max_frame_bytes();
    if effects.state_dirty {
        let guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
        publish_ambient_and_minigame_states(host.stream_mut(), &guard, max_frame_bytes)?;
    }
    if effects.pack_updated {
        let summary_map = {
            let guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
            guard.pack_index_state_map()?
        };
        publish_pack_index_state_map(host.stream_mut(), summary_map.clone(), max_frame_bytes)?;
        let emit = EventEmitParams {
            topic: EVENT_TOPIC_PACK_UPDATED.to_owned(),
            source_service: BUDDY_SERVICE_ID.to_owned(),
            payload: summary_map,
            hub_epoch: None,
            seq: None,
            origin_host: None,
            hop_count: None,
        };
        host.send_notify("events.emit", to_json_map(&emit)?)?;
    }
    if effects.refresh_config {
        let req_id = host.send_request("config.get", Map::new())?;
        pending_reqs.insert(req_id, PendingOutboundReq::ConfigGet);
    }
    for audio_cmd in &effects.audio_cmds {
        let emit = EventEmitParams {
            topic: EVENT_TOPIC_AUDIO_CMD.to_owned(),
            source_service: BUDDY_SERVICE_ID.to_owned(),
            payload: to_json_map(audio_cmd)?,
            hub_epoch: None,
            seq: None,
            origin_host: None,
            hop_count: None,
        };
        host.send_notify("events.emit", to_json_map(&emit)?)?;
    }
    for hw_call in &effects.hw_calls {
        let kind = match hw_call {
            HwIntent::LeaseAcquire {
                tier, generation, ..
            } => PendingOutboundReq::HwLeaseAcquire {
                tier: *tier,
                generation: *generation,
            },
            HwIntent::AssetUpload { digest, .. } => PendingOutboundReq::HwAssetUpload {
                digest: digest.clone(),
            },
            HwIntent::Draw { lease_id, .. } => PendingOutboundReq::HwDraw {
                lease_id: lease_id.clone(),
            },
            HwIntent::LeaseRelease { .. } => PendingOutboundReq::HwLeaseRelease,
        };
        let call = ServiceCallParams {
            service_id: crate::hw_push::HW_SERVICE_ID.to_owned(),
            action: hw_call.action_name().to_owned(),
            arguments: hw_call.to_arguments()?,
            timeout_ms: Some(1_000),
            call_stack: vec![BUDDY_SERVICE_ID.to_owned()],
            deadline_unix_ms: None,
            idempotency_key: None,
            target_host: None,
            approval_token: None,
        }
        .with_auto_idempotency_key("buddy-hw");
        let req_id = host.send_request("service.call", to_json_map(&call)?)?;
        pending_reqs.insert(req_id, kind);
    }
    Ok(())
}

fn publish_ambient_and_minigame_states<W: io::Write>(
    stream: &mut W,
    service: &BuddyService,
    max_frame_bytes: usize,
) -> Result<(), BuddyError> {
    let ambient_map = service.ambient_state_map()?;
    let ambient_publish = StatePublishParams {
        service_id: BUDDY_SERVICE_ID.to_owned(),
        key: STATE_KEY_AMBIENT.to_owned(),
        summary_state: Some(if !service.habitat_active() || service.sleeping {
            SummaryState::Sleeping
        } else {
            SummaryState::Idle
        }),
        payload: ambient_map,
        host_id: None,
    };
    write_frame(
        stream,
        &Envelope::Notify {
            method: "state.publish".to_owned(),
            seq: None,
            ts_ms: None,
            params: to_json_map(&ambient_publish)?,
        },
        max_frame_bytes,
    )?;

    let mg = service.minigame_state();
    let mg_publish = StatePublishParams {
        service_id: BUDDY_SERVICE_ID.to_owned(),
        key: STATE_KEY_MINIGAME.to_owned(),
        summary_state: Some(if mg.active {
            SummaryState::Working
        } else {
            SummaryState::Idle
        }),
        payload: to_json_map(&mg)?,
        host_id: None,
    };
    write_frame(
        stream,
        &Envelope::Notify {
            method: "state.publish".to_owned(),
            seq: None,
            ts_ms: None,
            params: to_json_map(&mg_publish)?,
        },
        max_frame_bytes,
    )?;

    Ok(())
}

fn publish_pack_index_state_map<W: io::Write>(
    stream: &mut W,
    payload: Map<String, Value>,
    max_frame_bytes: usize,
) -> Result<(), BuddyError> {
    let idx_publish = StatePublishParams {
        service_id: BUDDY_SERVICE_ID.to_owned(),
        key: STATE_KEY_PACK_INDEX.to_owned(),
        summary_state: Some(SummaryState::Idle),
        payload,
        host_id: None,
    };
    write_frame(
        stream,
        &Envelope::Notify {
            method: "state.publish".to_owned(),
            seq: None,
            ts_ms: None,
            params: to_json_map(&idx_publish)?,
        },
        max_frame_bytes,
    )?;
    Ok(())
}

fn publish_all_states<W: io::Write>(
    stream: &mut W,
    service: &BuddyService,
    max_frame_bytes: usize,
) -> Result<(), BuddyError> {
    publish_ambient_and_minigame_states(stream, service, max_frame_bytes)?;
    publish_pack_index_state_map(stream, service.pack_index_state_map()?, max_frame_bytes)?;
    Ok(())
}

fn format_buddy_label(slug: &str) -> String {
    let mut out = String::new();
    for part in slug.split(['-', '_']).filter(|s| !s.is_empty()) {
        if !out.is_empty() {
            out.push(' ');
        }
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.push(first.to_ascii_uppercase());
            out.push_str(chars.as_str());
        }
    }
    if out.is_empty() {
        "OwO Bot".to_owned()
    } else {
        out
    }
}

fn is_valid_pack_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

fn to_json_map<T: Serialize>(value: &T) -> Result<Map<String, Value>, BuddyError> {
    let v = serde_json::to_value(value)
        .map_err(|err| BuddyError::json("serialize json object", err))?;
    match v {
        Value::Object(map) => Ok(map),
        _ => Err(BuddyError::InvalidParams(
            "serialized payload must be a JSON object".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use owo_ctl::{
        read_frame, CallerOrigin, CtlClient, VerifiedPeer, MAX_FRAME_BYTES, PROTOCOL_NAME,
        PROTOCOL_VERSION_STR,
    };
    use serde_json::json;
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    fn decode_all_envelopes(bytes: &[u8]) -> Result<Vec<Envelope>, Box<dyn std::error::Error>> {
        let mut cursor = io::Cursor::new(bytes);
        let mut out = Vec::new();
        while (cursor.position() as usize) < bytes.len() {
            out.push(read_frame(&mut cursor, MAX_FRAME_BYTES)?);
        }
        Ok(out)
    }

    fn test_daemon_host_pair(
    ) -> Result<(DaemonHost<UnixStream>, UnixStream), Box<dyn std::error::Error>> {
        let (client_sock, mut server_sock) = UnixStream::pair()?;
        let server_thread = std::thread::spawn(move || -> Result<UnixStream, String> {
            let Envelope::Req { id, .. } =
                read_frame(&mut server_sock, MAX_FRAME_BYTES).map_err(|e| e.to_string())?
            else {
                return Err("expected hello".into());
            };
            let res: Map<String, Value> = serde_json::from_value(json!({
                "protocol": PROTOCOL_NAME,
                "negotiated_protocol_version": PROTOCOL_VERSION_STR,
                "server_protocol_version": PROTOCOL_VERSION_STR,
                "server_min_protocol_version": PROTOCOL_VERSION_STR,
                "daemon_version": "2.0.0",
                "session_id": "ses_0123456789abcdef",
                "max_frame_bytes": MAX_FRAME_BYTES,
                "ping_interval_ms": 0,
                "idle_timeout_ms": 45000,
                "capabilities": [],
                "snapshot": { "config_rev": 1 },
                "features": [],
                "hub_epoch": 1
            }))
            .map_err(|e| e.to_string())?;
            write_frame(
                &mut server_sock,
                &Envelope::ResOk { id, result: res },
                MAX_FRAME_BYTES,
            )
            .map_err(|e| e.to_string())?;
            Ok(server_sock)
        });
        let peer = VerifiedPeer {
            euid: 501,
            egid: 20,
            pid: 100,
            pidversion: 1,
            audit_token: [501, 501, 20, 501, 20, 100, 1, 1],
            origin: CallerOrigin::LocalCli,
            code_signing: None,
        };
        let hello = HelloParams::product(BUDDY_SERVICE_ID, "2.0.0", &["state"], &[]);
        let host = DaemonHost::from_client(
            CtlClient::from_stream(client_sock, peer),
            &hello,
            owo_ctl::SyncCursor::new(),
        )?;
        let peer_sock = server_thread.join().map_err(|_| "server panicked")??;
        peer_sock.set_nonblocking(true)?;
        Ok((host, peer_sock))
    }

    fn drain_socket_envelopes(
        sock: &mut UnixStream,
    ) -> Result<Vec<Envelope>, Box<dyn std::error::Error>> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            match sock.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => return Err(err.into()),
            }
        }
        decode_all_envelopes(&buf)
    }

    #[test]
    fn flush_effects_skips_pack_index_on_ambient_state_dirty_and_emits_on_pack_updated(
    ) -> Result<(), Box<dyn std::error::Error>> {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let unique = format!(
            "owo-buddyd-410-flush-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&root)?;
        let _guard = TempDirGuard(root.clone());

        let clock: Arc<dyn Clock + Send + Sync> = Arc::new(UptimeClock::new());
        let (svc, _source) = BuddyService::new_manual(BuddyServiceConfig::new(root), clock)?;
        let shared = Arc::new(Mutex::new(svc));

        // 1. Initial registration helper publishes all 3 keys including buddy.pack_index.
        let mut reg_buf = Vec::new();
        {
            let guard = shared.lock().map_err(|_| "lock poisoned")?;
            publish_all_states(&mut reg_buf, &guard, MAX_FRAME_BYTES)?;
        }
        let reg_frames = decode_all_envelopes(&reg_buf)?;
        let reg_keys: Vec<String> = reg_frames
            .iter()
            .filter_map(|env| match env {
                Envelope::Notify { method, params, .. } if method == "state.publish" => params
                    .get("key")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                _ => None,
            })
            .collect();
        assert_eq!(
            reg_keys,
            vec![
                STATE_KEY_AMBIENT.to_owned(),
                STATE_KEY_MINIGAME.to_owned(),
                STATE_KEY_PACK_INDEX.to_owned(),
            ]
        );

        // 2. Routine ambient tick (state_dirty = true, pack_updated = false) must emit
        //    buddy.ambient + buddy.minigame and ZERO buddy.pack_index / buddy.pack.updated frames.
        let (mut host, mut peer_sock) = test_daemon_host_pair()?;
        let mut pending = HashMap::new();
        let ambient_effects = BuddyEffects {
            state_dirty: true,
            pack_updated: false,
            ..BuddyEffects::default()
        };
        flush_effects(&mut host, &shared, &ambient_effects, &mut pending)?;
        let ambient_frames = drain_socket_envelopes(&mut peer_sock)?;
        let ambient_keys: Vec<String> = ambient_frames
            .iter()
            .filter_map(|env| match env {
                Envelope::Notify { method, params, .. } if method == "state.publish" => params
                    .get("key")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                _ => None,
            })
            .collect();
        assert_eq!(
            ambient_keys,
            vec![STATE_KEY_AMBIENT.to_owned(), STATE_KEY_MINIGAME.to_owned(),]
        );
        assert!(
            !ambient_keys.iter().any(|k| k == STATE_KEY_PACK_INDEX),
            "routine state_dirty=true, pack_updated=false must emit zero buddy.pack_index frames"
        );
        assert!(
            !ambient_frames.iter().any(|env| matches!(
                env,
                Envelope::Notify { method, params, .. }
                    if method == "events.emit"
                        && params.get("topic").and_then(Value::as_str)
                            == Some(EVENT_TOPIC_PACK_UPDATED)
            )),
            "routine ambient tick must not emit buddy.pack.updated"
        );

        // 3. Genuine pack update (pack_updated = true) emits buddy.pack_index + buddy.pack.updated.
        let pack_effects = BuddyEffects {
            state_dirty: true,
            pack_updated: true,
            ..BuddyEffects::default()
        };
        flush_effects(&mut host, &shared, &pack_effects, &mut pending)?;
        let pack_frames = drain_socket_envelopes(&mut peer_sock)?;
        let pack_keys: Vec<String> = pack_frames
            .iter()
            .filter_map(|env| match env {
                Envelope::Notify { method, params, .. } if method == "state.publish" => params
                    .get("key")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                _ => None,
            })
            .collect();
        assert_eq!(
            pack_keys,
            vec![
                STATE_KEY_AMBIENT.to_owned(),
                STATE_KEY_MINIGAME.to_owned(),
                STATE_KEY_PACK_INDEX.to_owned(),
            ]
        );
        assert!(
            pack_frames.iter().any(|env| matches!(
                env,
                Envelope::Notify { method, params, .. }
                    if method == "events.emit"
                        && params.get("topic").and_then(Value::as_str)
                            == Some(EVENT_TOPIC_PACK_UPDATED)
            )),
            "pack_updated=true must emit buddy.pack.updated event"
        );
        Ok(())
    }

    #[test]
    fn idle_poll_timeout_is_indefinite_when_idle_and_bounded_when_timer_active(
    ) -> Result<(), Box<dyn std::error::Error>> {
        struct DirCleanup(PathBuf);
        impl Drop for DirCleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp_dir = std::env::temp_dir().join(format!(
            "owo-buddyd-idle-poll-test-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir)?;
        let _cleanup = DirCleanup(tmp_dir.clone());
        let clock = Arc::new(owo_ctl::UptimeClock::new());
        let cfg = BuddyServiceConfig::new(tmp_dir);
        let (mut svc, _) = BuddyService::new_manual(cfg, clock)?;

        assert_eq!(
            svc.idle_poll_timeout(),
            None,
            "completely idle service must wait indefinitely (0 Hz)"
        );

        // Even when AMOLED display is active, `!habitat_active()` must keep 0 timer wakeups (`None`).
        let mut display_on = Map::new();
        display_on.insert("service_id".into(), Value::String("hw".to_owned()));
        display_on.insert("key".into(), Value::String("hw.display_active".to_owned()));
        display_on.insert(
            "payload".into(),
            serde_json::json!({ "active": true, "terminal_connected": true, "audio_muted": false }),
        );
        let _ = svc.handle_notify("state.delta", &display_on)?;
        assert!(!svc.habitat_active());
        assert_eq!(
            svc.idle_poll_timeout(),
            None,
            "inactive habitat must keep 0 Hz idle wait even with hw.display_active == true"
        );

        // Enabling buddy on a pixel biome activates habitat and schedules the HW deadline.
        let mut enable_cfg = Map::new();
        enable_cfg.insert("buddy.enabled".into(), Value::Bool(true));
        enable_cfg.insert(
            "display.biome".into(),
            Value::String("ancient-temple".to_owned()),
        );
        let _ = svc.apply_config_map(&enable_cfg)?;
        assert!(svc.habitat_active());
        let inflight = svc
            .idle_poll_timeout()
            .ok_or("active habitat with hw.display_active must schedule a hardware deadline")?;
        assert!(
            inflight <= Duration::from_millis(2_000),
            "in-flight lease acquire must bound the idle wait; got {inflight:?}"
        );
        assert_ne!(
            inflight,
            Duration::from_millis(100),
            "hardware poll must follow next_deadline_ms, not the old 100 ms floor"
        );
        let generation = svc
            .hw_lease_acquire_generation()
            .ok_or("in-flight lease acquire must expose a generation")?;
        let _ = svc.handle_hw_reply(HwReply::LeaseAcquired {
            requested_tier: 1,
            resolved_tier: 1,
            lease_id: "lease_t1_idle_poll".to_owned(),
            generation,
        })?;
        let after_lease = svc
            .idle_poll_timeout()
            .ok_or("held ambient lease must keep a hardware deadline")?;
        assert!(
            after_lease <= Duration::from_millis(20_000),
            "held lease deadline must be ambient cadence or remaining renewal; got {after_lease:?}"
        );

        // Switching back to a minimal biome restores `None` (0 timer wakeups).
        let mut minimal_cfg = Map::new();
        minimal_cfg.insert(
            "display.biome".into(),
            Value::String("slate-dark".to_owned()),
        );
        let _ = svc.apply_config_map(&minimal_cfg)?;
        assert!(!svc.habitat_active());
        assert_eq!(
            svc.idle_poll_timeout(),
            None,
            "minimal biome must restore 0 Hz idle wait even with hw.display_active == true"
        );

        svc.transient_pose_until_ms = Some(3_500);
        assert_eq!(
            svc.idle_poll_timeout(),
            Some(Duration::from_millis(100)),
            "transient pose timer must use 100 ms poll"
        );
        Ok(())
    }

    #[test]
    fn action_set_brain_emits_config_set_effect_and_rejects_invalid_brain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        struct DirCleanup(PathBuf);
        impl Drop for DirCleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let unique = format!(
            "owo-buddyd-609-brain-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&root)?;
        let _cleanup = DirCleanup(root.clone());

        let (mut svc, _) =
            BuddyService::new_manual(BuddyServiceConfig::new(root), Arc::new(UptimeClock::new()))?;
        assert_eq!(svc.status().brain, BrainKind::Code);

        // Invalid brain fails closed with zero mutation.
        let mut bad = Map::new();
        bad.insert("brain".into(), json!("telepathy"));
        let err = svc.dispatch_action("set_brain", &bad).err();
        assert!(matches!(err, Some(BuddyError::InvalidParams(_))));
        assert_eq!(svc.status().brain, BrainKind::Code);

        // Valid brain updates state and emits owner-side config.set effect for `buddy.brain`.
        let mut off = Map::new();
        off.insert("brain".into(), json!("off"));
        let outcome = svc.dispatch_action("set_brain", &off)?;
        assert_eq!(outcome.result.get("brain"), Some(&json!("off")));
        assert!(outcome.effects.state_dirty);
        assert_eq!(
            outcome.effects.config_set_entries,
            vec![("buddy.brain".to_owned(), json!("off"))]
        );
        assert_eq!(svc.status().brain, BrainKind::Off);

        // Pre-commit validator catches invalid brain before any remote `config.set` or mutation.
        assert!(matches!(
            validate_owner_config_write("set_brain", &bad).err(),
            Some(BuddyError::InvalidParams(_))
        ));
        assert_eq!(
            validate_owner_config_write("buddy.set_brain", &off)?,
            vec![("buddy.brain".to_owned(), json!("off"))]
        );
        assert!(validate_owner_config_write("care", &Map::new())?.is_empty());
        Ok(())
    }

    #[test]
    fn is_self_config_changed_echo_filters_only_matching_client_and_rev() {
        let mut event_params = Map::new();
        event_params.insert("topic".into(), json!("config.changed"));
        event_params.insert(
            "payload".into(),
            json!({
                "origin_client_id": "buddy-self-1",
                "config_rev": 5
            }),
        );
        assert!(is_self_config_changed_echo(
            "events.event",
            &event_params,
            "buddy-self-1",
            5
        ));
        assert!(is_self_config_changed_echo(
            "events.event",
            &event_params,
            "buddy-self-1",
            6
        ));
        assert!(!is_self_config_changed_echo(
            "events.event",
            &event_params,
            "buddy-self-1",
            4
        ));
        assert!(!is_self_config_changed_echo(
            "events.event",
            &event_params,
            "other-client",
            5
        ));
    }
}
