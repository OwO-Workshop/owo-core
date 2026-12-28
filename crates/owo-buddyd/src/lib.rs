//! Optional Zone B1 OwO Buddy daemon (`service_id = "buddy"`).
//!
//! Owns:
//! - Sole `FSEvents` pack watcher on `~/.owo/buddy/` (`80 ms + 120 ms` debounce, PNG `IEND` check,
//!   LKG fallback, monotonic `pack_rev`, BLAKE3 asset index)
//! - Hardened `~/.owo/buddy/buddy.db` (`0600`, `WAL`, `fullfsync=ON`, pre-migration `.pre-v<N>.bak`,
//!   `db-versions.json`, `kv_state` / `buddy_profiles` / `ledger`)
//! - Strictly 1-file `buddy.json` (`voice_prompt <= 280` chars)
//! - `BuddyBrain` (`code | local_llm | off`) with exhaustive `_ => None`, `reaction_depth == 0`,
//!   and self-log suppression (`exclude_service = "buddy"`)
//! - Bounded declarative JSON FSM props (`temple-brazier`), non-punishing soft-floor Tamagotchi
//!   (`40..=100`, `30..=100`, monotonic `focus_xp`), and `MiniGame` trait (`crabby-jump`)
//! - Opt-in `AudioCmd` (fail-closed hard-mute on `OwO Speak` `Listening`) & `hw.display_active`-gated
//!   hardware display pushes (`0%` HW CPU when inactive)
//! - Always-available Helper brain (`buddy.ask`, lazy `0 MB` GGUF) across all biomes
//! - Clean daemon shutdown WAL checkpoint + resource release

pub mod audio;
pub mod brain;
pub mod care;
pub mod db;
pub mod error;
pub mod hash;
pub mod hw_push;
pub mod llm_worker;
#[cfg(target_os = "macos")]
pub mod macos_ui;
pub mod minigame;
pub mod props;
pub mod service;
pub mod studio;
pub mod watcher;

