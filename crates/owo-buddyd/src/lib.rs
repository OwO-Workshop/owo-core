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
    parse_and_validate_ask_json, pick_sanitized_quip, resolve_available_biomes,
    validate_voice_prompt, validate_workspace_action, BrainEvent, BrainKind, BuddyAskContext,
    BuddyAskResult, BuddyBrain, BuddyReaction, ObservedReaction, WorkspaceAction, BUDDY_SERVICE_ID,
    MAX_VOICE_PROMPT_CHARS,
};
pub use care::{
    happiness_for_hearts, hearts_from_happiness, CareAction, CareDelta, TamagotchiStats,
    DECAY_INTERVAL_MS, ENERGY_MAX, ENERGY_MIN, HAPPINESS_MAX, HAPPINESS_MIN, HEARTS_MAX,
    NAP_RECHARGE_INTERVAL_MS,
};
pub use db::{
    buddy_db_migrations, pre_migration_backup_path, read_sqlite_header_user_version,
    recover_from_lkg, resolve_default_buddy_root, restore_pre_migration_backup, BuddyDb,
    BuddyMigration, BuddyMigrationOutcome, BuddyProfileRow, DbVersionRecord, LedgerEntry,
    NewLedgerEntry, BUDDY_DB_FILENAME, BUDDY_DB_SCHEMA_VERSION, DB_VERSIONS_FILENAME,
};
pub use error::BuddyError;
pub use hash::{blake3_hash, blake3_hex, rgb8_to_rgb565};
pub use hw_push::{
    compute_hw_asset_blake3, HwDisplayPusher, HwIntent, HwPushStatus, HwReply,
    DEFAULT_HW_LEASE_TTL_MS, HW_LEASE_RENEW_AFTER_MS, HW_SERVICE_ID, HW_TIER_AMBIENT,
    HW_TIER_INTERACTIVE,
};
pub use llm_worker::{
    build_ambient_prompt, build_ask_prompt, detect_low_battery, discover_model_in_dir,
    evaluate_power_source_low_battery, parse_pmset_low_battery, redact_sensitive_text,
    sanitize_ambient_summary, sanitize_quip, sanitize_reply, sanitize_untrusted_text,
    AmbientLlmRequest, AmbientLlmResult, AskLlmRequest, AskLlmResponse, CandleQwenBackend,
    DiscoveredModel, InferenceDevice, LlmBackend, LlmStatusSnapshot, LlmWorker,
    MemoryPressureLevel, AMBIENT_COOLDOWN_MS, AMBIENT_MAX_TOKENS, ASK_MAX_TOKENS,
    DEFAULT_AMBIENT_TIMEOUT_MS, DEFAULT_ASK_TIMEOUT_MS, DEFAULT_MAX_MODEL_BYTES, GGUF_MAGIC,
    IDLE_UNLOAD_REASON, LAZY_UNLOADED_REASON, LOW_BATTERY_THRESHOLD_PCT, MAX_AMBIENT_SUMMARY_CHARS,
    MAX_QUIP_CHARS, MAX_REPLY_CHARS, MAX_TOKENIZER_BYTES, MEMORY_PRESSURE_UNLOAD_REASON,
    MODELS_SUBDIR, UNTRUSTED_CLOSE_TAG, UNTRUSTED_OPEN_TAG, WORKER_QUEUE_CAPACITY,
};
pub use minigame::{
    create_minigame, CrabbyJump, MiniGame, MiniGameFrame, MiniGameInput, MiniGameObstacle,
    MiniGameStepOutcome, CRABBY_JUMP_ID,
};
pub use props::{parse_prop_trigger_event, PropFsm, PropStateSnapshot, PropTransition};
pub use service::{
    build_ability_manifest, run_owod_service_loop, run_owod_service_loop_with_stop,
    run_owod_service_loop_with_wake, AmbientBuddyState, BuddyActionOutcome, BuddyEffects,
    BuddyService, BuddyServiceConfig, BuddyStatusResult, DaemonExitReason, MiniGameStateProjection,
    PackIndexSummary, PublishedBiomePalette, CONFIG_KEY_QUIP_MIN_DWELL_MS,
    DEFAULT_QUIP_MIN_DWELL_MS, EVENT_TOPIC_AUDIO_CMD, EVENT_TOPIC_PACK_UPDATED, FALLBACK_BUDDY_ID,
    MAX_SHM_STREAMS, STATE_KEY_AMBIENT, STATE_KEY_MINIGAME, STATE_KEY_PACK_INDEX,
};
pub use studio::{
    build_config_set_batch_params, display_buddy_root, minimal_focus_config_entries,
    project_studio_snapshot, render_pixel_head_template_rgba, render_studio_heart_rgba,
    render_studio_heart_rgba_for_palette, should_close_on_status_click, summarize_fleet_health,
    BuddyListItem, BuddyStatusBarPresentation, BuddyStudioLayout, BuddyStudioPalette,
    BuddyStudioSnapshot, BuddyStudioTab, BuddyStudioViewModel, EnsureEmbeddedServiceFn,
    FleetHealthSummary, GearPackItem, SavedStudioConfig, SessionWakeCallback, StudioCommand,
    StudioConnectionState, StudioControlSession, StudioRect, StudioSessionConfig,
    StudioSessionUpdate, StudioSyncOutcome, BUDDY_APP_BUNDLE_NAME, DEFAULT_STUDIO_BIOME,
    MAX_STUDIO_COMMAND_QUEUE, STUDIO_POLL_TIMEOUT, STUDIO_RECONNECT_BACKOFF, STUDIO_RPC_TIMEOUT,
    WINDOW_LEVEL_FLOATING, WINDOW_LEVEL_NORMAL,
};
pub use watcher::{
    is_model_watch_path, is_pack_watch_path, validate_single_file_buddy_dir, verify_png_complete,
    AssetIndexEntry, FsEventSource, ManualFsEventSource, PackIndexSnapshot, PackValidationNotice,
    PackWatcher, TwoStageDebouncer, DEBOUNCE_STAGE1_MS, DEBOUNCE_STAGE2_MS, DEBOUNCE_TOTAL_MS,
};
