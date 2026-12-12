//! `owo-ptyd` service runtime (`service_id = "ptyd"`), Functional State Ownership dispatch,
//! and independent LaunchAgent `owod.sock` reconnect loop (`CHARTER.md` §§3, 10.2, 10.5).

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use owo_ctl::{
    AbilityManifest, ArtifactRef, BackoffConfig, ClientIdentity, Clock, CommandSpec, CtlClient,
    CtlError, DirWatcher, Envelope, ErrorCode, ErrorObject, EventSpec, FEATURE_INBAND_STREAMS,
    FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS, HelloParams, HubDrainingParams, MAX_FRAME_BYTES,
    PROTOCOL_NAME, PROTOCOL_VERSION, PeerRole, PollInterest, RESERVED_HOST_LOCAL, ReconnectMachine,
    RegisterParams, Reversibility, RiskTier, StreamFdKind, SummaryState, UptimeClock, read_frame,
    recv_stream_fd, wait_ready, write_frame,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::db::{
    DbError, FolderDeleteReport, FolderRecord, NewSessionRecord, PtydStore, SessionRecord,
    default_ptyd_data_dir,
};
use crate::multibox::{
    ArtifactPullOutcome, ArtifactPuller, AuthHandoffReport, AuthRotationHook, AuthSwitchTier,
    BoxLinkSnapshot, BoxLinkTracker, CommandRunner, LinkState, MultiBoxError, NoopAuthRotationHook,
    SystemCommandRunner, TransportKind, build_handoff_resume_prompt, build_handoff_write_prompt,
    prepare_handoff_markdown_path,
};
use crate::pty::{LivePtySession, PtyError, PtySpawnConfig};
use crate::ring::{DEFAULT_MAX_RING_BYTES, DEFAULT_MAX_RING_LINES};

/// Canonical `owod` `service_id` for `owo-ptyd` (no `_`, matches `owo-component.json`).
pub const SERVICE_ID: &str = "ptyd";

/// Default `stream.open` purpose prefix targeting a specific PTY session (`pty.<session_id>`).
pub const PTY_STREAM_PURPOSE_PREFIX: &str = "pty.";

static SESSION_ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Unified service-level error type for `owo-ptyd`.
#[derive(Debug)]
#[non_exhaustive]
pub enum PtydError {
    InvalidParams(String),
    NotFound(String),
    Db(DbError),
    Pty(PtyError),
    MultiBox(MultiBoxError),
    Ctl(CtlError),
    Io { context: String, source: io::Error },
    LockPoisoned,
}

impl PtydError {
    /// Maps this error to a canonical `owo-ctl` [`ErrorCode`].
    #[must_use]
    pub const fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidParams(_) | Self::NotFound(_) => ErrorCode::InvalidParams,
            Self::Db(err) => err.error_code(),
            Self::Pty(err) => err.error_code(),
            Self::MultiBox(err) => err.error_code(),
            Self::Ctl(err) => err.error_code(),
            Self::Io { .. } | Self::LockPoisoned => ErrorCode::InternalError,
        }
    }

    /// Converts this error into an `owo-ctl` [`ErrorObject`] for RPC replies.
    #[must_use]
    pub fn to_error_object(&self) -> ErrorObject {
        ErrorObject::new(self.error_code(), self.to_string())
    }
}

impl From<DbError> for PtydError {
    fn from(value: DbError) -> Self {
        Self::Db(value)
    }
}

impl From<PtyError> for PtydError {
    fn from(value: PtyError) -> Self {
        Self::Pty(value)
    }
}

impl From<MultiBoxError> for PtydError {
    fn from(value: MultiBoxError) -> Self {
        Self::MultiBox(value)
    }
}

impl From<CtlError> for PtydError {
    fn from(value: CtlError) -> Self {
        Self::Ctl(value)
    }
}

impl fmt::Display for PtydError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidParams(msg) => write!(f, "invalid params: {msg}"),
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::Db(err) => write!(f, "{err}"),
            Self::Pty(err) => write!(f, "{err}"),
            Self::MultiBox(err) => write!(f, "{err}"),
            Self::Ctl(err) => write!(f, "{err}"),
            Self::Io { context, source } => write!(f, "I/O error ({context}): {source}"),
            Self::LockPoisoned => write!(f, "internal synchronization lock poisoned"),
        }
    }
}

impl std::error::Error for PtydError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Db(err) => Some(err),
            Self::Pty(err) => Some(err),
            Self::MultiBox(err) => Some(err),
            Self::Ctl(err) => Some(err),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Runtime configuration for [`PtydService`].
#[derive(Clone)]
pub struct PtydConfig {
    pub db_path: PathBuf,
    pub artifact_cache_dir: PathBuf,
    pub ssh_control_dir: PathBuf,
    pub handoff_scratch_dir: PathBuf,
    pub max_ring_bytes: usize,
    pub max_ring_lines: usize,
    pub clock: Arc<dyn Clock + Send + Sync>,
    pub command_runner: Arc<dyn CommandRunner>,
    pub auth_hook: Arc<dyn AuthRotationHook>,
}

impl PtydConfig {
    /// Creates a [`PtydConfig`] rooted inside `data_dir` (ideal for tests and isolated roots).
    #[must_use]
    pub fn in_dir(data_dir: &Path) -> Self {
        Self {
            db_path: data_dir.join("ptyd.db"),
            artifact_cache_dir: data_dir.join("artifact-cache"),
            ssh_control_dir: data_dir.join("ssh-control"),
            handoff_scratch_dir: data_dir.join("handoff"),
            max_ring_bytes: DEFAULT_MAX_RING_BYTES,
            max_ring_lines: DEFAULT_MAX_RING_LINES,
            clock: Arc::new(UptimeClock::new()),
            command_runner: Arc::new(SystemCommandRunner),
            auth_hook: Arc::new(NoopAuthRotationHook),
        }
    }