pub use audio::{AudioController, AudioStatus};
pub use brain::{
    BUDDY_SERVICE_ID, BrainEvent, BrainKind, BuddyAskContext, BuddyAskResult, BuddyBrain,
    BuddyBrainRuntime, BuddyReaction, CodeBrain, LocalLlmBrain, MAX_VOICE_PROMPT_CHARS, OffBrain,
    WorkspaceAction, parse_and_validate_ask_json, pick_sanitized_quip, resolve_available_biomes,
    validate_voice_prompt, validate_workspace_action,
};
pub use care::{
    happiness_for_hearts, hearts_from_happiness, CareAction, CareDelta, DECAY_INTERVAL_MS,
    ENERGY_MAX, ENERGY_MIN, HAPPINESS_MAX, HAPPINESS_MIN, HEARTS_MAX, NAP_RECHARGE_INTERVAL_MS,
    TamagotchiStats,
};
pub use db::{
    BUDDY_DB_FILENAME, BUDDY_DB_SCHEMA_VERSION, BuddyDb, BuddyMigration, BuddyMigrationOutcome,
    BuddyProfileRow, DB_VERSIONS_FILENAME, DbVersionRecord, LedgerEntry, NewLedgerEntry,
    buddy_db_migrations, pre_migration_backup_path, read_sqlite_header_user_version,
    resolve_default_buddy_root,
};
pub use error::BuddyError;
pub use hash::{blake3_hash, blake3_hex, rgb8_to_rgb565};
pub use hw_push::{
    DEFAULT_HW_LEASE_TTL_MS, HW_LEASE_RENEW_AFTER_MS, HW_SERVICE_ID, HW_TIER_AMBIENT,
    HW_TIER_INTERACTIVE, BuddyHwView, HwDisplayPusher, HwDisplayStateDelta, HwIntent, HwPushStatus,
    HwReply, compute_hw_asset_blake3, parse_hw_display_state_delta,
};
pub use llm_worker::{
    AMBIENT_COOLDOWN_MS, AMBIENT_MAX_TOKENS, ASK_MAX_TOKENS, AmbientLlmRequest, AmbientLlmResult,
    AskLlmRequest, AskLlmResponse, CandleQwenBackend, DEFAULT_AMBIENT_TIMEOUT_MS,
    DEFAULT_ASK_TIMEOUT_MS, DEFAULT_MAX_MODEL_BYTES, DiscoveredModel, GGUF_MAGIC,
    IDLE_UNLOAD_REASON, InferenceDevice, LAZY_UNLOADED_REASON, LOW_BATTERY_THRESHOLD_PCT,
    LlmBackend, LlmStatusSnapshot, LlmWorker, MAX_AMBIENT_SUMMARY_CHARS, MAX_QUIP_CHARS,
    MAX_REPLY_CHARS, MAX_TOKENIZER_BYTES, MEMORY_PRESSURE_UNLOAD_REASON, MODELS_SUBDIR,
    MemoryPressureLevel, UNTRUSTED_CLOSE_TAG, UNTRUSTED_OPEN_TAG, WORKER_QUEUE_CAPACITY,
    build_ambient_prompt, build_ask_prompt, detect_low_battery, discover_model_in_dir,
    evaluate_power_source_low_battery, parse_pmset_low_battery, redact_sensitive_text,
    sanitize_ambient_summary, sanitize_quip, sanitize_reply, sanitize_untrusted_text,
};
pub use minigame::{
    CRABBY_JUMP_ID, CrabbyJump, MiniGame, MiniGameFrame, MiniGameInput, MiniGameObstacle,
    MiniGameStepOutcome, create_minigame,
};
pub use props::{PropFsm, PropStateSnapshot, PropTransition, parse_prop_trigger_event};
pub use service::{
    AmbientBuddyState, BuddyActionOutcome, BuddyEffects, BuddyService, BuddyServiceConfig,
    BuddyStatusResult, CONFIG_KEY_QUIP_MIN_DWELL_MS, DEFAULT_QUIP_MIN_DWELL_MS, DaemonExitReason,
    EVENT_TOPIC_AUDIO_CMD, EVENT_TOPIC_PACK_UPDATED,
    FALLBACK_BUDDY_ID, MAX_SHM_STREAMS, MiniGameStateProjection, PackIndexSummary,
    STATE_KEY_AMBIENT, STATE_KEY_MINIGAME, STATE_KEY_PACK_INDEX, build_ability_manifest,
    run_owod_service_loop, run_owod_service_loop_with_stop, run_owod_service_loop_with_wake,
};
pub use studio::{
    BUDDY_APP_BUNDLE_NAME, BuddyListItem, BuddyStatusBarPresentation, BuddyStudioLayout,
    BuddyStudioPalette, BuddyStudioSnapshot, BuddyStudioTab, BuddyStudioViewModel,
    DEFAULT_STUDIO_BIOME, FleetHealthSummary, GearPackItem, OwodStudioClient,
    STUDIO_POLL_TIMEOUT, StudioConnectionState, StudioControlTransport, StudioRect,
    StudioSyncOutcome, WINDOW_LEVEL_FLOATING, WINDOW_LEVEL_NORMAL, display_buddy_root,
    filter_studio_biome_packs, render_pixel_head_template_rgba,
    should_close_on_status_click, step_studio_sync, summarize_fleet_health,
};
pub use watcher::{
    AssetIndexEntry, DEBOUNCE_STAGE1_MS, DEBOUNCE_STAGE2_MS, DEBOUNCE_TOTAL_MS, FsEventSource,
    ManualFsEventSource, PackIndexSnapshot, PackValidationNotice, PackWatcher, TwoStageDebouncer,
    is_model_watch_path, is_pack_watch_path, validate_single_file_buddy_dir, verify_png_complete,
};
