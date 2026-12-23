//! Option A independent headless PTY host daemon (`owo-ptyd`, `service_id = "ptyd"`):
//! - Survives `owod` and `OwO Mux` restarts without dropping active POSIX PTYs.
//! - Hardened `~/.owo/products/ptyd/ptyd.db` (`0600`, `WAL`, `fullfsync=ON`, pre-migration
//!   `VACUUM INTO .pre-v<N>.bak`, `db-versions.json`, folders, inline rename, safe-ungroup
//!   folder deletion).
//! - Per-session bounded `4 MiB` / `5,000`-line scrollback ring & `stream.open` VT100
//!   `socketpair` handoff via `owod`.
//! - Multi-box SSH/SSM `link_state` with `3s` `CLOCK_UPTIME_RAW` wake grace, `ArtifactRef`
//!   remote pull (`ssh -O check` ControlMaster probe + `(host_id, sha256)` cache), and
//!   Tier 1/2/3 auth handoff hooks.

pub mod agent_profile;
mod agents;
pub mod artifacts;
mod helper;
pub mod db;
pub mod multibox;
pub mod pty;
pub mod ring;
mod presets;
pub mod service;

pub use agent_profile::{
    builtin_agent_profiles, canonical_profile_id, compute_pace_delta_pct, detect_agent_profile,
    detect_busy_state_for_profile, format_reset_countdown, model_context_window_tokens,
    parse_agy_usage_json, parse_ctx_pct_for_profile, parse_osc_agent_payload,
    parse_osc_agent_signal, parse_screen_quota_for_profile, probe_foreground_process_name,
    probe_local_ctx_for_profile, profile_by_id, split_command_line, strip_ansi_text,
    AgentActivitySignal, AgentCapabilities, AgentCtxReading, AgentProfile, AgyProfile,
    AiderProfile, ArtifactStorageKind, ClaudeProfile, CodexProfile, GeminiProfile,
    GenericShellProfile, GrokProfile, KimiProfile, LocalSessionProbe, OpenCodeProfile,
    ProviderQuotaReading,
};

pub use db::{
    apply_migrations, default_ptyd_data_dir, default_ssh_control_dir,
    default_ssh_control_dir_path, lkg_path, pre_migration_backup_path, ptyd_db_migrations,
    read_pragma_user_version, read_sqlite_header_user_version, recover_from_lkg,
    restore_pre_migration_backup, validate_auth_bindings, write_lkg_checkpoint, AuthBinding,
    CachedArtifactRecord, DbError, DbVersionRecord, FolderDeleteReport, FolderRecord, Migration,
    MigrationOutcome, NewSessionRecord, PtydStore, RecoveryReport, SessionRecord,
    DB_VERSIONS_FILENAME, MAX_AUTH_BINDINGS, PTYD_DB_FILENAME, PTYD_DB_SCHEMA_VERSION,
};
pub use multibox::{
    build_handoff_resume_prompt, build_handoff_write_prompt, build_ssh_control_check_args,
    build_ssh_control_exit_args, build_ssh_session_args, build_ssm_session_args,
    prepare_handoff_markdown_path, provider_profile_env_vars, sha256_bytes, validate_auth_label,
    validate_control_path_str, validate_injected_env_var_name, validate_ssh_target,
    ArtifactPullOutcome, ArtifactPuller, AuthHandoffReport, AuthRefResolver, AuthRotationHook,
    AuthSwitchTier, BoxLinkSnapshot, BoxLinkTracker, CommandOutput, CommandRunner, FilePushOutcome,
    LinkState, MultiBoxError, NoopAuthRotationHook, ResolvedAuthRef, SystemCommandRunner,
    TransportKind, UnconfiguredAuthRefResolver, MAX_ARTIFACT_PULL_BYTES,
    MAX_SSH_CONTROL_PATH_BYTES, OFFLINE_FAILURE_THRESHOLD, WAKE_GRACE_WINDOW_MS,
};
pub use pty::{
    EphemeralSecretEnv, LivePtySession, PtyError, PtyLogChunk, PtyLogDirection, PtyMetrics,
    PtySpawnConfig, PtyTelemetryEvent, PtyTelemetryUpdate, DEFAULT_PTY_LOG_QUEUE_CAPACITY,
    MAX_PTY_LOG_CHUNK_BYTES,
};
pub use ring::{
    count_logical_lines, redact_log_chunk, tail_lines_slice, ScrollbackRing,
    DEFAULT_MAX_RING_BYTES, DEFAULT_MAX_RING_LINES,
};
pub use service::{
    build_ability_manifest, parse_workspace_uri, CreateSessionParams, MapWorkspaceResolver,
    OwodAuthRefResolver, OwodAuthRotationHook, OwodWorkspaceResolver, PatchField, PtydConfig,
    PtydDaemon, PtydError, PtydService, SessionTelemetryOutcome, SessionTelemetryPatch,
    SessionView, UnconfiguredWorkspaceResolver, WorkspaceResolver, WorkspaceUri,
    MAX_RPC_SCROLLBACK_BYTES, PTY_STREAM_PURPOSE_PREFIX, SERVICE_ID, STATE_KEY_OVERVIEW,
    STATE_KEY_TELEMETRY, STATE_KEY_USAGE, TELEMETRY_PUBLISH_COALESCE,
};