    /// Resolves the canonical production configuration under `~/.owo/products/ptyd/`.
    pub fn default_production() -> Result<Self, PtydError> {
        let dir = default_ptyd_data_dir()?;
        Ok(Self::in_dir(&dir))
    }
}

/// Enriched session view combining `ptyd.db` persistence, live PTY metrics, and per-box `link_state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionView {
    pub session: SessionRecord,
    pub live: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_pid: Option<u32>,
    pub link_state: LinkState,
    pub ring_bytes: usize,
    pub ring_lines: usize,
    pub attached_viewers: usize,
}

/// Request payload for `session_create`.
#[derive(Debug, Clone, Deserialize)]
pub struct CreateSessionParams {
    #[serde(default)]
    pub session_id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub folder_id: Option<String>,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub transport: Option<TransportKind>,
    #[serde(default)]
    pub ssh_target: Option<String>,
    #[serde(default = "default_shell_program")]
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default = "default_cols")]
    pub cols: u16,
    #[serde(default = "default_rows")]
    pub rows: u16,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub auth_profile: Option<String>,
    /// When `false`, registers session metadata in `ptyd.db` without spawning a local PTY child.
    #[serde(default = "default_true")]
    pub spawn_pty: bool,
}

fn default_shell_program() -> String {
    "/bin/sh".to_owned()
}

const fn default_cols() -> u16 {
    80
}

