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

use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Canonical macOS bundle identifier for the signed `OwO Pty.app` helper bundle.
pub const PTY_HELPER_BUNDLE_ID: &str = "dev.owo.ptyd";

/// Maximum `Info.plist` size read when inspecting bundle TCC attribution (`64 KiB`).
const MAX_INFO_PLIST_BYTES: u64 = 64 * 1024;

/// How macOS `tccd` attributes TCC grants for this `owo-ptyd` process and its PTY children.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TccAttributionMode {
    /// Running inside a `.app` bundle with a bound `Contents/Info.plist` (`CFBundleIdentifier`).
    Bundle,
    /// Running as a bare Mach-O executable (`Info.plist=not bound`, path-keyed by `tccd`).
    BareExecutable,
}

/// Pure diagnostic summary describing `owo-ptyd`'s macOS bundle & TCC attribution state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtydTccAttribution {
    pub mode: TccAttributionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_path: Option<String>,
    pub stable_path: bool,
}

/// Inspects `exe_path` to determine whether `owo-ptyd` is executing inside a non-versioned `.app`
/// bundle with a bound `Contents/Info.plist` (e.g. `/Applications/OwO Mux.app/Contents/Helpers/OwO Pty.app`).
///
/// Fails closed on relative paths, `..` traversal, or symlinked `Contents` / `Info.plist`.
#[must_use]
pub fn detect_tcc_attribution(exe_path: &Path) -> PtydTccAttribution {
    if !exe_path.is_absolute()
        || exe_path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return PtydTccAttribution {
            mode: TccAttributionMode::BareExecutable,
            bundle_id: None,
            bundle_path: None,
            stable_path: false,
        };
    }

    let Some(bundle_root) = app_bundle_root_for_executable(exe_path) else {
        return PtydTccAttribution {
            mode: TccAttributionMode::BareExecutable,
            bundle_id: None,
            bundle_path: None,
            stable_path: false,
        };
    };

    if !verify_bundle_exec_not_symlink(exe_path) {
        return PtydTccAttribution {
            mode: TccAttributionMode::BareExecutable,
            bundle_id: None,
            bundle_path: None,
            stable_path: false,
        };
    }

    let Some(bundle_id) = read_bundle_identifier_nofollow(&bundle_root) else {
        return PtydTccAttribution {
            mode: TccAttributionMode::BareExecutable,
            bundle_id: None,
            bundle_path: None,
            stable_path: false,
        };
    };

    let stable_path = !is_versioned_release_path(&bundle_root);
    PtydTccAttribution {
        mode: TccAttributionMode::Bundle,
        bundle_id: Some(bundle_id),
        bundle_path: Some(bundle_root.to_string_lossy().into_owned()),
        stable_path,
    }
}

fn app_bundle_root_for_executable(exe_path: &Path) -> Option<PathBuf> {
    let macos_dir = exe_path.parent()?;
    if macos_dir.file_name().and_then(|n| n.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|n| n.to_str()) != Some("Contents") {
        return None;
    }
    let bundle_root = contents_dir.parent()?;
    let bundle_name = bundle_root.file_name().and_then(|n| n.to_str())?;
    if !bundle_name.ends_with(".app") || bundle_name == ".app" {
        return None;
    }
    Some(bundle_root.to_path_buf())
}

fn is_versioned_release_path(path: &Path) -> bool {
    path.components().any(|c| {
        matches!(c, Component::Normal(seg) if seg.to_str() == Some("releases"))
    })
}

fn verify_bundle_exec_not_symlink(exe_path: &Path) -> bool {
    let Some(macos_dir) = exe_path.parent() else {
        return false;
    };
    let Ok(macos_meta) = fs::symlink_metadata(macos_dir) else {
        return false;
    };
    if macos_meta.file_type().is_symlink() || !macos_meta.is_dir() {
        return false;
    }
    let Ok(exe_meta) = fs::symlink_metadata(exe_path) else {
        return false;
    };
    !exe_meta.file_type().is_symlink() && exe_meta.is_file()
}

fn read_bundle_identifier_nofollow(bundle_root: &Path) -> Option<String> {
    let bundle_meta = fs::symlink_metadata(bundle_root).ok()?;
    if bundle_meta.file_type().is_symlink() || !bundle_meta.is_dir() {
        return None;
    }
    let contents_dir = bundle_root.join("Contents");
    let contents_meta = fs::symlink_metadata(&contents_dir).ok()?;
    if contents_meta.file_type().is_symlink() || !contents_meta.is_dir() {
        return None;
    }
    let plist_path = contents_dir.join("Info.plist");
    let plist_meta = fs::symlink_metadata(&plist_path).ok()?;
    if plist_meta.file_type().is_symlink() || !plist_meta.is_file() {
        return None;
    }
    let mut opts = OpenOptions::new();
    opts.read(true).custom_flags(libc::O_NOFOLLOW);
    let file = opts.open(&plist_path).ok()?;
    let mut raw = String::new();
    file.take(MAX_INFO_PLIST_BYTES)
        .read_to_string(&mut raw)
        .ok()?;
    let key_tag = "<key>CFBundleIdentifier</key>";
    let after_key = raw.split_once(key_tag)?.1.trim_start();
    let after_open = after_key.strip_prefix("<string>")?;
    let id = after_open.split_once("</string>")?.0.trim();
    if id.is_empty()
        || id.len() > 128
        || !id.contains('.')
        || id.contains("..")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return None;
    }
    Some(id.to_owned())
}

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
    restore_pre_migration_backup, write_lkg_checkpoint, AuthBinding, CachedArtifactRecord, DbError,
    DbVersionRecord, FolderDeleteReport, FolderRecord, Migration, MigrationOutcome,
    NewSessionRecord, PtydStore, RecoveryReport, SessionRecord, DB_VERSIONS_FILENAME,
    PTYD_DB_FILENAME, PTYD_DB_SCHEMA_VERSION,
};
pub use multibox::{
    build_handoff_resume_prompt, build_handoff_write_prompt, build_ssh_control_check_args,
    build_ssh_control_exit_args, build_ssh_session_args, build_ssm_session_args,
    prepare_handoff_markdown_path, provider_profile_env_vars, sha256_bytes, validate_auth_label,
    validate_control_path_str, validate_ssh_target, ArtifactPullOutcome, ArtifactPuller,
    AuthHandoffReport, AuthRefResolver, AuthRotationHook, AuthSwitchTier, BoxLinkSnapshot,
    BoxLinkTracker, CommandOutput, CommandRunner, FilePushOutcome, LinkState, MultiBoxError,
    NoopAuthRotationHook, ResolvedAuthRef, SystemCommandRunner, TransportKind,
    UnconfiguredAuthRefResolver, MAX_ARTIFACT_PULL_BYTES, MAX_SSH_CONTROL_PATH_BYTES,
    OFFLINE_FAILURE_THRESHOLD, WAKE_GRACE_WINDOW_MS,
};
pub use pty::{
    LivePtySession, PtyError, PtyLogChunk, PtyLogDirection, PtyMetrics, PtySpawnConfig,
    PtyTelemetryEvent, PtyTelemetryUpdate, DEFAULT_PTY_LOG_QUEUE_CAPACITY,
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
