//! Core `owo-buddyd` (`service_id = "buddy"`) service orchestrator, `AbilityManifest`,
//! `< 4 KiB` bounded `StateTable` projections, `stream.open` `shm` mini-game frame streaming,
//! Boring-mode zero-footprint WAL checkpoint exit, and outbound-only `owod.sock` runner.

use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use owo_ctl::{
    drain_wake_fd, recv_stream_fd, wait_ready, write_frame, AbilityManifest, AudioCmd,
    ClientIdentity, Clock, CommandSpec, CtlClient, Envelope, ErrorCode, EventEmitParams,
    EventReactor, EventSpec, EventSubscribeParams, FdPollerWaker, HelloParams, MacroLayerSpec,
    MacroLayerTrigger, PeerAuthPolicy, PeerRole, PollEvent, PollInterest, RegisterParams, RiskTier,
    ServiceCallParams, ShmRegion, StatePublishParams, StateWatchParams, StreamFdKind, SummaryState,
    UptimeClock, FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES, MAX_STATE_PAYLOAD_BYTES,
    MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::audio::{AudioController, AudioStatus};
use crate::brain::{
    BrainEvent, BrainKind, BuddyBrainRuntime, BuddyReaction, LocalLlmBrain, BUDDY_SERVICE_ID,
    is_alert_event_kind, resolve_available_biomes,
};
use crate::care::{CareAction, TamagotchiStats, DECAY_INTERVAL_MS, NAP_RECHARGE_INTERVAL_MS};
use crate::db::{BuddyDb, BuddyProfileRow, NewLedgerEntry, BUDDY_DB_FILENAME};
use crate::error::BuddyError;
use crate::hash::rgb8_to_rgb565;
use crate::hw_push::{
    decode_png_rgba8, extract_pose_frame_rgb565, resolve_oled_biome_palette, DecodedPng,
    HwDisplayPusher, HwPushStatus, OutboundHwCall, HW_TIER_AMBIENT, HW_TIER_INTERACTIVE,
};
use crate::llm_worker::{InferenceDevice, MODELS_SUBDIR};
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

/// Live ambient animation cadence on the 600x450 AMOLED (`~3 Hz`).
const AMBIENT_ANIM_STEP_MS: u64 = 330;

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

/// Pure display-only gate: `owo-buddyd` self-exits cleanly to `0 MB` RAM in Boring mode.
#[must_use]
pub fn should_self_exit(display_mode: &str) -> bool {
    display_mode == "boring"
}

/// Reason why the live `owo-buddyd` daemon loop exited cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonExitReason {
    BoringMode,
    HubDraining,
    ShutdownSignal,
    HubDisconnected,
}

/// Configuration for initializing a [`BuddyService`].
#[derive(Debug, Clone)]
pub struct BuddyServiceConfig {
    pub buddy_root: PathBuf,
    pub display_mode: String,
    pub buddy_enabled: bool,
    pub display_audio: bool,
    pub display_biome: String,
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
            display_mode: "fun".to_owned(),
            buddy_enabled: true,
            display_audio: false,
            display_biome: "clean-studio".to_owned(),
            initial_brain: BrainKind::Code,
            active_buddy_id: None,
            owner_pid: pid,
            owner_pidversion: 1,
        }
    }
}

/// Bounded `< 4 KiB` ambient `StateTable` projection (`STATE_KEY_AMBIENT`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmbientBuddyState {
    pub pack_rev: u64,
    pub index_blake3: String,
    pub display_mode: String,
    pub display_biome: String,
    pub buddy_enabled: bool,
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
    pub display_mode: String,
    pub boring_exit_requested: bool,
    pub buddy_enabled: bool,
    pub display_biome: String,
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
    pub hw_calls: Vec<OutboundHwCall>,
    pub boring_exit: bool,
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
                "Apply display.mode, display.biome, buddy.enabled, buddy.brain, or display.audio config updates.",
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

#[derive(Debug, Clone)]
struct CachedBuddySheet {
    buddy_id: String,
    sheet_blake3: String,
    decoded: DecodedPng,
}

struct ExtractedSpriteFrame {
    width: u16,
    height: u16,
    pixels: Vec<u16>,
    bob: (i16, i16),
}

/// Authoritative in-process state machine for `owo-buddyd` (`service_id = "buddy"`).
pub struct BuddyService {
    clock: Arc<dyn Clock + Send + Sync>,
    buddy_root: PathBuf,
    db: Option<BuddyDb>,
    watcher: PackWatcher,
    brain: BuddyBrainRuntime,
    audio: AudioController,
    hw: HwDisplayPusher,
    cached_sheet: Option<CachedBuddySheet>,
    display_mode: String,
    display_biome: String,
    buddy_enabled: bool,
    boring_exit_requested: bool,
    active_buddy_id: String,
    active_buddy_label: String,
    equipped_gear: BTreeMap<String, String>,
    pose: String,
    animation: String,
    marker: Option<String>,
    quip: Option<String>,
    /// When the current quip was shown; ambient events may not replace it within the dwell.
    quip_shown_at_ms: Option<u64>,
    /// `quip_shown_at_ms` of the line the latest ambient LLM request was made for.
    llm_requested_for_shown_at_ms: Option<u64>,
    quip_min_dwell_ms: u64,
    ambient_frame_idx: u16,
    last_ambient_draw_ms: u64,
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

        let mut audio = AudioController::default();
        let _ = audio.set_display_audio_enabled(config.display_audio);

        let boring_exit_requested = should_self_exit(&config.display_mode);
        if boring_exit_requested {
            let _ = audio.dispose();
        }

        let persisted_active = match config.active_buddy_id {
            Some(id) => id,
            None => db
                .kv_get("buddy.active")?
                .and_then(|v| v.as_str().map(str::to_owned))
                .filter(|s| is_valid_pack_slug(s))
                .unwrap_or_else(|| FALLBACK_BUDDY_ID.to_owned()),
        };

        let models_dir = config.buddy_root.join(MODELS_SUBDIR);
        let activate_llm = !boring_exit_requested
            && config.buddy_enabled
            && config.initial_brain == BrainKind::LocalLlm;
        let mut brain = BuddyBrainRuntime::new_with_models_dir_active(
            config.initial_brain,
            models_dir,
            activate_llm,
        );
        if boring_exit_requested {
            brain.unload_for_boring_mode();
        } else if !config.buddy_enabled {
            brain.unload_with_reason("buddy disabled");
        }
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
            cached_sheet: None,
            display_mode: config.display_mode,
            display_biome: config.display_biome,
            buddy_enabled: config.buddy_enabled,
            boring_exit_requested,
            active_buddy_id: persisted_active,
            active_buddy_label: "OwO Bot".to_owned(),
            equipped_gear: BTreeMap::new(),
            pose: "cozy".to_owned(),
            animation: "typing".to_owned(),
            marker: None,
            quip: None,
            quip_shown_at_ms: None,
            llm_requested_for_shown_at_ms: None,
            quip_min_dwell_ms: DEFAULT_QUIP_MIN_DWELL_MS,
            ambient_frame_idx: 0,
            last_ambient_draw_ms: now_ms,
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

    #[must_use]
    pub const fn boring_exit_requested(&self) -> bool {
        self.boring_exit_requested
    }

    #[must_use]
    pub const fn brain_kind(&self) -> BrainKind {
        self.brain.kind()
    }

    /// Replaces the underlying [`LocalLlmBrain`] instance (for deterministic backend tests).
    pub fn set_local_llm(&mut self, llm: LocalLlmBrain) {
        self.brain.set_local_llm(llm);
        self.sync_llm_worker();
    }

    /// Synchronously loads local LLM weights if `LocalLlm` is active (used by `--self-check`).
    pub fn reload_llm_models_sync(&mut self) {
        if !self.boring_exit_requested
            && self.buddy_enabled
            && self.brain.kind() == BrainKind::LocalLlm
        {
            self.brain.reload_models_sync();
        }
    }