const fn default_rows() -> u16 {
    24
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct SessionRenameParams {
    session_id: String,
    title: String,
}

#[derive(Debug, Deserialize)]
struct SessionMoveParams {
    session_id: String,
    #[serde(default)]
    folder_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SessionSendParams {
    session_id: String,
    input: String,
}

#[derive(Debug, Deserialize)]
struct SessionResizeParams {
    session_id: String,
    cols: u16,
    rows: u16,
}

#[derive(Debug, Deserialize)]
struct SessionScrollbackParams {
    session_id: String,
    #[serde(default)]
    tail_lines: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct SessionIdParams {
    session_id: String,
}

#[derive(Debug, Deserialize)]
struct FolderCreateParams {
    folder_id: String,
    name: String,
    #[serde(default)]
    sort_order: i64,
}

#[derive(Debug, Deserialize)]
struct FolderRenameParams {
    folder_id: String,
    name: String,
}

#[derive(Debug, Deserialize)]
struct FolderDeleteParams {
    folder_id: String,
}

#[derive(Debug, Deserialize)]
struct BoxRegisterParams {
    host_id: String,
    transport: TransportKind,
    #[serde(default)]
    ssh_target: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BoxProbeParams {
    host_id: String,
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    hard_offline: bool,
}

#[derive(Debug, Deserialize)]
struct ReconnectBoxParams {
    host_id: String,
}

#[derive(Debug, Deserialize)]
struct ArtifactPullParams {
    artifact: ArtifactRef,
    #[serde(default)]
    ssh_target: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AuthHandoffParams {
    provider: String,
    target_profile: String,
    #[serde(default)]
    tier: Option<AuthSwitchTier>,
}

#[derive(Debug, Deserialize)]
struct ForwardedServiceCallParams {
    service_id: String,
    action: String,
    #[serde(default)]
    arguments: Map<String, Value>,
}

/// Builds the canonical v2 [`AbilityManifest`] registered with `owod` under `service_id = "ptyd"`.
#[must_use]
pub fn build_ability_manifest() -> AbilityManifest {
    let empty_obj = Map::new();
    let cmd = |name: &str, desc: &str, risk: RiskTier, rev: Reversibility| CommandSpec {
        name: format!("{SERVICE_ID}.{name}"),
        description: desc.to_owned(),
        input_schema: empty_obj.clone(),
        output_schema: empty_obj.clone(),
        risk_tier: risk,
        requires_approval: false,
        async_job: false,
        idempotent: false,
        deprecated: false,
        since_version: Some("2.0.0".to_owned()),
        reversibility: Some(rev),
        extra: Map::new(),
    };

    AbilityManifest {
        commands: vec![
            cmd(
                "session_create",
                "Create a persistent PTY session in ptyd.db and optionally spawn a live POSIX PTY.",
                RiskTier::Write,
                Reversibility::Reversible,
            ),
            cmd(
                "session_list",
                "List all persisted PTY sessions with live metrics and per-box link_state.",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
            ),
            cmd(
                "session_rename",
                "Inline rename a session title in ptyd.db.",
                RiskTier::Write,
                Reversibility::Reversible,
            ),
            cmd(
                "session_move",
                "Move a session into a folder or ungroup it (folder_id = null).",
                RiskTier::Write,
                Reversibility::Reversible,
            ),
            cmd(
                "session_send",
                "Write UTF-8 input bytes to a live PTY session.",
                RiskTier::Write,
                Reversibility::Irreversible,
            ),
            cmd(
                "session_resize",
                "Resize a live PTY session and persist cols/rows.",
                RiskTier::Write,
                Reversibility::Reversible,
            ),
            cmd(
                "session_scrollback",
                "Read bounded scrollback buffer snapshot (4 MiB / 5,000 lines).",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
            ),
            cmd(
                "session_close",
                "Terminate a live PTY session and remove it from ptyd.db.",
                RiskTier::Write,
                Reversibility::Irreversible,
            ),
            cmd(
                "folder_create",
                "Create a session folder in ptyd.db.",
                RiskTier::Write,
                Reversibility::Reversible,
            ),
            cmd(
                "folder_list",
                "List all session folders from ptyd.db.",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
            ),
            cmd(
                "folder_rename",
                "Inline rename a folder in ptyd.db.",
                RiskTier::Write,
                Reversibility::Reversible,
            ),
            cmd(
                "folder_delete",
                "Safely delete a folder by ungrouping its sessions without destroying them.",
                RiskTier::Write,
                Reversibility::Compensatable,
            ),
            cmd(
                "box_register",
                "Register an SSH or SSM multi-box host for link_state tracking.",
                RiskTier::Write,
                Reversibility::Reversible,
            ),
            cmd(
                "box_status",
                "Return orthogonal link_state and wake-grace status for all tracked boxes.",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
            ),
            cmd(
                "box_wake",
                "Arm the 3s CLOCK_UPTIME_RAW wake grace window across remote SSH/SSM boxes.",
                RiskTier::Write,
                Reversibility::Reversible,
            ),
            cmd(
                "box_probe",
                "Record a link probe success or failure for a host box.",
                RiskTier::Write,
                Reversibility::Reversible,
            ),
            cmd(
                "reconnect",
                "Trigger non-blocking reconnect for a disconnected SSH/SSM box.",
                RiskTier::Write,
                Reversibility::Reversible,
            ),
            cmd(
                "artifact_pull",
                "Pull a remote ArtifactRef via ssh -O check ControlMaster probe and (host_id, sha256) cache.",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
            ),
            cmd(
                "auth_handoff",
                "Execute Tier 1 instant or Tier 2/3 Markdown handoff auth switch across active sessions.",
                RiskTier::Write,
                Reversibility::Compensatable,
            ),
        ],
        events: vec![
            EventSpec {
                topic: "ptyd.session.changed".to_owned(),
                description: "Emitted when a PTY session is created, renamed, moved, or closed."
                    .to_owned(),
                payload_schema: None,
                extra: Map::new(),
            },
            EventSpec {
                topic: "ptyd.folder.changed".to_owned(),
                description: "Emitted when a folder is created, renamed, or safely ungrouped."
                    .to_owned(),
                payload_schema: None,
                extra: Map::new(),
            },
            EventSpec {
                topic: "ptyd.link.changed".to_owned(),
                description: "Emitted when a remote box link_state or wake-grace state changes."
                    .to_owned(),
                payload_schema: None,
                extra: Map::new(),
            },
        ],
        surfaces: Vec::new(),
        macro_layers: Vec::new(),
        extra: Map::new(),
    }
}

/// Core stateful `owo-ptyd` service owning `ptyd.db`, live PTY child processes, multi-box
/// `link_state` tracker, `ArtifactPuller`, and Tier 2/3 auth handoff coordinator.
pub struct PtydService {
    config: PtydConfig,
    store: PtydStore,
    live_ptys: HashMap<String, LivePtySession>,
    spawn_configs: HashMap<String, PtySpawnConfig>,
    boxes: BoxLinkTracker,
    puller: ArtifactPuller,
}

impl PtydService {
    /// Opens `ptyd.db` (creating/migrating with `0600` + WAL + `fullfsync=ON`) and initializes
    /// the [`PtydService`] runtime.
    pub fn open(config: PtydConfig) -> Result<Self, PtydError> {
        let (store, _outcome) = PtydStore::open(&config.db_path)?;
        let boxes = BoxLinkTracker::new(Arc::clone(&config.clock));
        let puller = ArtifactPuller::new(
            config.artifact_cache_dir.clone(),
            config.ssh_control_dir.clone(),
            Arc::clone(&config.command_runner),
        );
        Ok(Self {
            config,
            store,
            live_ptys: HashMap::new(),
            spawn_configs: HashMap::new(),
            boxes,
            puller,
        })
    }

    /// Immutable access to the underlying [`PtydStore`].
    #[must_use]
    pub const fn store(&self) -> &PtydStore {
        &self.store
    }

    /// Mutable access to the multi-box [`BoxLinkTracker`].
    pub fn boxes_mut(&mut self) -> &mut BoxLinkTracker {
        &mut self.boxes
    }

    /// Creates a session in `ptyd.db` and optionally spawns a live POSIX PTY process.
    pub fn create_session(&mut self, params: CreateSessionParams) -> Result<SessionView, PtydError> {
        let session_id = match params.session_id {
            Some(id) if !id.trim().is_empty() => id,
            _ => {
                let seq = SESSION_ID_SEQ.fetch_add(1, Ordering::AcqRel);
                format!("pty-{}-{seq}", std::process::id())
            }
        };
        let host_id = params
            .host_id
            .unwrap_or_else(|| RESERVED_HOST_LOCAL.to_owned());
        let transport = params.transport.unwrap_or_else(|| {
            if host_id == RESERVED_HOST_LOCAL {
                TransportKind::Local
            } else {
                TransportKind::Ssh
            }
        });
        let _ = self
            .boxes
            .register_box(&host_id, transport, params.ssh_target.clone())?;

        let cmd_str = if params.args.is_empty() {
            params.program.clone()
        } else {
            format!("{} {}", params.program, params.args.join(" "))
        };

        let record = self.store.create_session(&NewSessionRecord {
            session_id: session_id.clone(),
            title: params.title,
            folder_id: params.folder_id,
            host_id: host_id.clone(),
            transport: transport.as_str().to_owned(),
            command: cmd_str,
            cwd: params.cwd.clone(),
            cols: params.cols,
            rows: params.rows,
            provider: params.provider,
            auth_profile: params.auth_profile,
        })?;

        if params.spawn_pty {
            let spawn_cfg = PtySpawnConfig {
                program: params.program,
                args: params.args,
                cwd: params.cwd.map(PathBuf::from),
                env: params.env,
                cols: record.cols,
                rows: record.rows,
                max_ring_bytes: self.config.max_ring_bytes,
                max_ring_lines: self.config.max_ring_lines,
                initial_scrollback: Vec::new(),
            };
            match LivePtySession::spawn(session_id.clone(), &spawn_cfg) {
                Ok(live) => {
                    self.live_ptys.insert(session_id.clone(), live);
                    self.spawn_configs.insert(session_id.clone(), spawn_cfg);
                }
                Err(err) => {
                    let _ = self.store.delete_session(&session_id);
                    return Err(err.into());
                }
            }
        }

        self.session_view(&session_id)
    }

    /// Returns a live [`SessionView`] for `session_id`.
    pub fn session_view(&mut self, session_id: &str) -> Result<SessionView, PtydError> {
        let record = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| PtydError::NotFound(format!("session '{session_id}' not found")))?;
        let link_state = self
            .boxes
            .get(&record.host_id)
            .map_or(LinkState::Connected, |b| b.link_state);
        if let Some(pty) = self.live_ptys.get(session_id) {
            let metrics = pty.metrics()?;
            Ok(SessionView {
                session: record,
                live: metrics.alive,
                child_pid: Some(metrics.child_pid),
                link_state,
                ring_bytes: metrics.ring_bytes,
                ring_lines: metrics.ring_lines,
                attached_viewers: metrics.attached_viewers,
            })
        } else {
            let saved_len = self
                .store
                .load_session_scrollback(session_id)?
                .map_or(0, |b| b.len());
            Ok(SessionView {
                session: record,
                live: false,
                child_pid: None,
                link_state,
                ring_bytes: saved_len,
                ring_lines: 0,
                attached_viewers: 0,
            })
        }
    }

    /// Lists all persisted sessions enriched with live PTY metrics and per-box `link_state`.
    pub fn list_sessions(&mut self) -> Result<Vec<SessionView>, PtydError> {
        let records = self.store.list_sessions()?;
        let mut out = Vec::with_capacity(records.len());
        for rec in records {
            let sid = rec.session_id.clone();
            out.push(self.session_view(&sid)?);
        }
        Ok(out)
    }

    /// Inline-renames a session in `ptyd.db`.
    pub fn rename_session(
        &mut self,
        session_id: &str,
        new_title: &str,
    ) -> Result<SessionView, PtydError> {
        let _ = self.store.rename_session(session_id, new_title)?;
        self.session_view(session_id)
    }

    /// Moves a session into a folder or ungroups it (`None`).
    pub fn move_session_to_folder(
        &mut self,
        session_id: &str,
        folder_id: Option<&str>,
    ) -> Result<SessionView, PtydError> {
        let _ = self.store.move_session_to_folder(session_id, folder_id)?;
        self.session_view(session_id)
    }

    /// Writes input bytes to a live PTY session.
    pub fn send_input(&self, session_id: &str, bytes: &[u8]) -> Result<usize, PtydError> {
        let pty = self
            .live_ptys
            .get(session_id)
            .ok_or_else(|| PtydError::NotFound(format!("live PTY '{session_id}' not found")))?;
        Ok(pty.write_input(bytes)?)
    }

    /// Resizes a live PTY session and persists updated `(cols, rows)`.
    pub fn resize_session(&self, session_id: &str, cols: u16, rows: u16) -> Result<(), PtydError> {
        if let Some(pty) = self.live_ptys.get(session_id) {
            pty.resize(cols, rows)?;
        }
        self.store.update_session_size(session_id, cols, rows)?;
        Ok(())
    }

    /// Reads the bounded scrollback snapshot (or trailing `tail_lines`) and persists a checkpoint
    /// to `ptyd.db`.
    pub fn read_scrollback(
        &self,
        session_id: &str,
        tail_lines: Option<usize>,
    ) -> Result<Vec<u8>, PtydError> {
        if let Some(pty) = self.live_ptys.get(session_id) {
            let full = pty.scrollback_snapshot()?;
            let _ = self.store.save_session_scrollback(session_id, &full);
            match tail_lines {
                Some(n) => Ok(pty.scrollback_tail(n)?),
                None => Ok(full),
            }
        } else {
            self.store
                .load_session_scrollback(session_id)?
                .ok_or_else(|| PtydError::NotFound(format!("session '{session_id}' not found")))
        }
    }

    /// Attaches a `stream.open` `socketpair` FD directly to a live PTY session (`pty.<session_id>`),
    /// replaying its bounded scrollback ring so re-attaching after `Mux` or `owod` restarts
    /// restores terminal output seamlessly.
    pub fn attach_stream_fd(
        &self,
        purpose: &str,
        stream_fd: OwnedFd,
        replay_scrollback: bool,
    ) -> Result<u64, PtydError> {
        let session_id = purpose
            .strip_prefix(PTY_STREAM_PURPOSE_PREFIX)
            .unwrap_or(purpose);
        let pty = self
            .live_ptys
            .get(session_id)
            .ok_or_else(|| PtydError::NotFound(format!("live PTY '{session_id}' not found")))?;
        Ok(pty.attach_stream(stream_fd, replay_scrollback)?)
    }

    /// Terminates a live PTY session and removes its persisted record from `ptyd.db`.
    pub fn close_session(&mut self, session_id: &str) -> Result<bool, PtydError> {
        if let Some(mut pty) = self.live_ptys.remove(session_id) {
            pty.terminate();
        }
        self.spawn_configs.remove(session_id);
        Ok(self.store.delete_session(session_id)?)
    }

    /// Creates a folder in `ptyd.db`.
    pub fn create_folder(
        &self,
        folder_id: &str,
        name: &str,
        sort_order: i64,
    ) -> Result<FolderRecord, PtydError> {
        Ok(self.store.create_folder(folder_id, name, sort_order)?)
    }

    /// Lists folders from `ptyd.db`.
    pub fn list_folders(&self) -> Result<Vec<FolderRecord>, PtydError> {
        Ok(self.store.list_folders()?)
    }

    /// Inline-renames a folder in `ptyd.db`.
    pub fn rename_folder(
        &self,
        folder_id: &str,
        new_name: &str,
    ) -> Result<FolderRecord, PtydError> {
        Ok(self.store.rename_folder(folder_id, new_name)?)
    }

    /// Safely deletes a folder by ungrouping all its sessions (`folder_id = NULL`) without
    /// terminating or deleting any PTY session.
    pub fn delete_folder_safe_ungroup(
        &mut self,
        folder_id: &str,
    ) -> Result<FolderDeleteReport, PtydError> {
        Ok(self.store.delete_folder_safe_ungroup(folder_id)?)
    }

    /// Pulls a remote (or local) [`ArtifactRef`] using `ssh -O check` ControlMaster probe
    /// and `(host_id, sha256)` cache.
    pub fn pull_artifact(
        &mut self,
        artifact: &ArtifactRef,
        ssh_target: Option<&str>,
    ) -> Result<ArtifactPullOutcome, PtydError> {
        Ok(self
            .puller
            .pull(&self.store, &mut self.boxes, artifact, ssh_target)?)
    }

    /// Executes the Tier 1 / Tier 2 / Tier 3 fleet auth switch handoff across all active sessions
    /// tagged with `provider` (`v2-master.md` §8).
    pub fn execute_auth_handoff(
        &mut self,
        provider: &str,
        target_profile: &str,
        tier_override: Option<AuthSwitchTier>,
    ) -> Result<AuthHandoffReport, PtydError> {
        let provider = provider.trim();
        let target_profile = target_profile.trim();
        if provider.is_empty() || target_profile.is_empty() {
            return Err(PtydError::InvalidParams(
                "provider and target_profile must not be empty".into(),
            ));
        }
        let tier = tier_override.unwrap_or_else(|| AuthSwitchTier::default_for_provider(provider));

        let matching: Vec<SessionRecord> = self
            .store
            .list_sessions()?
            .into_iter()
            .filter(|s| s.provider.as_deref() == Some(provider))
            .collect();
        let affected_ids: Vec<String> = matching.iter().map(|s| s.session_id.clone()).collect();

        if tier == AuthSwitchTier::Tier1Instant {
            self.config
                .auth_hook
                .rotate_auth(provider, target_profile, tier, &[])?;
            for sid in &affected_ids {
                self.store
                    .update_session_auth_profile(sid, Some(target_profile))?;
            }
            return Ok(AuthHandoffReport {
                provider: provider.to_owned(),
                target_profile: target_profile.to_owned(),
                tier,
                affected_sessions: affected_ids,
                handoff_files: Vec::new(),
                restarted_sessions: Vec::new(),
            });
        }

        // Tier 2 / Tier 3:
        // (a) Prompt each active matching session to write its handoff Markdown file.
        let mut handoff_paths: Vec<(String, PathBuf)> = Vec::with_capacity(affected_ids.len());
        for sid in &affected_ids {
            let path = prepare_handoff_markdown_path(&self.config.handoff_scratch_dir, sid)?;
            if let Some(pty) = self.live_ptys.get(sid) {
                let prompt = build_handoff_write_prompt(&path, target_profile);
                let _ = pty.write_input(prompt.as_bytes());
            }
            handoff_paths.push((sid.clone(), path));
        }

        // (b) Stop active matching sessions while preserving scrollback & folder membership.
        let mut preserved_scrollbacks: HashMap<String, Vec<u8>> = HashMap::new();
        for sid in &affected_ids {
            if let Some(mut pty) = self.live_ptys.remove(sid) {
                if let Ok(snap) = pty.scrollback_snapshot() {
                    let _ = self.store.save_session_scrollback(sid, &snap);
                    preserved_scrollbacks.insert(sid.clone(), snap);
                }
                pty.terminate();
            }
        }

        // (c) Invoke the registered auth rotation hook once (e.g., `owo-authd`).
        let path_list: Vec<PathBuf> = handoff_paths.iter().map(|(_, p)| p.clone()).collect();
        self.config
            .auth_hook
            .rotate_auth(provider, target_profile, tier, &path_list)?;

        // (d) Update profile in `ptyd.db`, respawn each session under the new profile, and
        // inject the resume prompt pointing to its handoff Markdown file.
        let mut restarted_sessions = Vec::new();
        for (sid, handoff_path) in &handoff_paths {
            self.store
                .update_session_auth_profile(sid, Some(target_profile))?;
            if let Some(base_cfg) = self.spawn_configs.get(sid).cloned() {
                let mut next_cfg = base_cfg;
                next_cfg.initial_scrollback =
                    preserved_scrollbacks.remove(sid).unwrap_or_default();
                next_cfg
                    .env
                    .retain(|(k, _)| k != "OWO_AUTH_PROFILE" && k != "OWO_HANDOFF_FILE");
                next_cfg
                    .env
                    .push(("OWO_AUTH_PROVIDER".to_owned(), provider.to_owned()));
                next_cfg
                    .env
                    .push(("OWO_AUTH_PROFILE".to_owned(), target_profile.to_owned()));
                next_cfg.env.push((
                    "OWO_HANDOFF_FILE".to_owned(),
                    handoff_path.display().to_string(),
                ));

                let live = LivePtySession::spawn(sid.clone(), &next_cfg)?;
                let resume = build_handoff_resume_prompt(handoff_path, target_profile);
                let _ = live.write_input(resume.as_bytes());
                self.live_ptys.insert(sid.clone(), live);
                self.spawn_configs.insert(sid.clone(), next_cfg);
                restarted_sessions.push(sid.clone());
            }
        }

        Ok(AuthHandoffReport {
            provider: provider.to_owned(),
            target_profile: target_profile.to_owned(),
            tier,
            affected_sessions: affected_ids,
            handoff_files: path_list
                .into_iter()
                .map(|p| p.display().to_string())
                .collect(),
            restarted_sessions,
        })
    }

    /// Dispatches a `service.call` action against this [`PtydService`].
    pub fn dispatch_action(
        &mut self,
        action: &str,
        arguments: Map<String, Value>,
    ) -> Result<Map<String, Value>, PtydError> {
        let val = Value::Object(arguments);
        match action {
            "session_create" => {
                let params: CreateSessionParams = parse_args(val, action)?;
                let view = self.create_session(params)?;
                to_map(&view)
            }
            "session_list" => {
                let sessions = self.list_sessions()?;
                to_map(&json!({ "sessions": sessions }))
            }
            "session_rename" => {
                let params: SessionRenameParams = parse_args(val, action)?;
                let view = self.rename_session(&params.session_id, &params.title)?;
                to_map(&view)
            }
            "session_move" => {
                let params: SessionMoveParams = parse_args(val, action)?;
                let view = self
                    .move_session_to_folder(&params.session_id, params.folder_id.as_deref())?;
                to_map(&view)
            }
            "session_send" => {
                let params: SessionSendParams = parse_args(val, action)?;
                let written = self.send_input(&params.session_id, params.input.as_bytes())?;
                to_map(&json!({ "session_id": params.session_id, "bytes_written": written }))
            }
            "session_resize" => {
                let params: SessionResizeParams = parse_args(val, action)?;
                self.resize_session(&params.session_id, params.cols, params.rows)?;
                to_map(&json!({ "session_id": params.session_id, "cols": params.cols, "rows": params.rows }))
            }
            "session_scrollback" => {
                let params: SessionScrollbackParams = parse_args(val, action)?;
                let bytes = self.read_scrollback(&params.session_id, params.tail_lines)?;
                let text = String::from_utf8_lossy(&bytes).into_owned();
                to_map(&json!({
                    "session_id": params.session_id,
                    "byte_len": bytes.len(),
                    "text": text
                }))
            }
            "session_close" => {
                let params: SessionIdParams = parse_args(val, action)?;
                let deleted = self.close_session(&params.session_id)?;
                to_map(&json!({ "session_id": params.session_id, "closed": deleted }))
            }
            "folder_create" => {
                let params: FolderCreateParams = parse_args(val, action)?;
                let rec = self.create_folder(&params.folder_id, &params.name, params.sort_order)?;
                to_map(&rec)
            }
            "folder_list" => {
                let folders = self.list_folders()?;
                to_map(&json!({ "folders": folders }))
            }
            "folder_rename" => {
                let params: FolderRenameParams = parse_args(val, action)?;
                let rec = self.rename_folder(&params.folder_id, &params.name)?;
                to_map(&rec)
            }
            "folder_delete" => {
                let params: FolderDeleteParams = parse_args(val, action)?;
                let report = self.delete_folder_safe_ungroup(&params.folder_id)?;
                to_map(&report)
            }
            "box_register" => {
                let params: BoxRegisterParams = parse_args(val, action)?;
                let snap =
                    self.boxes
                        .register_box(&params.host_id, params.transport, params.ssh_target)?;
                to_map(&snap)
            }
            "box_status" => {
                let boxes = self.boxes.list();
                to_map(&json!({ "boxes": boxes }))
            }
            "box_wake" => {
                let updated = self.boxes.on_system_wake();
                to_map(&json!({ "boxes": updated }))
            }
            "box_probe" => {
                let params: BoxProbeParams = parse_args(val, action)?;
                let snap = if params.ok {
                    self.boxes.record_probe_success(&params.host_id)?
                } else {
                    self.boxes.record_probe_failure(
                        &params.host_id,
                        params.error.unwrap_or_else(|| "probe failed".to_owned()),
                        params.hard_offline,
                    )?
                };
                to_map(&snap)
            }
            "reconnect" => {
                let params: ReconnectBoxParams = parse_args(val, action)?;
                let snap = self.boxes.begin_reconnect(&params.host_id)?;
                to_map(&snap)
            }
            "artifact_pull" => {
                let params: ArtifactPullParams = parse_args(val, action)?;
                let outcome = self.pull_artifact(&params.artifact, params.ssh_target.as_deref())?;
                to_map(&outcome)
            }
            "auth_handoff" => {
                let params: AuthHandoffParams = parse_args(val, action)?;
                let report = self.execute_auth_handoff(
                    &params.provider,
                    &params.target_profile,
                    params.tier,
                )?;
                to_map(&report)
            }
            other => Err(PtydError::InvalidParams(format!(
                "unknown ptyd action '{other}'"
            ))),
        }
    }

    /// Builds a compact (`< 4 KiB`) read-only `StateTable` projection summarizing active
    /// sessions, folders, and per-box `link_state` for `state.publish`.
    pub fn build_state_projection(&mut self) -> Result<Map<String, Value>, PtydError> {
        let sessions = self.list_sessions()?;
        let folders = self.store.list_folders()?;
        let links: Vec<BoxLinkSnapshot> = self.boxes.list();
        let active_live = sessions.iter().filter(|s| s.live).count();
        let summary: Vec<Value> = sessions
            .iter()
            .take(32)
            .map(|s| {
                json!({
                    "id": s.session.session_id,
                    "title": s.session.title,
                    "folder_id": s.session.folder_id,
                    "host_id": s.session.host_id,
                    "live": s.live,
                    "link_state": s.link_state,
                })
            })
            .collect();
        to_map(&json!({
            "service_id": SERVICE_ID,
            "session_count": sessions.len(),
            "live_pty_count": active_live,
            "folder_count": folders.len(),
            "sessions": summary,
            "boxes": links,
        }))
    }
}

/// Independent LaunchAgent daemon host connecting outbound-only to `owod.sock`, surviving
/// `owod` and `OwO Mux` restarts without dropping active PTYs or scrollback.
pub struct PtydDaemon {
    service: Arc<Mutex<PtydService>>,
    shutdown: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    registrations: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
}

impl PtydDaemon {
    /// Starts the background outbound `owod.sock` connection + reconnect loop owning `service`.
    pub fn start(socket_path: PathBuf, service: PtydService) -> Result<Self, PtydError> {
        let service = Arc::new(Mutex::new(service));
        let shutdown = Arc::new(AtomicBool::new(false));
        let connected = Arc::new(AtomicBool::new(false));
        let registrations = Arc::new(AtomicU64::new(0));

        let svc_clone = Arc::clone(&service);
        let stop_clone = Arc::clone(&shutdown);
        let conn_clone = Arc::clone(&connected);
        let regs_clone = Arc::clone(&registrations);

        let worker = thread::Builder::new()
            .name("owo-ptyd-host".to_owned())
            .spawn(move || {
                daemon_reconnect_loop(socket_path, svc_clone, stop_clone, conn_clone, regs_clone);
            })
            .map_err(|source| PtydError::Io {
                context: "spawn owo-ptyd daemon thread".into(),
                source,
            })?;

        Ok(Self {
            service,
            shutdown,
            connected,
            registrations,
            worker: Some(worker),
        })
    }

    /// Returns a shared handle to the underlying [`PtydService`].
    #[must_use]
    pub fn service(&self) -> Arc<Mutex<PtydService>> {
        Arc::clone(&self.service)
    }

    /// Returns `true` while connected and registered with a live `owod` hub.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    /// Total number of successful `service.register` handshakes across `owod` restarts.
    #[must_use]
    pub fn registration_count(&self) -> u64 {
        self.registrations.load(Ordering::Acquire)
    }

    /// Requests clean shutdown of the `owod` loop and terminates live PTYs on drop.
    pub fn stop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PtydDaemon {
    fn drop(&mut self) {
        self.stop();
    }
}

fn daemon_reconnect_loop(
    socket_path: PathBuf,
    service: Arc<Mutex<PtydService>>,
    shutdown: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    registrations: Arc<AtomicU64>,
) {
    let mut machine = ReconnectMachine::new(
        BackoffConfig {
            initial_ms: 50,
            max_ms: 1_000,
            jitter_pct: 20,
        },
        0x5054_5944_u64 ^ u64::from(std::process::id()),
    );

    let mut dir_watcher = socket_path
        .parent()
        .and_then(|dir| DirWatcher::new(dir).ok());

    while !shutdown.load(Ordering::Acquire) && !machine.is_security_halted() {
        machine.on_connect_start();
        let connect_res = connect_and_register(&socket_path, &service);
        match connect_res {
            Ok(mut stream) => {
                machine.on_handshake_complete();
                connected.store(true, Ordering::Release);
                registrations.fetch_add(1, Ordering::AcqRel);

                let drain_hint = serve_control_loop(&mut stream, &service, &shutdown);
                connected.store(false, Ordering::Release);
                drop(stream);

                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                if let Some(reconnect_after_ms) = drain_hint {
                    sleep_interruptible(
                        Duration::from_millis(reconnect_after_ms.clamp(10, 2_000)),
                        &shutdown,
                    );
                } else {
                    let _ = machine.on_failure();
                    wait_backoff_interruptible(&mut machine, dir_watcher.as_mut(), &shutdown);
                }
            }
            Err(err) => {
                connected.store(false, Ordering::Release);
                if machine.on_error(&err).is_none() {
                    break;
                }
                wait_backoff_interruptible(&mut machine, dir_watcher.as_mut(), &shutdown);
            }
        }
    }
    connected.store(false, Ordering::Release);
}

fn wait_backoff_interruptible(
    machine: &mut ReconnectMachine,
    watcher: Option<&mut DirWatcher>,
    shutdown: &AtomicBool,
) {
    if let Some(w) = watcher {
        // Bound poll wait so `shutdown` stays responsive within ~50ms.
        let _ = w.wait_change(Duration::from_millis(50));
        if shutdown.load(Ordering::Acquire) {
            return;
        }
    }
    sleep_interruptible(Duration::from_millis(50), shutdown);
    machine.on_dir_event();
}

fn sleep_interruptible(total: Duration, shutdown: &AtomicBool) {
    let step = Duration::from_millis(20);
    let mut rem = total;
    while !rem.is_zero() && !shutdown.load(Ordering::Acquire) {
        let slice = rem.min(step);
        thread::sleep(slice);
        rem = rem.saturating_sub(slice);
    }
}

fn connect_and_register(
    socket_path: &Path,
    service: &Arc<Mutex<PtydService>>,
) -> Result<UnixStream, CtlError> {
    let mut client = CtlClient::connect(socket_path, Duration::from_secs(2))?;
    let hello = HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: PROTOCOL_VERSION,
        spec_version: None,
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Product,
        client: ClientIdentity {
            instance_id: format!("owo-ptyd-{}", std::process::id()),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id(),
            service_id: Some(SERVICE_ID.to_owned()),
        },
        capabilities: vec!["state".to_owned(), "streams".to_owned()],
        features: vec![
            FEATURE_SCM_RIGHTS.to_owned(),
            FEATURE_INBAND_STREAMS.to_owned(),
            FEATURE_RPC_CANCEL.to_owned(),
        ],
        required_features: Vec::new(),
    };
    let _ = client.handshake(&hello)?;

    let reg = RegisterParams {
        service_id: SERVICE_ID.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        pid: std::process::id(),
        host_id: None,
        capabilities: vec!["state".to_owned(), "streams".to_owned()],
        abilities: build_ability_manifest(),
        extra: Map::new(),
    };
    let reg_map = match serde_json::to_value(&reg) {
        Ok(Value::Object(m)) => m,
        _ => {
            return Err(CtlError::InvalidFrame(
                "register params failed to serialize".into(),
            ));
        }
    };
    let _ = client.call("service.register", reg_map)?;

    // Publish initial immutable `StateTable` projection immediately upon registration / re-attach.
    if let Ok(mut guard) = service.lock() {
        if let Ok(payload) = guard.build_state_projection() {
            let mut state_params = Map::new();
            state_params.insert("service_id".into(), Value::String(SERVICE_ID.to_owned()));
            state_params.insert("key".into(), Value::String("overview".to_owned()));
            state_params.insert(
                "summary_state".into(),
                serde_json::to_value(SummaryState::Idle).unwrap_or(Value::String("idle".into())),
            );
            state_params.insert("payload".into(), Value::Object(payload));
            let _ = client.call("state.publish", state_params);
        }
    }

    let stream = client.into_inner();
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    Ok(stream)
}

/// Processes incoming `service.call`, `stream.open` (+ `SCM_RIGHTS` FD), `ping`, and
/// `hub.draining` frames from `owod` without ever touching or killing live PTYs on disconnect.
fn serve_control_loop(
    stream: &mut UnixStream,
    service: &Arc<Mutex<PtydService>>,
    shutdown: &AtomicBool,
) -> Option<u64> {
    let raw_fd = stream.as_raw_fd();
    while !shutdown.load(Ordering::Acquire) {
        match wait_ready(raw_fd, PollInterest::Readable, Duration::from_millis(50)) {
            Ok(ready) if ready.readable || ready.hangup => {}
            Ok(_) => continue,
            Err(_) => return None,
        }

        let env = match read_frame(stream, MAX_FRAME_BYTES) {
            Ok(frame) => frame,
            Err(_) => return None,
        };

        match env {
            Envelope::Ping { ts_ms } => {
                if write_frame(stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES).is_err() {
                    return None;
                }
            }
            Envelope::Notify { method, params, .. } if method == "hub.draining" => {
                let parsed: Result<HubDrainingParams, _> =
                    serde_json::from_value(Value::Object(params));
                return Some(parsed.map_or(100, |p| p.reconnect_after_ms));
            }
            Envelope::Notify { method, params, .. } if method == "stream.open" => {
                let expected_stream_id = params
                    .get("stream_id")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok());
                let purpose = params
                    .get("purpose")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let fd_kind_str = params
                    .get("fd_kind")
                    .and_then(Value::as_str)
                    .unwrap_or("socket");

                if fd_kind_str != "socket" {
                    continue;
                }
                let mut tag = [0u8; 4];
                let Ok((n, fd)) = recv_stream_fd(raw_fd, &mut tag, StreamFdKind::Socket) else {
                    return None;
                };
                if n != 4 {
                    continue;
                }
                if let Some(exp_id) = expected_stream_id {
                    if u32::from_be_bytes(tag) != exp_id {
                        continue;
                    }
                }
                if let Ok(guard) = service.lock() {
                    let _ = guard.attach_stream_fd(&purpose, fd, true);
                }
            }
            Envelope::Req { id, method, params } if method == "service.call" => {
                let reply = handle_service_call(id, params, service);
                if write_frame(stream, &reply, MAX_FRAME_BYTES).is_err() {
                    return None;
                }
                // Best-effort refresh of read-only `StateTable` projection after mutating actions.
                publish_state_notify(stream, service);
            }
            Envelope::Req { id, method, .. } => {
                let err = Envelope::ResErr {
                    id,
                    error: ErrorObject::new(
                        ErrorCode::MethodNotFound,
                        format!("owo-ptyd does not handle control method '{method}'"),
                    ),
                };
                if write_frame(stream, &err, MAX_FRAME_BYTES).is_err() {
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

fn handle_service_call(
    req_id: u64,
    params: Map<String, Value>,
    service: &Arc<Mutex<PtydService>>,
) -> Envelope {
    let parsed: Result<ForwardedServiceCallParams, _> =
        serde_json::from_value(Value::Object(params));
    let call = match parsed {
        Ok(c) => c,
        Err(err) => {
            return Envelope::ResErr {
                id: req_id,
                error: ErrorObject::new(
                    ErrorCode::InvalidParams,
                    format!("invalid service.call params: {err}"),
                ),
            };
        }
    };
    if call.service_id != SERVICE_ID {
        return Envelope::ResErr {
            id: req_id,
            error: ErrorObject::new(
                ErrorCode::MethodNotFound,
                format!("unexpected service_id '{}' routed to '{SERVICE_ID}'", call.service_id),
            ),
        };
    }

    let outcome = match service.lock() {
        Ok(mut guard) => guard.dispatch_action(&call.action, call.arguments),
        Err(_) => Err(PtydError::LockPoisoned),
    };
    match outcome {
        Ok(result) => Envelope::ResOk { id: req_id, result },
        Err(err) => Envelope::ResErr {
            id: req_id,
            error: err.to_error_object(),
        },
    }
}

fn publish_state_notify(stream: &mut UnixStream, service: &Arc<Mutex<PtydService>>) {
    let payload = match service.lock() {
        Ok(mut guard) => match guard.build_state_projection() {
            Ok(p) => p,
            Err(_) => return,
        },
        Err(_) => return,
    };
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String(SERVICE_ID.to_owned()));
    params.insert("key".into(), Value::String("overview".to_owned()));
    params.insert("payload".into(), Value::Object(payload));
    let _ = write_frame(
        stream,
        &Envelope::Notify {
            method: "state.publish".to_owned(),
            seq: None,
            ts_ms: None,
            params,
        },
        MAX_FRAME_BYTES,
    );
}

fn parse_args<T: for<'de> Deserialize<'de>>(value: Value, action: &str) -> Result<T, PtydError> {
    serde_json::from_value(value)
        .map_err(|err| PtydError::InvalidParams(format!("invalid {action} arguments: {err}")))
}

fn to_map<T: Serialize>(value: &T) -> Result<Map<String, Value>, PtydError> {
    match serde_json::to_value(value) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(PtydError::InvalidParams(
            "action response did not serialize to JSON object".into(),
        )),
        Err(err) => Err(PtydError::InvalidParams(format!(
            "failed to serialize action response: {err}"
        ))),
    }
}
