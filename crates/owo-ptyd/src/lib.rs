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

pub mod db;
pub mod multibox;
pub mod pty;
pub mod ring;
pub mod service;

pub use db::{
    CachedArtifactRecord, DB_VERSIONS_FILENAME, DbError, DbVersionRecord, FolderDeleteReport,
    FolderRecord, Migration, MigrationOutcome, NewSessionRecord, PTYD_DB_FILENAME,
    PTYD_DB_SCHEMA_VERSION, PtydStore, RecoveryReport, SessionRecord, apply_migrations,
    default_ptyd_data_dir, default_ptyd_db_path, lkg_path, pre_migration_backup_path,
    ptyd_db_migrations, read_pragma_user_version, read_sqlite_header_user_version,
    recover_from_lkg, restore_pre_migration_backup,
};
pub use multibox::{
    ArtifactPullOutcome, ArtifactPuller, AuthHandoffReport, AuthRotationHook, AuthSwitchTier,
    BoxLinkSnapshot, BoxLinkTracker, CommandOutput, CommandRunner, LinkState, MultiBoxError,
    NoopAuthRotationHook, OFFLINE_FAILURE_THRESHOLD, SystemCommandRunner, TransportKind,
    WAKE_GRACE_WINDOW_MS, build_handoff_resume_prompt, build_handoff_write_prompt,
    build_ssh_session_args, build_ssm_session_args, prepare_handoff_markdown_path, sha256_bytes,
    sha256_file,
};
pub use pty::{LivePtySession, PtyError, PtyMetrics, PtySpawnConfig};
pub use ring::{
    DEFAULT_MAX_RING_BYTES, DEFAULT_MAX_RING_LINES, ScrollbackRing, redact_log_chunk,
};
pub use service::{
    CreateSessionParams, PTY_STREAM_PURPOSE_PREFIX, PtydConfig, PtydDaemon, PtydError, PtydService,
    SERVICE_ID, SessionView, build_ability_manifest,
};