    fn sync_llm_worker(&mut self) {
        if self.boring_exit_requested {
            self.brain.unload_for_boring_mode();
        } else if !self.buddy_enabled {
            self.brain.unload_with_reason("buddy disabled");
        } else {
            self.brain
                .set_active(self.brain.kind() == BrainKind::LocalLlm);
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

    /// Updates observed `hw.display_active` state from `owod`.
    pub fn set_hw_display_active(
        &mut self,
        active: bool,
        overlay_audio_muted: bool,
    ) -> BuddyEffects {
        let mut effects = BuddyEffects::default();
        self.hw.set_display_active(active);
        self.audio.set_hw_overlay_muted(overlay_audio_muted);
        effects.state_dirty = true;
        if active && self.buddy_enabled && !self.boring_exit_requested {
            let tier = if self.active_minigame.is_some() {
                HW_TIER_INTERACTIVE
            } else {
                HW_TIER_AMBIENT
            };
            let now_ms = self.clock.now_ms();
            if let Some(call) =
                self.hw
                    .plan_lease_acquire(tier, self.owner_pid, self.owner_pidversion, now_ms)
            {
                effects.hw_calls.push(call);
            }
        }
        effects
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

    /// Records the confirmed `lease_id` granted by `hw.lease_acquire` so subsequent `hw.draw`
    /// calls target it.
    pub fn record_hw_lease_acquired(&mut self, tier: u8, lease_id: String) {
        let now_ms = self.clock.now_ms();
        self.hw.record_lease_acquired(tier, lease_id, now_ms);
    }

    /// Plans an immediate `hw.draw` for an active mini-game right after a Tier 2 lease is granted.
    pub fn plan_active_minigame_hw_draw(&mut self) -> Result<BuddyEffects, BuddyError> {
        let mut effects = BuddyEffects::default();
        if let Some(ref game) = self.active_minigame {
            let frame = game.render_frame();
            let sprite_hash = self.plan_minigame_sprite_upload(&frame, &mut effects)?;
            if let Some(draw_call) = self
                .hw
                .plan_interactive_draw_with_sprite(&frame, sprite_hash.as_deref())?
            {
                effects.hw_calls.push(draw_call);
            }
        }
        Ok(effects)
    }

    /// Plans an immediate `hw.draw` right after `hw.lease_acquire` `ResOk` confirms a lease:
    /// Tier 2 draws the active mini-game frame; Tier 1 immediately lights up the ambient AMOLED.
    pub fn plan_post_lease_acquire_hw_draw(
        &mut self,
        resolved_tier: u8,
    ) -> Result<BuddyEffects, BuddyError> {
        if resolved_tier == HW_TIER_INTERACTIVE && self.active_minigame.is_some() {
            return self.plan_active_minigame_hw_draw();
        }
        if resolved_tier == HW_TIER_AMBIENT {
            let mut eff = BuddyEffects::default();
            self.last_ambient_draw_ms = self.clock.now_ms();
            self.maybe_plan_ambient_hw_push(&mut eff)?;
            return Ok(eff);
        }
        Ok(BuddyEffects::default())
    }

    /// Clears cached HW lease state (e.g. after `ResErr` on `hw.draw`).
    pub fn clear_hw_lease(&mut self) {
        self.hw.clear_lease();
    }

    /// Clears cached HW lease state after `hw.lease_acquire` `ResErr` with a retry backoff.
    pub fn record_hw_lease_error(&mut self) {
        let now_ms = self.clock.now_ms();
        self.hw.record_lease_error(now_ms);
    }

    /// Rolls back a failed `hw.asset_upload` hash from the dedup cache so it will be retried.
    pub fn rollback_hw_asset_upload(&mut self, digest: &str) {
        self.hw.rollback_asset_upload(digest);
    }

    /// Cleanly checkpoints `buddy.db` WAL (`PRAGMA wal_checkpoint(TRUNCATE)`), closes the DB,
    /// disposes audio, and releases any HW lease so the process exits cleanly (`0 MB` RAM).
    pub fn shutdown_for_boring_mode(&mut self) -> Result<(bool, BuddyEffects), BuddyError> {
        let mut effects = BuddyEffects {
            boring_exit: true,
            ..BuddyEffects::default()
        };
        self.brain.unload_for_boring_mode();
        effects.audio_cmds.extend(self.audio.dispose());
        if let Some(rel) = self.hw.plan_lease_release() {
            effects.hw_calls.push(rel);
        }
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

    /// Advances periodic daemon timers (sole FSEvents `80 ms + 120 ms` debounce, prop `auto_next`,
    /// soft-floor Tamagotchi decay/recharge, HW lease TTL renewal, and 30 Hz mini-game ticks).
    pub fn tick(&mut self) -> Result<BuddyEffects, BuddyError> {
        let mut effects = BuddyEffects::default();
        if self.boring_exit_requested {
            effects.boring_exit = true;
            return Ok(effects);
        }

        let now_ms = self.clock.now_ms();
        let mut ambient_visual_dirty = false;

        // 1. Sole FSEvents watcher debounced scan (packs + `~/.owo/buddy/models/`).
        if self.watcher.poll()?.is_some() {
            self.sync_from_pack_snapshot(now_ms)?;
            effects.pack_updated = true;
            effects.state_dirty = true;
            ambient_visual_dirty = true;
        }
        if self.watcher.take_models_changed() && self.brain.model_loaded() {
            // Refresh resident weights on model-dir updates without breaking lazy standby.
            self.brain.reload_models();
            effects.state_dirty = true;
        }

        // 1b. Non-blocking drain of any completed background `LocalLlm` ambient quip + battery check.
        // The LLM line rewrites the line it was requested for, and only while that line is still
        // up and the buddy is awake; otherwise it is dropped.
        // shortcut: it rewrites without restarting the dwell, so LocalLlm text can change twice
        // per dwell; restart the dwell here if that reads as flicker live.
        if let Some(llm_quip) = self.brain.poll_ambient_quip(now_ms) {
            if !self.sleeping
                && self.quip.is_some()
                && self.quip_shown_at_ms == self.llm_requested_for_shown_at_ms
            {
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
                    self.quip_shown_at_ms = None;
                    self.marker = None;
                    self.ambient_frame_idx = 0;
                    effects.state_dirty = true;
                    ambient_visual_dirty = true;
                }
            }
        }

        // 3. Soft-floor Tamagotchi decay (5m awake) / nap recharge (30s sleeping).
        // Paused/disabled resets the watermark so paused time never bursts on resume.
        let paused_or_boring = !self.buddy_enabled || self.boring_exit_requested;
        if paused_or_boring {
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
                if delta.delta_happiness != 0
                    || delta.delta_energy != 0
                    || delta.delta_hearts != 0
                {
                    self.persist_profile()?;
                    effects.state_dirty = true;
                    ambient_visual_dirty = true;
                }
            }
        }

        // 4. Acquire or renew HW lease (guarded against in-flight bursts) when display is active.
        if self.hw.hw_display_active() && self.buddy_enabled && !self.boring_exit_requested {
            let desired_tier = if self.active_minigame.is_some() {
                HW_TIER_INTERACTIVE
            } else {
                HW_TIER_AMBIENT
            };
            let needs_acquire = !self.hw.has_active_lease()
                || self.hw.active_tier() != Some(desired_tier)
                || self.hw.needs_lease_renewal(now_ms);
            if needs_acquire {
                if let Some(call) = self.hw.plan_lease_acquire(
                    desired_tier,
                    self.owner_pid,
                    self.owner_pidversion,
                    now_ms,
                ) {
                    effects.hw_calls.push(call);
                }
            }
        }

        // 5. Active mini-game fixed 30 Hz step + GAME OVER hold expiration -> Tier 1 resume.
        if let Some(until_ms) = self.minigame_game_over_until_ms {
            if now_ms >= until_ms {
                self.minigame_game_over_until_ms = None;
                self.active_minigame = None;
                self.minigame_score_recorded = false;
                effects.state_dirty = true;
                self.release_tier2_and_reacquire_tier1(&mut effects);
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

        // 6. Live ~3 Hz ambient AMOLED animation loop while Tier 1 is active.
        if self.hw.hw_display_active()
            && self.buddy_enabled
            && !self.boring_exit_requested
            && self.active_minigame.is_none()
            && self.hw.active_tier() == Some(HW_TIER_AMBIENT)
        {
            let anim_due = now_ms.saturating_sub(self.last_ambient_draw_ms) >= AMBIENT_ANIM_STEP_MS;
            if anim_due {
                self.ambient_frame_idx = self.ambient_frame_idx.wrapping_add(1);
            }
            if anim_due || ambient_visual_dirty {
                self.last_ambient_draw_ms = now_ms;
                self.maybe_plan_ambient_hw_push(&mut effects)?;
            }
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

    /// Computes the exact next timer deadline for [`EventReactor::wait`], returning `None`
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
        } else if self.hw.hw_display_active()
            || self.transient_pose_until_ms.is_some()
            || self.minigame_game_over_until_ms.is_some()
            || self.brain.has_pending_ambient()
        {
            clamp_min(100);
        }
        if let Some(idle_ms) = self.brain.next_idle_unload_ms(now_ms) {
            clamp_min(idle_ms);
        }

        next_ms.map(Duration::from_millis)
    }

    /// Evaluates an observed log event through [`BuddyBrainRuntime`] (enforcing self-log
    /// suppression, `reaction_depth == 0`, `_ => None` wildcard, and `buddy.enabled` gating).
    pub fn observe_log_event(
        &mut self,
        event: &BrainEvent,
    ) -> Result<(Option<BuddyReaction>, BuddyEffects), BuddyError> {
        let mut effects = BuddyEffects::default();
        if !self.buddy_enabled || self.boring_exit_requested {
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
        let reaction = self.brain.evaluate_at(eval_event, now_ms)?;
        let Some(react) = reaction else {
            return Ok((None, effects));
        };

        // Only speaking reactions touch the bubble, pose and marker, and only once the current
        // quip has had its minimum dwell, unless this is an alert.
        let dwell_elapsed = self
            .quip_shown_at_ms
            .is_none_or(|shown| now_ms.saturating_sub(shown) >= self.quip_min_dwell_ms);
        let shown =
            react.quip.is_some() && (dwell_elapsed || is_alert_event_kind(&eval_event.kind));
        if shown {
            self.pose.clone_from(&react.pose);
            self.animation = self.resolve_animation_slug(&react.animation);
            self.marker.clone_from(&react.marker);
            self.quip.clone_from(&react.quip);
            self.quip_shown_at_ms = Some(now_ms);
            self.llm_requested_for_shown_at_ms = Some(now_ms);
            self.transient_pose_until_ms = None;
            self.brain.note_quip_shown(eval_event, &react, now_ms);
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

        // Push ambient OLED frame ONLY when `hw.display_active == true` and no mini-game owns Tier 2.
        if self.active_minigame.is_none() {
            self.maybe_plan_ambient_hw_push(&mut effects)?;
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
        AmbientBuddyState {
            pack_rev: snap.pack_rev,
            index_blake3: snap.index_blake3.clone(),
            display_mode: self.display_mode.clone(),
            display_biome: self.display_biome.chars().take(64).collect(),
            buddy_enabled: self.buddy_enabled,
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
            biome_ids: snap.biomes.keys().take(16).cloned().collect(),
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
        BuddyStatusResult {
            service_id: BUDDY_SERVICE_ID.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            display_mode: self.display_mode.clone(),
            boring_exit_requested: self.boring_exit_requested,
            buddy_enabled: self.buddy_enabled,
            display_biome: self.display_biome.clone(),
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
        self.quip_shown_at_ms = None;
        self.marker = None;
        self.ambient_frame_idx = 0;
        self.last_ambient_draw_ms = now_ms;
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
            self.ensure_ambient_lease_and_push(&mut effects)?;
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
        self.cached_sheet = None;
        self.ambient_frame_idx = 0;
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
            self.ensure_ambient_lease_and_push(&mut effects)?;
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
                    return Err(BuddyError::NotFound(format!(
                        "gear '{gid}' is not loaded"
                    )));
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
            self.ensure_ambient_lease_and_push(&mut effects)?;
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
        let available_buddies: Vec<String> = self
            .watcher
            .snapshot()
            .buddies
            .keys()
            .cloned()
            .collect();

        let ask_res =
            self.brain
                .ask(trimmed, workspace_context, &available_biomes, &available_buddies);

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
        self.quip_shown_at_ms = Some(now_ms);
        self.marker = None;
        self.ambient_frame_idx = 0;
        self.last_ambient_draw_ms = now_ms;
        self.transient_pose_until_ms = Some(now_ms.saturating_add(TRANSIENT_POSE_DURATION_MS));

        let mut effects = BuddyEffects {
            state_dirty: true,
            ..BuddyEffects::default()
        };
        if self.active_minigame.is_none() {
            self.ensure_ambient_lease_and_push(&mut effects)?;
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
        let allow_active = !self.boring_exit_requested && self.buddy_enabled;
        self.brain.set_kind_if_active(kind, allow_active);
        self.sync_llm_worker();
        if let Some(ref db) = self.db {
            db.kv_set("buddy.brain", &Value::String(kind.as_str().to_owned()))?;
        }
        let mut result = Map::new();
        result.insert("brain".into(), Value::String(kind.as_str().to_owned()));
        Ok(BuddyActionOutcome {
            result,
            effects: BuddyEffects {
                state_dirty: true,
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
        self.quip_shown_at_ms = Some(now_ms);
        self.ambient_frame_idx = 0;
        self.last_ambient_draw_ms = now_ms;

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
            self.ensure_ambient_lease_and_push(&mut effects)?;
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
            self.ensure_ambient_lease_and_push(&mut effects)?;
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
        if let Some(call) = self.hw.plan_lease_acquire(
            HW_TIER_INTERACTIVE,
            self.owner_pid,
            self.owner_pidversion,
            now_ms,
        ) {
            effects.hw_calls.push(call);
        }
        self.publish_minigame_frame(&frame, &mut effects)?;
        self.last_minigame_tick_ms = now_ms;
        self.minigame_game_over_until_ms = None;
        self.minigame_score_recorded = false;
        self.active_minigame = Some(game);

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
                    self.release_tier2_and_reacquire_tier1(&mut effects);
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
        self.release_tier2_and_reacquire_tier1(&mut effects);
        let mut result = Map::new();
        result.insert("stopped".into(), Value::Bool(stopped_score.is_some()));
        if let Some(score) = stopped_score {
            result.insert("score".into(), Value::from(score));
        }
        Ok(BuddyActionOutcome { result, effects })
    }

    fn action_pack_reload(&mut self) -> Result<BuddyActionOutcome, BuddyError> {
        let now_ms = self.clock.now_ms();
        let bumped = self.watcher.force_rescan()?;
        let models_changed = self.watcher.take_models_changed();
        if bumped.is_some() {
            self.sync_from_pack_snapshot(now_ms)?;
        }
        if models_changed || self.brain.kind() == BrainKind::LocalLlm {
            self.brain.reload_models_sync();
        }
        let summary = self.pack_index_summary();
        Ok(BuddyActionOutcome {
            result: to_json_map(&summary)?,
            effects: BuddyEffects {
                state_dirty: bumped.is_some() || models_changed,
                pack_updated: bumped.is_some(),
                ..BuddyEffects::default()
            },
        })
    }

    fn action_config_sync(
        &mut self,
        args: &Map<String, Value>,
    ) -> Result<BuddyActionOutcome, BuddyError> {
        let effects = self.apply_config_map(args)?;
        let mut result = Map::new();
        result.insert(
            "display_mode".into(),
            Value::String(self.display_mode.clone()),
        );
        result.insert(
            "boring_exit_requested".into(),
            Value::Bool(self.boring_exit_requested),
        );
        result.insert(
            "brain".into(),
            Value::String(self.brain.kind().as_str().to_owned()),
        );
        result.insert("buddy_enabled".into(), Value::Bool(self.buddy_enabled));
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

    /// Applies generic `config_kv` keys (`display.mode`, `display.biome`, `buddy.enabled`,
    /// `buddy.brain`, `display.audio`, `buddy.active` / `buddy.species`).
    pub fn apply_config_map(
        &mut self,
        cfg: &Map<String, Value>,
    ) -> Result<BuddyEffects, BuddyError> {
        let mut effects = BuddyEffects::default();
        let mut mode_changed = false;
        let mut biome_changed = false;
        let mut enabled_changed = false;
        let mut brain_changed = false;
        let mut buddy_changed = false;

        if let Some(mode) = cfg.get("display.mode").and_then(Value::as_str) {
            if !matches!(mode, "fun" | "boring") {
                return Err(BuddyError::InvalidParams(format!(
                    "invalid display.mode '{mode}' (expected fun | boring)"
                )));
            }
            if self.display_mode != mode {
                self.display_mode = mode.to_owned();
                mode_changed = true;
                effects.state_dirty = true;
            }
            if should_self_exit(mode) {
                self.boring_exit_requested = true;
                self.brain.unload_for_boring_mode();
                effects.boring_exit = true;
                effects.audio_cmds.extend(self.audio.dispose());
                if let Some(rel) = self.hw.plan_lease_release() {
                    effects.hw_calls.push(rel);
                }
            } else {
                self.boring_exit_requested = false;
            }
        }
        if let Some(biome) = cfg.get("display.biome").and_then(Value::as_str) {
            let len = biome.chars().count();
            if len == 0 || len > 64 {
                return Err(BuddyError::InvalidParams(
                    "display.biome length must be 1..=64".into(),
                ));
            }
            if self.display_biome != biome {
                self.display_biome = biome.to_owned();
                biome_changed = true;
                effects.state_dirty = true;
            }
        }
        if let Some(enabled) = cfg.get("buddy.enabled").and_then(Value::as_bool) {
            if self.buddy_enabled != enabled {
                self.buddy_enabled = enabled;
                enabled_changed = true;
                effects.state_dirty = true;
            }
            if !enabled {
                if let Some(rel) = self.hw.plan_lease_release() {
                    effects.hw_calls.push(rel);
                }
            }
        }
        if let Some(brain_str) = cfg.get("buddy.brain").and_then(Value::as_str) {
            let parsed = BrainKind::parse(brain_str)?;
            if self.brain.kind() != parsed {
                let allow_active = !self.boring_exit_requested && self.buddy_enabled;
                self.brain.set_kind_if_active(parsed, allow_active);
                brain_changed = true;
                effects.state_dirty = true;
            }
        }
        // owod does not schema-check manifest keys, so a bad stored value is logged and ignored
        // rather than failing config apply (which would stop the daemon on every start).
        if let Some(raw) = cfg.get(CONFIG_KEY_QUIP_MIN_DWELL_MS) {
            match raw.as_u64().filter(|ms| QUIP_MIN_DWELL_RANGE_MS.contains(ms)) {
                Some(ms) => self.quip_min_dwell_ms = ms,
                None => eprintln!(
                    "owo-buddyd: ignoring invalid {CONFIG_KEY_QUIP_MIN_DWELL_MS} {raw} \
                     (expected ms in {}..={}); keeping {} ms",
                    QUIP_MIN_DWELL_RANGE_MS.start(),
                    QUIP_MIN_DWELL_RANGE_MS.end(),
                    self.quip_min_dwell_ms
                ),
            }
        }
        if mode_changed || enabled_changed || brain_changed {
            self.sync_llm_worker();
        }
        if let Some(audio_on) = cfg.get("display.audio").and_then(Value::as_bool) {
            let cmds = self.audio.set_display_audio_enabled(audio_on);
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
                self.cached_sheet = None;
                self.ambient_frame_idx = 0;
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
            if mode_changed {
                db.kv_set("display.mode", &Value::String(self.display_mode.clone()))?;
            }
            if biome_changed {
                db.kv_set("display.biome", &Value::String(self.display_biome.clone()))?;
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

        if !self.boring_exit_requested && self.buddy_enabled && self.hw.hw_display_active() {
            if !self.hw.has_active_lease() {
                let tier = if self.active_minigame.is_some() {
                    HW_TIER_INTERACTIVE
                } else {
                    HW_TIER_AMBIENT
                };
                let now_ms = self.clock.now_ms();
                if let Some(call) =
                    self.hw
                        .plan_lease_acquire(tier, self.owner_pid, self.owner_pidversion, now_ms)
                {
                    effects.hw_calls.push(call);
                }
            } else if self.active_minigame.is_none()
                && (mode_changed || biome_changed || enabled_changed || buddy_changed)
            {
                self.last_ambient_draw_ms = self.clock.now_ms();
                self.maybe_plan_ambient_hw_push(&mut effects)?;
            }
        }

        Ok(effects)
    }

    fn release_tier2_and_reacquire_tier1(&mut self, effects: &mut BuddyEffects) {
        if let Some(rel) = self.hw.plan_lease_release() {
            effects.hw_calls.push(rel);
        }
        if self.hw.hw_display_active() && self.buddy_enabled && !self.boring_exit_requested {
            let now_ms = self.clock.now_ms();
            if let Some(call) = self.hw.plan_lease_acquire(
                HW_TIER_AMBIENT,
                self.owner_pid,
                self.owner_pidversion,
                now_ms,
            ) {
                effects.hw_calls.push(call);
            }
        }
    }

    fn ensure_ambient_lease_and_push(
        &mut self,
        effects: &mut BuddyEffects,
    ) -> Result<(), BuddyError> {
        if !self.hw.hw_display_active() || !self.buddy_enabled || self.boring_exit_requested {
            return Ok(());
        }
        if !self.hw.has_active_lease() {
            let now_ms = self.clock.now_ms();
            if let Some(call) = self.hw.plan_lease_acquire(
                HW_TIER_AMBIENT,
                self.owner_pid,
                self.owner_pidversion,
                now_ms,
            ) {
                effects.hw_calls.push(call);
            }
        }
        self.maybe_plan_ambient_hw_push(effects)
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
                self.release_tier2_and_reacquire_tier1(effects);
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
        let sprite_hash = self.plan_minigame_sprite_upload(frame, effects)?;
        if let Some(draw_call) = self
            .hw
            .plan_interactive_draw_with_sprite(frame, sprite_hash.as_deref())?
        {
            effects.hw_calls.push(draw_call);
        }
        Ok(())
    }

    fn plan_minigame_sprite_upload(
        &mut self,
        frame: &MiniGameFrame,
        effects: &mut BuddyEffects,
    ) -> Result<Option<String>, BuddyError> {
        if !self.hw.hw_display_active() || !self.buddy_enabled || self.boring_exit_requested {
            return Ok(None);
        }
        let (pose, anim) = if frame.jumping || frame.game_over {
            ("alarmed", "alarmed")
        } else {
            ("working", "typing")
        };
        let frame_col = (frame.tick / 3) as u16;
        let Some(sprite) = self.extract_active_buddy_frame(pose, anim, frame_col, (16, 22, 34))
        else {
            return Ok(None);
        };
        let Some((digest, upload_opt)) =
            self.hw
                .plan_asset_upload(sprite.width, sprite.height, &sprite.pixels)?
        else {
            return Ok(None);
        };
        if let Some(upload_call) = upload_opt {
            effects.hw_calls.push(upload_call);
        }
        Ok(Some(digest))
    }

    fn extract_active_buddy_frame(
        &mut self,
        pose: &str,
        animation: &str,
        frame_col: u16,
        bg_rgb: (u8, u8, u8),
    ) -> Option<ExtractedSpriteFrame> {
        let (
            sheet_rel,
            sheet_path,
            asset_blake3,
            row_override,
            resolved_col,
            bob,
            frame_w,
            frame_h,
        ) = {
            let snap = self.watcher.snapshot();
            let buddy = snap.buddies.get(&self.active_buddy_id)?;
            let dir_rel = snap
                .dir_to_pack
                .iter()
                .find_map(|(rel, (kind, id))| {
                    (*kind == owo_packs::PackKind::Buddy && id == &self.active_buddy_id)
                        .then_some(rel.as_str())
                })
                .map(str::to_owned)
                .unwrap_or_else(|| format!("global/buddies/{}", self.active_buddy_id));
            let rel_asset = format!("{dir_rel}/{}", buddy.sprite.sheet_path);
            let digest = snap
                .assets
                .get(&rel_asset)
                .map(|e| e.blake3.clone())
                .unwrap_or_default();
            let anim_spec = buddy.sprite.animations.get(animation);
            let row = anim_spec.and_then(|a| u16::try_from(a.row).ok());
            let anim_frames = anim_spec
                .and_then(|a| u16::try_from(a.frames).ok())
                .unwrap_or(1)
                .max(1);
            let col = frame_col % anim_frames;
            let bob_offset = anim_spec
                .and_then(|a| a.bob.as_ref())
                .filter(|b| !b.is_empty())
                .and_then(|b| b.get(usize::from(col) % b.len()))
                .map_or((0i16, 0i16), |offset| {
                    let dx = i16::try_from(offset.dx.clamp(-8, 8)).unwrap_or(0);
                    let dy = i16::try_from(offset.dy.clamp(-8, 8)).unwrap_or(0);
                    (dx, dy)
                });
            let fw = u16::try_from(buddy.sprite.frame_w).unwrap_or(64).max(1);
            let fh = u16::try_from(buddy.sprite.frame_h).unwrap_or(64).max(1);
            (
                rel_asset,
                self.buddy_root
                    .join(&dir_rel)
                    .join(&buddy.sprite.sheet_path),
                digest,
                row,
                col,
                bob_offset,
                fw,
                fh,
            )
        };

        let cache_key = if asset_blake3.is_empty() {
            sheet_rel
        } else {
            asset_blake3
        };
        let cache_hit = self
            .cached_sheet
            .as_ref()
            .is_some_and(|c| c.buddy_id == self.active_buddy_id && c.sheet_blake3 == cache_key);
        if !cache_hit {
            let bytes = read_regular_file_nofollow(&sheet_path, 16 * 1024 * 1024)?;
            let decoded = decode_png_rgba8(&bytes).ok()?;
            self.cached_sheet = Some(CachedBuddySheet {
                buddy_id: self.active_buddy_id.clone(),
                sheet_blake3: cache_key,
                decoded,
            });
        }
        let cached = self.cached_sheet.as_ref()?;
        let (width, height, pixels) = extract_pose_frame_rgb565(
            &cached.decoded,
            pose,
            animation,
            row_override,
            resolved_col,
            (frame_w, frame_h),
            bg_rgb,
        )
        .ok()?;
        Some(ExtractedSpriteFrame {
            width,
            height,
            pixels,
            bob,
        })
    }

    fn maybe_plan_ambient_hw_push(&mut self, effects: &mut BuddyEffects) -> Result<(), BuddyError> {
        if !self.hw.hw_display_active() || !self.buddy_enabled || self.boring_exit_requested {
            return Ok(());
        }
        let palette = resolve_oled_biome_palette(&self.display_biome);
        let pose = self.pose.clone();
        let anim = self.animation.clone();
        let frame_col = self.ambient_frame_idx;
        let sprite = self
            .extract_active_buddy_frame(&pose, &anim, frame_col, palette.bg_rgb)
            .unwrap_or_else(|| {
                let accent = rgb8_to_rgb565(
                    palette.accent_rgb.0,
                    palette.accent_rgb.1,
                    palette.accent_rgb.2,
                );
                ExtractedSpriteFrame {
                    width: 16,
                    height: 16,
                    pixels: vec![accent; 16 * 16],
                    bob: (0, 0),
                }
            });
        let mut badge_hash = None;
        if let Some((digest, upload_opt)) =
            self.hw
                .plan_asset_upload(sprite.width, sprite.height, &sprite.pixels)?
        {
            badge_hash = Some(digest);
            if let Some(upload_call) = upload_opt {
                effects.hw_calls.push(upload_call);
            }
        }
        if let Some(draw_call) = self.hw.plan_ambient_draw(
            &self.active_buddy_label,
            &self.pose,
            &self.display_biome,
            self.quip.as_deref(),
            self.stats,
            badge_hash.as_deref().map(|h| (h, sprite.bob)),
        )? {
            effects.hw_calls.push(draw_call);
        }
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
                Ok(self.apply_watched_state_entry(svc_id, key, payload))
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
    ) -> BuddyEffects {
        if key == "hw.display_active" && matches!(service_id, None | Some("hw")) {
            // When `hw` explicitly reports `terminal_connected`, gate ambient push on an actual
            // connected physical/virtual/sim display so disconnected hosts emit zero `hw.draw` RPCs.
            let active = match payload
                .and_then(|p| p.get("terminal_connected"))
                .and_then(Value::as_bool)
            {
                Some(connected) => connected,
                None => payload
                    .and_then(|p| p.get("active"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            let muted = payload
                .and_then(|p| p.get("audio_muted"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            // If `hw` restarted and now holds zero leases, drop any stale cached lease + frame so
            // Buddy re-acquires and redraws even if the restarted broker reuses the same lease_id.
            if payload.and_then(|p| p.get("active_lease_id")) == Some(&Value::Null) {
                self.hw.clear_lease();
            }
            return self.set_hw_display_active(active, muted);
        }
        if is_speak_status_state_key(service_id, key) {
            let listening = extract_speak_listening(payload);
            return self.set_speak_listening(listening);
        }
        BuddyEffects::default()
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
    HwLeaseAcquire { tier: u8 },
    HwAssetUpload { digest: String },
    HwDraw,
    HwOther,
}

/// Runs the outbound-only `owo-buddyd` (`service_id = "buddy"`) service loop over `owod.sock`,
/// reconnecting via `owo_ctl::ProductDaemonRunner` on hub hangup/EOF or `hub.draining` and
/// exiting cleanly only on explicit shutdown (SIGTERM, `lifecycle.quit`, or Boring mode) or
/// fail-closed on security/fatal errors.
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

/// Runs `owo-buddyd` against `owod.sock` on a zero-wakeup [`EventReactor`] with an optional
/// async-signal-safe [`owo_ctl::WakePipe`] read descriptor (`0 Hz` indefinite `kqueue` wait
/// when idle, woken by `owod.sock`, `FSEvents`, `LlmWorker`, `IOPS` power callback, and
/// `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE`).
pub fn run_owod_service_loop_with_wake(
    socket_path: &Path,
    service: Arc<Mutex<BuddyService>>,
    shutdown: &AtomicBool,
    wake_fd: Option<RawFd>,
) -> Result<DaemonExitReason, BuddyError> {
    enum BuddySession {
        BoringExit,
        Live(BuddyLiveSession),
    }

    let exit_reason = std::cell::Cell::new(DaemonExitReason::ShutdownSignal);
    let fatal_error: std::cell::RefCell<Option<BuddyError>> = std::cell::RefCell::new(None);
    let mut last_logged_err: Option<String> = None;
    let mut runner = owo_ctl::ProductDaemonRunner::new_uptime(
        owo_ctl::BackoffConfig::default(),
        0x4255_4444_u64 ^ u64::from(std::process::id()),
    )
    .with_socket_path(socket_path);

    let runner_exit = runner.run(
        shutdown,
        || {
            match connect_buddy_session(socket_path, &service) {
                Ok(None) => {
                    last_logged_err = None;
                    exit_reason.set(DaemonExitReason::BoringMode);
                    Ok(BuddySession::BoringExit)
                }
                Ok(Some(live)) => {
                    last_logged_err = None;
                    Ok(BuddySession::Live(live))
                }
                Err(BuddyError::Ctl(err)) => {
                    let msg = err.to_string();
                    if last_logged_err.as_deref() != Some(msg.as_str()) {
                        eprintln!("owo-buddyd: hub connect/register failed (will retry): {msg}");
                        last_logged_err = Some(msg);
                    }
                    Err(err)
                }
                Err(err) => {
                    *fatal_error.borrow_mut() = Some(err);
                    // Exit via Shutdown branch below once `fatal_error` is recorded.
                    Ok(BuddySession::BoringExit)
                }
            }
        },
        |session| match session {
            BuddySession::BoringExit => owo_ctl::SessionExit::Shutdown,
            BuddySession::Live(mut live) => {
                let mut reason_out = exit_reason.get();
                let mut fatal_out = None;
                let res = serve_buddy_session(
                    &mut live,
                    &service,
                    shutdown,
                    wake_fd,
                    &mut reason_out,
                    &mut fatal_out,
                );
                exit_reason.set(reason_out);
                if let Some(err) = fatal_out {
                    *fatal_error.borrow_mut() = Some(err);
                }
                res
            }
        },
    );

    if let Some(err) = fatal_error.into_inner() {
        return Err(err);
    }
    let final_exit_reason = exit_reason.get();
    if runner_exit == owo_ctl::RunnerExit::SecurityHalted {
        let err = runner
            .last_error()
            .map(|e| BuddyError::InvalidParams(format!("hub peer security check failed: {e}")))
            .unwrap_or_else(|| BuddyError::InvalidParams("hub peer security check failed".into()));
        return Err(err);
    }
    if final_exit_reason == DaemonExitReason::ShutdownSignal {
        if let Ok(mut guard) = service.lock() {
            let _ = guard.shutdown_for_boring_mode();
        }
    }
    Ok(final_exit_reason)
}

struct BuddyLiveSession {
    stream: std::os::unix::net::UnixStream,
    max_frame_bytes: usize,
    next_req_id: u64,
    pending_reqs: HashMap<u64, PendingOutboundReq>,
}

fn connect_buddy_session(
    socket_path: &Path,
    service: &Arc<Mutex<BuddyService>>,
) -> Result<Option<BuddyLiveSession>, BuddyError> {
    let mut client = CtlClient::connect_with_policy(
        socket_path,
        Duration::from_secs(5),
        &PeerAuthPolicy::default(),
    )?;

    let pid = std::process::id().max(1);
    let hello_res = client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Product,
        client: ClientIdentity {
            service_id: Some(BUDDY_SERVICE_ID.to_owned()),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid,
            instance_id: format!("owo-buddyd-{pid}"),
        },
        capabilities: vec!["commands".into(), "state".into(), "events".into()],
        features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
        required_features: Vec::new(),
    })?;
    let max_frame_bytes = (hello_res.max_frame_bytes as usize).min(MAX_FRAME_BYTES);

    // 1. Fetch initial config fail-closed BEFORE registering — self-exit immediately on Boring!
    let cfg_res = client.call("config.get", Map::new())?;
    if let Some(Value::Object(cfg_map)) = cfg_res.get("config") {
        let effects = {
            let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
            guard.apply_config_map(cfg_map)?
        };
        if effects.boring_exit {
            let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
            let _ = guard.shutdown_for_boring_mode()?;
            drop(guard);
            // Notify `owod` of intentional Boring-mode self-stop so the supervisor clears any
            // pending launch without invoking `launchctl bootout` or counting a crash.
            let mut stop_params = Map::new();
            stop_params.insert("service_id".into(), Value::String(BUDDY_SERVICE_ID.to_owned()));
            stop_params.insert("self_stop".into(), Value::Bool(true));
            if let Err(err) = client.call("service.stop", stop_params) {
                eprintln!("owo-buddyd: Boring-mode clean service.stop failed (continuing exit): {err}");
            }
            return Ok(None);
        }
    }

    // 2. Subscribe to `log.subscribe` with explicit self-log suppression (`exclude_service: "buddy"`).
    let mut log_sub = Map::new();
    log_sub.insert(
        "exclude_service".into(),
        Value::String(BUDDY_SERVICE_ID.to_owned()),
    );
    let _ = client.call("log.subscribe", log_sub)?;

    // 3. Subscribe to `config.changed`, `speak.*`, `mux.*`, and `pty.*` events.
    let ev_sub = EventSubscribeParams {
        topics: vec![
            "config.changed".to_owned(),
            "speak.*".to_owned(),
            "mux.*".to_owned(),
            "pty.*".to_owned(),
        ],
        hub_epoch: None,
        since_seq: None,
        extra: Map::new(),
    };
    let _ = client.call("events.subscribe", to_json_map(&ev_sub)?)?;

    // 4. Issue ONE wildcard `state.watch` (avoiding per-subscriber overwrite in `owod`) and apply
    // any pre-existing `hw.display_active` or `speak.*` entries from the initial snapshot.
    let watch = StateWatchParams {
        service_id: None,
        key: None,
        host_id: None,
        hub_epoch: None,
        since_seq: None,
    };
    let watch_res = client.call("state.watch", to_json_map(&watch)?)?;
    let mut startup_hw_effects = BuddyEffects::default();
    if let Some(entries) = watch_res.get("snapshot").and_then(Value::as_array) {
        let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
        for entry in entries {
            if let Some(obj) = entry.as_object() {
                let svc_id = obj.get("service_id").and_then(Value::as_str);
                let key = obj.get("key").and_then(Value::as_str).unwrap_or_default();
                let payload = obj.get("payload").and_then(Value::as_object);
                let eff = guard.apply_watched_state_entry(svc_id, key, payload);
                startup_hw_effects.hw_calls.extend(eff.hw_calls);
                startup_hw_effects.audio_cmds.extend(eff.audio_cmds);
            }
        }
    }

    // 5. Register `service_id = "buddy"` + `AbilityManifest` LAST so `service.call` cannot race
    // with the startup `client.call(...)` exchanges above.
    let reg = RegisterParams {
        service_id: BUDDY_SERVICE_ID.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        abilities: build_ability_manifest(),
        capabilities: vec!["commands".into(), "state".into(), "events".into()],
        pid,
        host_id: None,
        extra: Map::new(),
    };
    let _ = client.call("service.register", to_json_map(&reg)?)?;

    let mut stream = client.into_inner();
    let mut next_req_id: u64 = 10_001;
    let mut pending_reqs: HashMap<u64, PendingOutboundReq> = HashMap::new();

    // Publish initial bounded `< 4 KiB` state projections and any startup HW lease acquire.
    {
        let guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
        publish_all_states(&mut stream, &guard, max_frame_bytes)?;
    }
    flush_effects(
        &mut stream,
        service,
        &startup_hw_effects,
        &mut next_req_id,
        &mut pending_reqs,
        max_frame_bytes,
    )?;

    Ok(Some(BuddyLiveSession {
        stream,
        max_frame_bytes,
        next_req_id,
        pending_reqs,
    }))
}

fn serve_buddy_session(
    session: &mut BuddyLiveSession,
    service: &Arc<Mutex<BuddyService>>,
    shutdown: &AtomicBool,
    wake_fd: Option<RawFd>,
    exit_reason: &mut DaemonExitReason,
    fatal_error: &mut Option<BuddyError>,
) -> owo_ctl::SessionExit {
    match serve_buddy_session_inner(
        &mut session.stream,
        session.max_frame_bytes,
        &mut session.next_req_id,
        &mut session.pending_reqs,
        service,
        shutdown,
        wake_fd,
        exit_reason,
    ) {
        Ok(exit) => exit,
        Err(BuddyError::Ctl(err)) if err.is_peer_closed() => owo_ctl::SessionExit::Disconnected,
        Err(BuddyError::Ctl(err)) => owo_ctl::SessionExit::Error(err),
        Err(err) => {
            *fatal_error = Some(err);
            owo_ctl::SessionExit::Shutdown
        }
    }
}

fn send_clean_self_stop(
    stream: &mut std::os::unix::net::UnixStream,
    next_req_id: &mut u64,
    max_frame_bytes: usize,
) {
    let req_id = *next_req_id;
    *next_req_id = next_req_id.saturating_add(2);
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String(BUDDY_SERVICE_ID.to_owned()));
    params.insert("self_stop".into(), Value::Bool(true));
    if let Err(err) = write_frame(
        stream,
        &Envelope::Req {
            id: req_id,
            method: "service.stop".to_owned(),
            params,
        },
        max_frame_bytes,
    ) {
        if !err.is_peer_closed() {
            eprintln!("owo-buddyd: clean service.stop write failed (continuing exit): {err}");
        }
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if remaining.is_zero() {
            break;
        }
        match wait_ready(stream.as_raw_fd(), PollInterest::Readable, remaining) {
            Ok(ready) if ready.readable => {
                let _ = stream.set_read_timeout(Some(remaining));
                match owo_ctl::read_frame(stream, max_frame_bytes) {
                    Ok(Envelope::ResOk { id, .. }) if id == req_id => break,
                    Ok(Envelope::ResErr { id, error }) if id == req_id => {
                        eprintln!(
                            "owo-buddyd: clean service.stop rejected (continuing exit): {}",
                            error.message
                        );
                        break;
                    }
                    Ok(Envelope::Notify { method, params, .. }) if method == "stream.open" => {
                        // Drain trailing 4-byte stream_id tag + SCM_RIGHTS FD so framing stays synced.
                        let kind = match params.get("fd_kind").and_then(Value::as_str) {
                            Some("socket") => StreamFdKind::Socket,
                            Some("blob") => StreamFdKind::Blob,
                            _ => StreamFdKind::Shm,
                        };
                        let mut tag = [0u8; 4];
                        if recv_stream_fd(stream.as_raw_fd(), &mut tag, kind).is_err() {
                            break;
                        }
                    }
                    Ok(_) => continue,
                    Err(err) => {
                        if !err.is_peer_closed() {
                            eprintln!(
                                "owo-buddyd: clean service.stop read failed (continuing exit): {err}"
                            );
                        }
                        break;
                    }
                }
            }
            Ok(_) => break,
            Err(err) => {
                eprintln!("owo-buddyd: clean service.stop wait failed (continuing exit): {err}");
                break;
            }
        }
    }
}

fn perform_boring_mode_clean_exit(
    stream: &mut std::os::unix::net::UnixStream,
    service: &Arc<Mutex<BuddyService>>,
    next_req_id: &mut u64,
    pending_reqs: &mut HashMap<u64, PendingOutboundReq>,
    max_frame_bytes: usize,
    exit_reason: &mut DaemonExitReason,
) -> Result<owo_ctl::SessionExit, BuddyError> {
    let (_, shut_effects) = {
        let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
        guard.shutdown_for_boring_mode()?
    };
    flush_effects(
        stream,
        service,
        &shut_effects,
        next_req_id,
        pending_reqs,
        max_frame_bytes,
    )?;
    send_clean_self_stop(stream, next_req_id, max_frame_bytes);
    *exit_reason = DaemonExitReason::BoringMode;
    Ok(owo_ctl::SessionExit::Shutdown)
}

#[allow(clippy::too_many_arguments)]
fn serve_buddy_session_inner(
    stream: &mut std::os::unix::net::UnixStream,
    max_frame_bytes: usize,
    next_req_id: &mut u64,
    pending_reqs: &mut HashMap<u64, PendingOutboundReq>,
    service: &Arc<Mutex<BuddyService>>,
    shutdown: &AtomicBool,
    wake_fd: Option<RawFd>,
    exit_reason: &mut DaemonExitReason,
) -> Result<owo_ctl::SessionExit, BuddyError> {
    const TOK_STREAM: usize = 1;
    const TOK_WAKE: usize = 2;

    let mut reactor = EventReactor::new()?;
    let stream_fd = stream.as_raw_fd();
    reactor.register_read(stream_fd, TOK_STREAM)?;
    if let Some(wfd) = wake_fd {
        reactor.register_read(wfd, TOK_WAKE)?;
    }

    let power_dirty = Arc::new(AtomicBool::new(true));
    #[cfg(target_os = "macos")]
    let _power_watcher = crate::llm_worker::macos_power_and_pressure::PowerSourceWatcher::start(
        reactor.waker(),
        Arc::clone(&power_dirty),
    );
    {
        let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
        guard.set_event_waker(Some(reactor.waker()));
    }

    struct SessionReactorGuard<'a> {
        reactor: EventReactor,
        stream_fd: RawFd,
        wake_fd: Option<RawFd>,
        service: &'a Arc<Mutex<BuddyService>>,
    }
    impl Drop for SessionReactorGuard<'_> {
        fn drop(&mut self) {
            if let Ok(mut guard) = self.service.lock() {
                guard.set_event_waker(None);
                guard.last_session_wakeups = self.reactor.wakeups();
            }
            let _ = self.reactor.deregister(self.stream_fd);
            if let Some(wfd) = self.wake_fd {
                let _ = self.reactor.deregister(wfd);
            }
        }
    }
    let mut reactor_guard = SessionReactorGuard {
        reactor,
        stream_fd,
        wake_fd,
        service,
    };

    let mut events: Vec<PollEvent> = Vec::with_capacity(8);
    while !shutdown.load(Ordering::Acquire) {
        let tick_effects = {
            let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
            if power_dirty.swap(false, Ordering::AcqRel) {
                guard.refresh_battery_status();
            }
            guard.tick()?
        };
        if tick_effects.boring_exit {
            return perform_boring_mode_clean_exit(
                stream,
                service,
                next_req_id,
                pending_reqs,
                max_frame_bytes,
                exit_reason,
            );
        }
        flush_effects(
            stream,
            service,
            &tick_effects,
            next_req_id,
            pending_reqs,
            max_frame_bytes,
        )?;

        let poll_timeout = {
            let guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
            guard.idle_poll_timeout()
        };
        let effective_timeout = if reactor_guard.wake_fd.is_some() {
            poll_timeout
        } else {
            let cap = Duration::from_millis(50);
            Some(poll_timeout.map_or(cap, |t| t.min(cap)))
        };

        reactor_guard
            .reactor
            .wait(&mut events, effective_timeout)
            .map_err(BuddyError::Ctl)?;

        let mut stream_readable = false;
        let mut stream_hangup = false;
        for ev in &events {
            if ev.token == TOK_WAKE {
                if let Some(wfd) = reactor_guard.wake_fd {
                    let _ = drain_wake_fd(wfd);
                    if ev.hangup {
                        let _ = reactor_guard.reactor.deregister(wfd);
                        reactor_guard.wake_fd = None;
                    }
                }
            } else if ev.token == TOK_STREAM {
                if ev.readable {
                    stream_readable = true;
                }
                if ev.hangup {
                    stream_hangup = true;
                }
            }
        }
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        if !stream_readable {
            if stream_hangup {
                return Ok(owo_ctl::SessionExit::Disconnected);
            }
            continue;
        }

        let env = match owo_ctl::read_frame(stream, max_frame_bytes) {
            Ok(e) => e,
            Err(err) if err.is_peer_closed() => return Ok(owo_ctl::SessionExit::Disconnected),
            Err(err) => return Err(BuddyError::Ctl(err)),
        };

        match env {
            Envelope::Ping { ts_ms } => {
                write_frame(stream, &Envelope::Pong { ts_ms }, max_frame_bytes)?;
            }
            Envelope::Pong { .. } => {}
            Envelope::Notify { method, params, .. } => {
                if method == "lifecycle.quit" {
                    let (_, shut_effects) = {
                        let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                        guard.shutdown_for_boring_mode()?
                    };
                    let _ = flush_effects(
                        stream,
                        service,
                        &shut_effects,
                        next_req_id,
                        pending_reqs,
                        max_frame_bytes,
                    );
                    *exit_reason = DaemonExitReason::ShutdownSignal;
                    return Ok(owo_ctl::SessionExit::Shutdown);
                } else if method == "stream.open" {
                    handle_incoming_stream_open(stream, &params, service)?;
                } else {
                    let effects = {
                        let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                        guard.handle_notify(&method, &params)?
                    };
                    if effects.hub_draining {
                        return Ok(owo_ctl::SessionExit::Draining {
                            reconnect_after_ms: owo_ctl::parse_hub_draining_reconnect_ms(&params),
                        });
                    }
                    if effects.boring_exit {
                        return perform_boring_mode_clean_exit(
                            stream,
                            service,
                            next_req_id,
                            pending_reqs,
                            max_frame_bytes,
                            exit_reason,
                        );
                    }
                    flush_effects(
                        stream,
                        service,
                        &effects,
                        next_req_id,
                        pending_reqs,
                        max_frame_bytes,
                    )?;
                }
            }
            Envelope::Req { id, method, params } => {
                if method == "service.call" {
                    let action = params
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let arguments = match params.get("arguments") {
                        None | Some(Value::Null) => Map::new(),
                        Some(Value::Object(map)) => map.clone(),
                        Some(_) => {
                            let err = BuddyError::InvalidParams(
                                "service.call arguments must be a JSON object".into(),
                            );
                            write_frame(
                                stream,
                                &Envelope::ResErr {
                                    id,
                                    error: err.to_error_object(),
                                },
                                max_frame_bytes,
                            )?;
                            continue;
                        }
                    };

                    let dispatch_res = {
                        let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                        guard.dispatch_action(&action, &arguments)
                    };

                    match dispatch_res {
                        Ok(outcome) => {
                            write_frame(
                                stream,
                                &Envelope::ResOk {
                                    id,
                                    result: outcome.result,
                                },
                                max_frame_bytes,
                            )?;
                            if outcome.effects.boring_exit {
                                return perform_boring_mode_clean_exit(
                                    stream,
                                    service,
                                    next_req_id,
                                    pending_reqs,
                                    max_frame_bytes,
                                    exit_reason,
                                );
                            }
                            flush_effects(
                                stream,
                                service,
                                &outcome.effects,
                                next_req_id,
                                pending_reqs,
                                max_frame_bytes,
                            )?;
                        }
                        Err(err) => {
                            write_frame(
                                stream,
                                &Envelope::ResErr {
                                    id,
                                    error: err.to_error_object(),
                                },
                                max_frame_bytes,
                            )?;
                        }
                    }
                } else {
                    write_frame(
                        stream,
                        &Envelope::ResErr {
                            id,
                            error: owo_ctl::ErrorObject::new(
                                ErrorCode::MethodNotFound,
                                format!("owo-buddyd does not handle direct method '{method}'"),
                            ),
                        },
                        max_frame_bytes,
                    )?;
                }
            }
            Envelope::ResOk { id, result } => match pending_reqs.remove(&id) {
                Some(PendingOutboundReq::ConfigGet) => {
                    if let Some(Value::Object(cfg_map)) = result.get("config") {
                        let effects = {
                            let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                            guard.apply_config_map(cfg_map)?
                        };
                        if effects.boring_exit {
                            return perform_boring_mode_clean_exit(
                                stream,
                                service,
                                next_req_id,
                                pending_reqs,
                                max_frame_bytes,
                                exit_reason,
                            );
                        }
                        flush_effects(
                            stream,
                            service,
                            &effects,
                            next_req_id,
                            pending_reqs,
                            max_frame_bytes,
                        )?;
                    }
                }
                Some(PendingOutboundReq::HwLeaseAcquire { tier }) => {
                    if let Some(lease_id) = result.get("lease_id").and_then(Value::as_str) {
                        let resolved_tier = result
                            .get("tier")
                            .and_then(Value::as_u64)
                            .and_then(|v| u8::try_from(v).ok())
                            .unwrap_or(tier);
                        let effects = {
                            let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                            guard.record_hw_lease_acquired(resolved_tier, lease_id.to_owned());
                            guard.plan_post_lease_acquire_hw_draw(resolved_tier)?
                        };
                        flush_effects(
                            stream,
                            service,
                            &effects,
                            next_req_id,
                            pending_reqs,
                            max_frame_bytes,
                        )?;
                    }
                }
                Some(
                    PendingOutboundReq::HwAssetUpload { .. }
                    | PendingOutboundReq::HwDraw
                    | PendingOutboundReq::HwOther,
                )
                | None => {}
            },
            Envelope::ResErr { id, .. } => match pending_reqs.remove(&id) {
                Some(PendingOutboundReq::HwAssetUpload { digest }) => {
                    let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                    guard.rollback_hw_asset_upload(&digest);
                }
                Some(PendingOutboundReq::HwLeaseAcquire { .. }) => {
                    let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                    guard.record_hw_lease_error();
                }
                Some(PendingOutboundReq::HwDraw) => {
                    let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
                    guard.clear_hw_lease();
                }
                Some(PendingOutboundReq::ConfigGet | PendingOutboundReq::HwOther) | None => {}
            },
            _ => {}
        }
    }

    send_clean_self_stop(stream, next_req_id, max_frame_bytes);
    *exit_reason = DaemonExitReason::ShutdownSignal;
    Ok(owo_ctl::SessionExit::Shutdown)
}

fn handle_incoming_stream_open(
    stream: &mut std::os::unix::net::UnixStream,
    params: &Map<String, Value>,
    service: &Arc<Mutex<BuddyService>>,
) -> Result<(), BuddyError> {
    let stream_id = params
        .get("stream_id")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| BuddyError::InvalidParams("stream.open notify missing stream_id".into()))?;
    let fd_kind_str = params
        .get("fd_kind")
        .and_then(Value::as_str)
        .unwrap_or("shm");
    let expected_kind = match fd_kind_str {
        "shm" => StreamFdKind::Shm,
        "socket" => StreamFdKind::Socket,
        "blob" => StreamFdKind::Blob,
        _ => return Ok(()),
    };

    // Always drain the 4-byte stream tag + 1 FD via `SCM_RIGHTS` so non-`shm` handoffs never
    // desync subsequent `read_frame()` boundaries.
    let mut tag = [0u8; 4];
    let (n, fd) = recv_stream_fd(stream.as_raw_fd(), &mut tag, expected_kind)?;
    if n != 4 || u32::from_be_bytes(tag) != stream_id {
        return Ok(());
    }
    if expected_kind != StreamFdKind::Shm {
        drop(fd);
        return Ok(());
    }

    // Reject undersized or over-cap `shm` regions cleanly without crashing the daemon.
    if let Ok(region) = ShmRegion::map_from_fd(&fd, true) {
        let mut guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
        let _ = guard.attach_shm_stream(stream_id, region);
    }
    Ok(())
}

fn flush_effects<W: io::Write>(
    stream: &mut W,
    service: &Arc<Mutex<BuddyService>>,
    effects: &BuddyEffects,
    next_req_id: &mut u64,
    pending_reqs: &mut HashMap<u64, PendingOutboundReq>,
    max_frame_bytes: usize,
) -> Result<(), BuddyError> {
    if effects.state_dirty {
        let guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
        publish_ambient_and_minigame_states(stream, &guard, max_frame_bytes)?;
    }
    if effects.pack_updated {
        let summary_map = {
            let guard = service.lock().map_err(|_| BuddyError::LockPoisoned)?;
            guard.pack_index_state_map()?
        };
        publish_pack_index_state_map(stream, summary_map.clone(), max_frame_bytes)?;
        let emit = EventEmitParams {
            topic: EVENT_TOPIC_PACK_UPDATED.to_owned(),
            source_service: BUDDY_SERVICE_ID.to_owned(),
            payload: summary_map,
            hub_epoch: None,
            seq: None,
            origin_host: None,
            hop_count: None,
        };
        write_frame(
            stream,
            &Envelope::Notify {
                method: "events.emit".to_owned(),
                seq: None,
                ts_ms: None,
                params: to_json_map(&emit)?,
            },
            max_frame_bytes,
        )?;
    }
    if effects.refresh_config {
        let req_id = *next_req_id;
        *next_req_id = next_req_id.saturating_add(2);
        pending_reqs.insert(req_id, PendingOutboundReq::ConfigGet);
        write_frame(
            stream,
            &Envelope::Req {
                id: req_id,
                method: "config.get".to_owned(),
                params: Map::new(),
            },
            max_frame_bytes,
        )?;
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
        write_frame(
            stream,
            &Envelope::Notify {
                method: "events.emit".to_owned(),
                seq: None,
                ts_ms: None,
                params: to_json_map(&emit)?,
            },
            max_frame_bytes,
        )?;
    }
    for hw_call in &effects.hw_calls {
        let req_id = *next_req_id;
        *next_req_id = next_req_id.saturating_add(2);
        let kind = match hw_call.action.as_str() {
            "lease_acquire" => PendingOutboundReq::HwLeaseAcquire {
                tier: hw_call
                    .arguments
                    .get("tier")
                    .and_then(Value::as_u64)
                    .and_then(|v| u8::try_from(v).ok())
                    .unwrap_or(HW_TIER_AMBIENT),
            },
            "asset_upload" => PendingOutboundReq::HwAssetUpload {
                digest: hw_call.asset_digest.clone().unwrap_or_default(),
            },
            "draw" => PendingOutboundReq::HwDraw,
            _ => PendingOutboundReq::HwOther,
        };
        pending_reqs.insert(req_id, kind);
        let call = ServiceCallParams {
            service_id: hw_call.service_id.clone(),
            action: hw_call.action.clone(),
            arguments: hw_call.arguments.clone(),
            timeout_ms: Some(1_000),
            call_stack: vec![BUDDY_SERVICE_ID.to_owned()],
            deadline_unix_ms: None,
            idempotency_key: None,
            target_host: None,
            approval_token: None,
        };
        write_frame(
            stream,
            &Envelope::Req {
                id: req_id,
                method: "service.call".to_owned(),
                params: to_json_map(&call)?,
            },
            max_frame_bytes,
        )?;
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
        summary_state: Some(if !service.buddy_enabled || service.sleeping {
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

fn read_regular_file_nofollow(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > u64::try_from(max_bytes).ok()? {
        return None;
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    let n = file
        .take(u64::try_from(max_bytes).ok()?.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    (n <= max_bytes).then_some(buf)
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
    use owo_ctl::read_frame;

    fn decode_all_envelopes(bytes: &[u8]) -> Result<Vec<Envelope>, Box<dyn std::error::Error>> {
        let mut cursor = io::Cursor::new(bytes);
        let mut out = Vec::new();
        while (cursor.position() as usize) < bytes.len() {
            out.push(read_frame(&mut cursor, MAX_FRAME_BYTES)?);
        }
        Ok(out)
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
                Envelope::Notify { method, params, .. } if method == "state.publish" => {
                    params.get("key").and_then(Value::as_str).map(ToOwned::to_owned)
                }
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
        let mut ambient_buf = Vec::new();
        let mut next_req_id = 1u64;
        let mut pending = HashMap::new();
        let ambient_effects = BuddyEffects {
            state_dirty: true,
            pack_updated: false,
            ..BuddyEffects::default()
        };
        flush_effects(
            &mut ambient_buf,
            &shared,
            &ambient_effects,
            &mut next_req_id,
            &mut pending,
            MAX_FRAME_BYTES,
        )?;
        let ambient_frames = decode_all_envelopes(&ambient_buf)?;
        let ambient_keys: Vec<String> = ambient_frames
            .iter()
            .filter_map(|env| match env {
                Envelope::Notify { method, params, .. } if method == "state.publish" => {
                    params.get("key").and_then(Value::as_str).map(ToOwned::to_owned)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            ambient_keys,
            vec![
                STATE_KEY_AMBIENT.to_owned(),
                STATE_KEY_MINIGAME.to_owned(),
            ]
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
        let mut pack_buf = Vec::new();
        let pack_effects = BuddyEffects {
            state_dirty: true,
            pack_updated: true,
            ..BuddyEffects::default()
        };
        flush_effects(
            &mut pack_buf,
            &shared,
            &pack_effects,
            &mut next_req_id,
            &mut pending,
            MAX_FRAME_BYTES,
        )?;
        let pack_frames = decode_all_envelopes(&pack_buf)?;
        let pack_keys: Vec<String> = pack_frames
            .iter()
            .filter_map(|env| match env {
                Envelope::Notify { method, params, .. } if method == "state.publish" => {
                    params.get("key").and_then(Value::as_str).map(ToOwned::to_owned)
                }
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
    fn idle_poll_timeout_is_indefinite_when_idle_and_bounded_when_timer_active()
    -> Result<(), Box<dyn std::error::Error>> {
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

        svc.transient_pose_until_ms = Some(3_500);
        assert_eq!(
            svc.idle_poll_timeout(),
            Some(Duration::from_millis(100)),
            "transient pose timer must use 100 ms poll"
        );
        Ok(())
    }
}
