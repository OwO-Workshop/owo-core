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
use std::time::{Duration, Instant};

use owo_ctl::{
    AbilityManifest, ArtifactRef, BackoffConfig, ClientIdentity, Clock, CommandSpec, CtlClient,
    CtlError, DirWatcher, Envelope, ErrorCode, ErrorObject, EventSpec, FEATURE_SCM_RIGHTS,
    HelloParams, HubDrainingParams, MAX_FRAME_BYTES, MAX_STATE_PAYLOAD_BYTES, PROTOCOL_NAME,
    PROTOCOL_VERSION, PeerRole, PollInterest, RESERVED_HOST_LOCAL, ReconnectMachine,
    ReconnectState, RegisterParams, Reversibility, RiskTier, StreamFdKind, SummaryState,
    UptimeClock, read_frame, recv_stream_fd, wait_ready, write_frame,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::db::{
    DbError, FolderDeleteReport, FolderRecord, NewSessionRecord, PtydStore, SessionRecord,
    default_ptyd_data_dir, ensure_hardened_dir,
};
use crate::multibox::{
    ArtifactPullOutcome, ArtifactPuller, AuthHandoffReport, AuthRotationHook, AuthSwitchTier,
    BoxLinkSnapshot, BoxLinkTracker, CommandRunner, LinkState, MultiBoxError, NoopAuthRotationHook,
    SystemCommandRunner, TransportKind, build_handoff_resume_prompt, build_handoff_write_prompt,
    build_ssh_control_check_args, build_ssh_session_args, build_ssm_session_args,
    prepare_handoff_markdown_path, validate_auth_label,
};
use crate::pty::{LivePtySession, PtyError, PtySpawnConfig};
use crate::ring::{
    DEFAULT_MAX_RING_BYTES, DEFAULT_MAX_RING_LINES, count_logical_lines, tail_lines_slice,
};

/// Canonical `owod` `service_id` for `owo-ptyd` (no `_`, matches `owo-component.json`).
pub const SERVICE_ID: &str = "ptyd";

/// Default `stream.open` purpose prefix targeting a specific PTY session (`pty.<session_id>`).
pub const PTY_STREAM_PURPOSE_PREFIX: &str = "pty.";

/// Maximum UTF-8 byte budget returned inline over JSON `session_scrollback` RPC so replies
/// stay safely inside `owo_ctl::MAX_FRAME_BYTES` (`256 KiB`). Callers needing full `4 MiB`
/// replay open a direct VT100 `socketpair` via `stream.open`.
pub const MAX_RPC_SCROLLBACK_BYTES: usize = 192 * 1024;

/// Default bounded grace wait after injecting a Tier 2/3 handoff write prompt before stopping.
const DEFAULT_HANDOFF_GRACE_MS: u64 = 100;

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
    pub fn error_code(&self) -> ErrorCode {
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
    pub handoff_grace_ms: u64,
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
            handoff_grace_ms: DEFAULT_HANDOFF_GRACE_MS,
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

fn schema_obj(val: Value) -> Map<String, Value> {
    match val {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

/// Builds the canonical v2 [`AbilityManifest`] registered with `owod` under `service_id = "ptyd"`,
/// with compact JSON Schema input/output definitions for full Pillar 5 CLI + MCP parity.
// shortcut: keep register frame < 8 KiB Darwin AF_UNIX sendspace until `owo-ctl::accept_verified` clears inherited `O_NONBLOCK` on accepted sockets.
#[must_use]
pub fn build_ability_manifest() -> AbilityManifest {
    let schema = |req: &[&str], props: &[(&str, &str)]| -> Map<String, Value> {
        let mut prop_map = Map::new();
        for &(k, ty) in props {
            prop_map.insert(k.to_owned(), json!({ "type": ty }));
        }
        let mut root = Map::new();
        root.insert("type".into(), Value::String("object".into()));
        root.insert("properties".into(), Value::Object(prop_map));
        if !req.is_empty() {
            root.insert(
                "required".into(),
                Value::Array(req.iter().map(|s| Value::String((*s).to_owned())).collect()),
            );
        }
        root
    };
    let out_obj = schema_obj(json!({ "type": "object" }));

    let cmd = |name: &str,
               desc: &str,
               risk: RiskTier,
               rev: Reversibility,
               idempotent: bool,
               in_schema: Map<String, Value>| CommandSpec {
        name: format!("{SERVICE_ID}.{name}"),
        description: desc.to_owned(),
        input_schema: in_schema,
        output_schema: out_obj.clone(),
        risk_tier: risk,
        requires_approval: false,
        async_job: false,
        idempotent,
        deprecated: false,
        since_version: None,
        reversibility: Some(rev),
        extra: Map::new(),
    };

    AbilityManifest {
        commands: vec![
            cmd(
                "session_create",
                "Create a persistent PTY session and optionally spawn a live PTY.",
                RiskTier::Write,
                Reversibility::Reversible,
                false,
                schema(
                    &["title"],
                    &[
                        ("session_id", "string"),
                        ("title", "string"),
                        ("folder_id", "string"),
                        ("host_id", "string"),
                        ("transport", "string"),
                        ("program", "string"),
                        ("cols", "integer"),
                        ("rows", "integer"),
                        ("provider", "string"),
                        ("auth_profile", "string"),
                    ],
                ),
            ),
            cmd(
                "session_list",
                "List persisted PTY sessions with live metrics and link_state.",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
                true,
                schema(&[], &[]),
            ),
            cmd(
                "session_rename",
                "Inline rename a session title.",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(&["session_id", "title"], &[("session_id", "string"), ("title", "string")]),
            ),
            cmd(
                "session_move",
                "Move a session into a folder or ungroup it.",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(&["session_id"], &[("session_id", "string"), ("folder_id", "string")]),
            ),
            cmd(
                "session_send",
                "Write UTF-8 input bytes to a live PTY session.",
                RiskTier::Write,
                Reversibility::Irreversible,
                false,
                schema(&["session_id", "input"], &[("session_id", "string"), ("input", "string")]),
            ),
            cmd(
                "session_resize",
                "Resize a live PTY session and persist cols/rows.",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(
                    &["session_id", "cols", "rows"],
                    &[("session_id", "string"), ("cols", "integer"), ("rows", "integer")],
                ),
            ),
            cmd(
                "session_scrollback",
                "Read bounded scrollback tail (<= 192 KiB inline; use stream.open for full 4 MiB).",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
                true,
                schema(&["session_id"], &[("session_id", "string"), ("tail_lines", "integer")]),
            ),
            cmd(
                "session_close",
                "Terminate a live PTY session and delete it from ptyd.db.",
                RiskTier::Write,
                Reversibility::Irreversible,
                false,
                schema(&["session_id"], &[("session_id", "string")]),
            ),
            cmd(
                "folder_create",
                "Create a session folder.",
                RiskTier::Write,
                Reversibility::Reversible,
                false,
                schema(
                    &["folder_id", "name"],
                    &[("folder_id", "string"), ("name", "string"), ("sort_order", "integer")],
                ),
            ),
            cmd(
                "folder_list",
                "List session folders.",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
                true,
                schema(&[], &[]),
            ),
            cmd(
                "folder_rename",
                "Inline rename a folder.",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(&["folder_id", "name"], &[("folder_id", "string"), ("name", "string")]),
            ),
            cmd(
                "folder_delete",
                "Delete a folder safely by ungrouping its sessions.",
                RiskTier::Write,
                Reversibility::Compensatable,
                false,
                schema(&["folder_id"], &[("folder_id", "string")]),
            ),
            cmd(
                "box_register",
                "Register an SSH or SSM multi-box host.",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(
                    &["host_id", "transport"],
                    &[("host_id", "string"), ("transport", "string"), ("ssh_target", "string")],
                ),
            ),
            cmd(
                "box_status",
                "Return per-box link_state and wake-grace status.",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
                true,
                schema(&[], &[]),
            ),
            cmd(
                "box_wake",
                "Arm the 3s CLOCK_UPTIME_RAW wake grace window.",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(&[], &[]),
            ),
            cmd(
                "box_probe",
                "Record a link probe result for a host box.",
                RiskTier::Write,
                Reversibility::Reversible,
                false,
                schema(
                    &["host_id", "ok"],
                    &[("host_id", "string"), ("ok", "boolean"), ("error", "string")],
                ),
            ),
            cmd(
                "reconnect",
                "Probe and reconnect a disconnected SSH/SSM box.",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(&["host_id"], &[("host_id", "string")]),
            ),
            cmd(
                "artifact_pull",
                "Pull a remote ArtifactRef via ssh -O check and (host_id, sha256) cache.",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
                true,
                schema(&["artifact"], &[("artifact", "object"), ("ssh_target", "string")]),
            ),
            cmd(
                "auth_handoff",
                "Execute Tier 1 instant or Tier 2/3 Markdown auth handoff.",
                RiskTier::Write,
                Reversibility::Compensatable,
                false,
                schema(
                    &["provider", "target_profile"],
                    &[("provider", "string"), ("target_profile", "string"), ("tier", "string")],
                ),
            ),
        ],
        events: vec![
            EventSpec {
                topic: "ptyd.session.changed".to_owned(),
                description: "Emitted when a PTY session changes.".to_owned(),
                payload_schema: None,
                extra: Map::new(),
            },
            EventSpec {
                topic: "ptyd.folder.changed".to_owned(),
                description: "Emitted when a folder changes.".to_owned(),
                payload_schema: None,
                extra: Map::new(),
            },
            EventSpec {
                topic: "ptyd.link.changed".to_owned(),
                description: "Emitted when a remote box link_state changes.".to_owned(),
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
    /// Opens `ptyd.db` (creating/migrating with `0600` + WAL + `fullfsync=ON`), reconciles
    /// stale `'running'` rows from any prior process exit to `'detached'`, and seeds
    /// [`BoxLinkTracker`] with persisted remote hosts.
    pub fn open(config: PtydConfig) -> Result<Self, PtydError> {
        let (store, _outcome) = PtydStore::open(&config.db_path)?;
        let _ = store.reconcile_stale_running_sessions()?;

        let mut boxes = BoxLinkTracker::new(Arc::clone(&config.clock));
        for rec in store.list_sessions()? {
            if rec.host_id != RESERVED_HOST_LOCAL {
                let transport = match rec.transport.as_str() {
                    "ssm" => TransportKind::Ssm,
                    _ => TransportKind::Ssh,
                };
                let _ = boxes.register_box(&rec.host_id, transport, None);
            }
        }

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

    /// Creates a session in `ptyd.db` and optionally spawns a live POSIX PTY process
    /// (building hardened `ssh` or `aws ssm start-session` argv automatically for remote transports).
    pub fn create_session(&mut self, params: CreateSessionParams) -> Result<SessionView, PtydError> {
        let raw_session_id = match params.session_id {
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

        // Wire hardened SSH / SSM argv when remote transport uses the default shell placeholder.
        let (program, args) = if transport == TransportKind::Ssh
            && params.program == "/bin/sh"
            && params.args.is_empty()
        {
            let target = params
                .ssh_target
                .clone()
                .unwrap_or_else(|| host_id.clone());
            let control_dir = ensure_hardened_dir(&self.config.ssh_control_dir)?;
            let ssh_args = build_ssh_session_args(&target, &control_dir.join("%C"), None)?;
            ("ssh".to_owned(), ssh_args)
        } else if transport == TransportKind::Ssm
            && params.program == "/bin/sh"
            && params.args.is_empty()
        {
            let target = params
                .ssh_target
                .clone()
                .unwrap_or_else(|| host_id.clone());
            let ssm_args = build_ssm_session_args(&target)?;
            ("aws".to_owned(), ssm_args)
        } else {
            (params.program, params.args)
        };

        let cmd_str = if args.is_empty() {
            program.clone()
        } else {
            format!("{program} {}", args.join(" "))
        };

        let record = self.store.create_session(&NewSessionRecord {
            session_id: raw_session_id,
            title: params.title,
            folder_id: params.folder_id,
            host_id,
            transport: transport.as_str().to_owned(),
            command: cmd_str,
            cwd: params.cwd.clone(),
            cols: params.cols,
            rows: params.rows,
            provider: params.provider,
            auth_profile: params.auth_profile,
        })?;
        // Always key live maps and views by the canonical trimmed `record.session_id`.
        let canonical_id = record.session_id.clone();

        if params.spawn_pty {
            let spawn_cfg = PtySpawnConfig {
                program,
                args,
                cwd: params.cwd.map(PathBuf::from),
                env: params.env,
                cols: record.cols,
                rows: record.rows,
                max_ring_bytes: self.config.max_ring_bytes,
                max_ring_lines: self.config.max_ring_lines,
                initial_scrollback: Vec::new(),
            };
            match LivePtySession::spawn(canonical_id.clone(), &spawn_cfg) {
                Ok(live) => {
                    self.live_ptys.insert(canonical_id.clone(), live);
                    self.spawn_configs.insert(canonical_id.clone(), spawn_cfg);
                }
                Err(err) => {
                    let _ = self.store.delete_session(&canonical_id);
                    return Err(err.into());
                }
            }
        } else {
            let _ = self.store.update_session_status(&canonical_id, "detached");
        }

        self.session_view(&canonical_id)
    }

    fn build_session_view(
        &mut self,
        record: SessionRecord,
        saved_scrollback_len: usize,
    ) -> Result<SessionView, PtydError> {
        let link_state = self
            .boxes
            .get(&record.host_id)
            .map_or(LinkState::Connected, |b| b.link_state);
        if let Some(pty) = self.live_ptys.get(&record.session_id) {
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
            Ok(SessionView {
                session: record,
                live: false,
                child_pid: None,
                link_state,
                ring_bytes: saved_scrollback_len,
                ring_lines: 0,
                attached_viewers: 0,
            })
        }
    }

    /// Returns a live [`SessionView`] for `session_id` without copying persisted scrollback BLOBs.
    pub fn session_view(&mut self, session_id: &str) -> Result<SessionView, PtydError> {
        let trimmed = session_id.trim();
        let record = self
            .store
            .get_session(trimmed)?
            .ok_or_else(|| PtydError::NotFound(format!("session '{trimmed}' not found")))?;
        let saved_len = if self.live_ptys.contains_key(&record.session_id) {
            0
        } else {
            self.store
                .session_scrollback_len(&record.session_id)?
                .unwrap_or(0)
        };
        self.build_session_view(record, saved_len)
    }

    /// Lists all persisted sessions enriched with live PTY metrics and per-box `link_state`
    /// in a single SQL query (zero N+1 queries and zero 4 MiB BLOB reads).
    pub fn list_sessions(&mut self) -> Result<Vec<SessionView>, PtydError> {
        let rows = self.store.list_sessions_with_scrollback_len()?;
        let mut out = Vec::with_capacity(rows.len());
        for (rec, saved_len) in rows {
            out.push(self.build_session_view(rec, saved_len)?);
        }
        Ok(out)
    }

    /// Inline-renames a session in `ptyd.db`.
    pub fn rename_session(
        &mut self,
        session_id: &str,
        new_title: &str,
    ) -> Result<SessionView, PtydError> {
        let updated = self.store.rename_session(session_id, new_title)?;
        self.session_view(&updated.session_id)
    }

    /// Moves a session into a folder or ungroups it (`None`).
    pub fn move_session_to_folder(
        &mut self,
        session_id: &str,
        folder_id: Option<&str>,
    ) -> Result<SessionView, PtydError> {
        let updated = self.store.move_session_to_folder(session_id, folder_id)?;
        self.session_view(&updated.session_id)
    }

    /// Writes input bytes to a live PTY session.
    pub fn send_input(&self, session_id: &str, bytes: &[u8]) -> Result<usize, PtydError> {
        let sid = session_id.trim();
        let pty = self
            .live_ptys
            .get(sid)
            .ok_or_else(|| PtydError::NotFound(format!("live PTY '{sid}' not found")))?;
        Ok(pty.write_input(bytes)?)
    }

    /// Resizes a live PTY session, updates cached spawn geometry, and persists `(cols, rows)`.
    pub fn resize_session(&mut self, session_id: &str, cols: u16, rows: u16) -> Result<(), PtydError> {
        let sid = session_id.trim();
        let cols = cols.max(1);
        let rows = rows.max(1);
        if let Some(pty) = self.live_ptys.get(sid) {
            pty.resize(cols, rows)?;
        }
        if let Some(cfg) = self.spawn_configs.get_mut(sid) {
            cfg.cols = cols;
            cfg.rows = rows;
        }
        self.store.update_session_size(sid, cols, rows)?;
        Ok(())
    }

    /// Reads bounded scrollback bytes for a live or persisted session (strictly read-only:
    /// zero `fullfsync` DB writes on reads; applies `tail_lines` consistently for persisted rows).
    pub fn read_scrollback(
        &self,
        session_id: &str,
        tail_lines: Option<usize>,
    ) -> Result<Vec<u8>, PtydError> {
        let sid = session_id.trim();
        if let Some(pty) = self.live_ptys.get(sid) {
            match tail_lines {
                Some(n) => Ok(pty.scrollback_tail(n)?),
                None => Ok(pty.scrollback_snapshot()?),
            }
        } else {
            let persisted = self
                .store
                .load_session_scrollback(sid)?
                .ok_or_else(|| PtydError::NotFound(format!("session '{sid}' not found")))?;
            match tail_lines {
                Some(n) => Ok(tail_lines_slice(&persisted, n).to_vec()),
                None => Ok(persisted),
            }
        }
    }

    /// Explicitly checkpoints a live session's bounded scrollback snapshot into `ptyd.db`.
    pub fn checkpoint_scrollback(&self, session_id: &str) -> Result<usize, PtydError> {
        let sid = session_id.trim();
        let pty = self
            .live_ptys
            .get(sid)
            .ok_or_else(|| PtydError::NotFound(format!("live PTY '{sid}' not found")))?;
        let snap = pty.scrollback_snapshot()?;
        self.store.save_session_scrollback(sid, &snap)?;
        Ok(snap.len())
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
        let sid = session_id.trim();
        if let Some(mut pty) = self.live_ptys.remove(sid) {
            pty.terminate();
        }
        self.spawn_configs.remove(sid);
        Ok(self.store.delete_session(sid)?)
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

    /// Triggers reconnect on a remote box by probing its SSH ControlMaster (for SSH boxes)
    /// and updating [`BoxLinkTracker`].
    pub fn reconnect_box(&mut self, host_id: &str) -> Result<BoxLinkSnapshot, PtydError> {
        let snap = self.boxes.begin_reconnect(host_id)?;
        if snap.transport == TransportKind::Ssh {
            let target = snap
                .ssh_target
                .clone()
                .unwrap_or_else(|| host_id.to_owned());
            let control_dir = ensure_hardened_dir(&self.config.ssh_control_dir)?;
            let check_args = build_ssh_control_check_args(&target, &control_dir.join("%C"))?;
            match self.config.command_runner.run("ssh", &check_args) {
                Ok(out) if out.success() => {
                    return Ok(self.boxes.record_probe_success(host_id)?);
                }
                Ok(out) => {
                    let msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                    let detail = if msg.is_empty() {
                        format!("ssh -O check exited with status {}", out.status_code)
                    } else {
                        msg
                    };
                    return Ok(self.boxes.record_probe_failure(host_id, detail, false)?);
                }
                Err(err) => {
                    return Ok(self
                        .boxes
                        .record_probe_failure(host_id, err.to_string(), false)?);
                }
            }
        }
        Ok(snap)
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
    /// tagged with `provider` (`v2-master.md` §8), with safe rollback/recovery if rotation fails.
    pub fn execute_auth_handoff(
        &mut self,
        provider: &str,
        target_profile: &str,
        tier_override: Option<AuthSwitchTier>,
    ) -> Result<AuthHandoffReport, PtydError> {
        let provider = validate_auth_label(provider, "provider")?;
        let target_profile = validate_auth_label(target_profile, "target_profile")?;
        let tier = tier_override.unwrap_or_else(|| AuthSwitchTier::default_for_provider(&provider));

        let matching: Vec<SessionRecord> = self
            .store
            .list_sessions()?
            .into_iter()
            .filter(|s| s.provider.as_deref() == Some(provider.as_str()))
            .collect();
        let affected_ids: Vec<String> = matching.iter().map(|s| s.session_id.clone()).collect();

        if tier == AuthSwitchTier::Tier1Instant {
            self.config
                .auth_hook
                .rotate_auth(&provider, &target_profile, tier, &[])?;
            for sid in &affected_ids {
                self.store
                    .update_session_auth_profile(sid, Some(&target_profile))?;
            }
            return Ok(AuthHandoffReport {
                provider,
                target_profile,
                tier,
                affected_sessions: affected_ids,
                handoff_files: Vec::new(),
                restarted_sessions: Vec::new(),
            });
        }

        // Tier 2 / Tier 3:
        // (a) Prompt each active matching session to write its handoff Markdown file.
        let mut handoff_paths: Vec<(String, PathBuf)> = Vec::with_capacity(affected_ids.len());
        let mut prompted_any_live = false;
        for sid in &affected_ids {
            let path = prepare_handoff_markdown_path(&self.config.handoff_scratch_dir, sid)?;
            if let Some(pty) = self.live_ptys.get(sid) {
                let prompt = build_handoff_write_prompt(&path, &target_profile);
                let _ = pty.write_input(prompt.as_bytes());
                prompted_any_live = true;
            }
            handoff_paths.push((sid.clone(), path));
        }

        // Give active agents a bounded window to flush their handoff Markdown file before stop.
        if prompted_any_live && self.config.handoff_grace_ms > 0 {
            let deadline = Instant::now() + Duration::from_millis(self.config.handoff_grace_ms);
            while Instant::now() < deadline {
                let all_written = handoff_paths.iter().all(|(_, p)| p.exists());
                if all_written {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }

        // (b) Stop active matching sessions while preserving scrollback & folder membership.
        let mut preserved_scrollbacks: HashMap<String, Vec<u8>> = HashMap::new();
        let mut stopped_live_ids: Vec<String> = Vec::new();
        for sid in &affected_ids {
            if let Some(mut pty) = self.live_ptys.remove(sid) {
                if let Ok(snap) = pty.scrollback_snapshot() {
                    let _ = self.store.save_session_scrollback(sid, &snap);
                    preserved_scrollbacks.insert(sid.clone(), snap);
                }
                pty.terminate();
                stopped_live_ids.push(sid.clone());
            }
        }

        // (c) Invoke the registered auth rotation hook once (recovering stopped PTYs on error!).
        let path_list: Vec<PathBuf> = handoff_paths.iter().map(|(_, p)| p.clone()).collect();
        if let Err(err) =
            self.config
                .auth_hook
                .rotate_auth(&provider, &target_profile, tier, &path_list)
        {
            for sid in &stopped_live_ids {
                if let Some(mut cfg) = self.spawn_configs.get(sid).cloned() {
                    cfg.initial_scrollback =
                        preserved_scrollbacks.remove(sid).unwrap_or_default();
                    if let Ok(recovered) = LivePtySession::spawn(sid.clone(), &cfg) {
                        self.live_ptys.insert(sid.clone(), recovered);
                        continue;
                    }
                }
                let _ = self.store.update_session_status(sid, "exited");
            }
            return Err(err.into());
        }

        // (d) Respawn each session under the new profile (without duplicating env vars) and
        // update `auth_profile` per session without aborting sibling respawns.
        let mut restarted_sessions = Vec::new();
        let mut first_spawn_err: Option<PtydError> = None;
        for (sid, handoff_path) in &handoff_paths {
            if let Some(base_cfg) = self.spawn_configs.get(sid).cloned() {
                let mut next_cfg = base_cfg;
                next_cfg.initial_scrollback =
                    preserved_scrollbacks.remove(sid).unwrap_or_default();
                next_cfg.env.retain(|(k, _)| {
                    k != "OWO_AUTH_PROVIDER"
                        && k != "OWO_AUTH_PROFILE"
                        && k != "OWO_HANDOFF_FILE"
                });
                next_cfg
                    .env
                    .push(("OWO_AUTH_PROVIDER".to_owned(), provider.clone()));
                next_cfg
                    .env
                    .push(("OWO_AUTH_PROFILE".to_owned(), target_profile.clone()));
                next_cfg.env.push((
                    "OWO_HANDOFF_FILE".to_owned(),
                    handoff_path.display().to_string(),
                ));

                match LivePtySession::spawn(sid.clone(), &next_cfg) {
                    Ok(live) => {
                        let resume = build_handoff_resume_prompt(handoff_path, &target_profile);
                        let _ = live.write_input(resume.as_bytes());
                        self.live_ptys.insert(sid.clone(), live);
                        self.spawn_configs.insert(sid.clone(), next_cfg);
                        self.store
                            .update_session_auth_profile(sid, Some(&target_profile))?;
                        restarted_sessions.push(sid.clone());
                    }
                    Err(err) => {
                        let _ = self.store.update_session_status(sid, "exited");
                        if first_spawn_err.is_none() {
                            first_spawn_err = Some(err.into());
                        }
                    }
                }
            } else {
                self.store
                    .update_session_auth_profile(sid, Some(&target_profile))?;
            }
        }

        if let Some(err) = first_spawn_err {
            return Err(err);
        }

        Ok(AuthHandoffReport {
            provider,
            target_profile,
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
        let _metric = owo_ctl::metrics::span("ptyd", "ptyd.action").with_field("action", action);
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
                let total_bytes = bytes.len();
                let total_lines = count_logical_lines(&bytes);
                let (slice, truncated) = if bytes.len() > MAX_RPC_SCROLLBACK_BYTES {
                    (&bytes[(bytes.len() - MAX_RPC_SCROLLBACK_BYTES)..], true)
                } else {
                    (bytes.as_slice(), false)
                };
                let text = String::from_utf8_lossy(slice).into_owned();
                to_map(&json!({
                    "session_id": params.session_id,
                    "byte_len": total_bytes,
                    "returned_bytes": slice.len(),
                    "line_count": total_lines,
                    "truncated": truncated,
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
                let snap = self.reconnect_box(&params.host_id)?;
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

    /// Builds a strictly bounded (`<= 4_096` B) read-only `StateTable` projection plus
    /// accurate [`SummaryState`] for `state.publish`.
    pub fn build_state_projection(
        &mut self,
    ) -> Result<(SummaryState, Map<String, Value>), PtydError> {
        let sessions = self.list_sessions()?;
        let folders = self.store.list_folders()?;
        let links: Vec<BoxLinkSnapshot> = self.boxes.list();
        let active_live = sessions.iter().filter(|s| s.live).count();

        let has_disconnected_box = links
            .iter()
            .any(|b| matches!(b.link_state, LinkState::Disconnected | LinkState::Offline));
        let summary_state = if has_disconnected_box {
            SummaryState::Alert
        } else if active_live > 0 {
            SummaryState::Working
        } else {
            SummaryState::Idle
        };

        let mut session_items: Vec<Value> = sessions
            .iter()
            .map(|s| {
                json!({
                    "id": truncate_chars(&s.session.session_id, 36),
                    "title": truncate_chars(&s.session.title, 32),
                    "folder_id": s.session.folder_id.as_deref().map(|f| truncate_chars(f, 24)),
                    "host_id": truncate_chars(&s.session.host_id, 24),
                    "live": s.live,
                    "link_state": s.link_state,
                })
            })
            .collect();

        let mut box_items: Vec<Value> = links
            .iter()
            .map(|b| {
                json!({
                    "host_id": truncate_chars(&b.host_id, 24),
                    "transport": b.transport,
                    "link_state": b.link_state,
                    "in_wake_grace": b.in_wake_grace,
                    "last_error": b.last_error.as_deref().map(|e| truncate_chars(e, 64)),
                })
            })
            .collect();

        let mut truncated = false;
        loop {
            let candidate = to_map(&json!({
                "service_id": SERVICE_ID,
                "session_count": sessions.len(),
                "live_pty_count": active_live,
                "folder_count": folders.len(),
                "truncated": truncated,
                "sessions": session_items,
                "boxes": box_items,
            }))?;
            let encoded_len = serde_json::to_vec(&candidate).map_or(usize::MAX, |v| v.len());
            if encoded_len <= MAX_STATE_PAYLOAD_BYTES {
                return Ok((summary_state, candidate));
            }
            truncated = true;
            if !session_items.is_empty() {
                let keep = session_items.len() / 2;
                session_items.truncate(keep);
            } else if !box_items.is_empty() {
                let keep = box_items.len() / 2;
                box_items.truncate(keep);
            } else {
                // Guaranteed small minimal projection if even empty arrays exceed budget.
                let minimal = to_map(&json!({
                    "service_id": SERVICE_ID,
                    "session_count": sessions.len(),
                    "live_pty_count": active_live,
                    "folder_count": folders.len(),
                    "truncated": true
                }))?;
                return Ok((summary_state, minimal));
            }
        }
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        s.chars().take(max_chars).collect()
    }
}

fn mutation_event_topic(action: &str) -> Option<&'static str> {
    match action {
        "session_create" | "session_rename" | "session_move" | "session_close" | "auth_handoff" => {
            Some("ptyd.session.changed")
        }
        "folder_create" | "folder_rename" | "folder_delete" => Some("ptyd.folder.changed"),
        "box_register" | "box_wake" | "box_probe" | "reconnect" => Some("ptyd.link.changed"),
        _ => None,
    }
}

/// Independent LaunchAgent daemon host connecting outbound-only to `owod.sock`, surviving
/// `owod` and `OwO Mux` restarts without dropping active PTYs or scrollback.
pub struct PtydDaemon {
    shutdown: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    halted: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
    registrations: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
}

impl PtydDaemon {
    /// Starts the background outbound `owod.sock` connection + reconnect loop owning `service`.
    pub fn start(socket_path: PathBuf, service: PtydService) -> Result<Self, PtydError> {
        let service = Arc::new(Mutex::new(service));
        let shutdown = Arc::new(AtomicBool::new(false));
        let connected = Arc::new(AtomicBool::new(false));
        let halted = Arc::new(AtomicBool::new(false));
        let last_error = Arc::new(Mutex::new(None));
        let registrations = Arc::new(AtomicU64::new(0));

        let svc_clone = Arc::clone(&service);
        let stop_clone = Arc::clone(&shutdown);
        let conn_clone = Arc::clone(&connected);
        let halt_clone = Arc::clone(&halted);
        let err_clone = Arc::clone(&last_error);
        let regs_clone = Arc::clone(&registrations);

        let worker = thread::Builder::new()
            .name("owo-ptyd-host".to_owned())
            .spawn(move || {
                daemon_reconnect_loop(
                    socket_path,
                    svc_clone,
                    stop_clone,
                    conn_clone,
                    halt_clone,
                    err_clone,
                    regs_clone,
                );
            })
            .map_err(|source| PtydError::Io {
                context: "spawn owo-ptyd daemon thread".into(),
                source,
            })?;

        Ok(Self {
            shutdown,
            connected,
            halted,
            last_error,
            registrations,
            worker: Some(worker),
        })
    }

    /// Returns the most recent connection/registration error observed by the reconnect loop.
    #[must_use]
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|g| g.clone())
    }

    /// Returns `true` while connected and registered with a live `owod` hub.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    /// Returns `true` if the reconnect worker exited terminally (e.g., `SecurityHalted` on bad
    /// `owod.sock` permissions or peer UID mismatch).
    #[must_use]
    pub fn is_halted(&self) -> bool {
        self.halted.load(Ordering::Acquire)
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
    halted: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
    registrations: Arc<AtomicU64>,
) {
    let mut machine = ReconnectMachine::new(
        BackoffConfig::default(),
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
                    let delay = machine.on_failure();
                    wait_backoff_interruptible(
                        &mut machine,
                        delay,
                        &socket_path,
                        &mut dir_watcher,
                        &shutdown,
                    );
                }
            }
            Err(err) => {
                connected.store(false, Ordering::Release);
                if let Ok(mut slot) = last_error.lock() {
                    *slot = Some(err.to_string());
                }
                let Some(delay) = machine.on_error(&err) else {
                    halted.store(true, Ordering::Release);
                    break;
                };
                wait_backoff_interruptible(
                    &mut machine,
                    delay,
                    &socket_path,
                    &mut dir_watcher,
                    &shutdown,
                );
            }
        }
    }
    connected.store(false, Ordering::Release);
}

fn wait_backoff_interruptible(
    machine: &mut ReconnectMachine,
    fallback_delay: Duration,
    socket_path: &Path,
    watcher: &mut Option<DirWatcher>,
    shutdown: &AtomicBool,
) {
    let delay = match machine.state() {
        ReconnectState::WaitingBackoff { delay, .. } => delay,
        _ => fallback_delay,
    };
    if watcher.is_none() {
        *watcher = socket_path
            .parent()
            .and_then(|dir| DirWatcher::new(dir).ok());
    }

    let step = Duration::from_millis(50);
    let mut remaining = delay;
    while !remaining.is_zero() && !shutdown.load(Ordering::Acquire) {
        let slice = remaining.min(step);
        if let Some(w) = watcher.as_mut() {
            match w.wait_change(slice) {
                Ok(true) => {
                    if let Some(jitter) = machine.next_wake_jitter() {
                        sleep_interruptible(jitter, shutdown);
                    }
                    machine.on_dir_event();
                    return;
                }
                Ok(false) => {
                    remaining = remaining.saturating_sub(slice);
                }
                Err(_) => {
                    *watcher = None;
                    sleep_interruptible(slice, shutdown);
                    remaining = remaining.saturating_sub(slice);
                }
            }
        } else {
            sleep_interruptible(slice, shutdown);
            remaining = remaining.saturating_sub(slice);
        }
    }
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
    // Pre-build `hello` and `service.register` payloads BEFORE `connect(2)` so the mandatory
    // frame #1 `hello` hits the kernel socket buffer immediately on connect.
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
        features: vec![FEATURE_SCM_RIGHTS.to_owned()],
        required_features: Vec::new(),
    };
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

    let mut client = CtlClient::connect(socket_path, Duration::from_secs(2))?;
    let _ = client.handshake(&hello)?;
    let _ = client.call("service.register", reg_map)?;

    // Publish initial immutable `StateTable` projection immediately upon registration / re-attach.
    if let Ok(mut guard) = service.lock() {
        if let Ok((summary_state, payload)) = guard.build_state_projection() {
            let mut state_params = Map::new();
            state_params.insert("service_id".into(), Value::String(SERVICE_ID.to_owned()));
            state_params.insert("key".into(), Value::String("overview".to_owned()));
            state_params.insert(
                "summary_state".into(),
                serde_json::to_value(summary_state).unwrap_or(Value::String("idle".into())),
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
                    .and_then(|v| u32::try_from(v).ok())?;
                let purpose = params
                    .get("purpose")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let fd_kind_str = params
                    .get("fd_kind")
                    .and_then(Value::as_str)
                    .unwrap_or("socket");

                match fd_kind_str {
                    "socket" => {
                        let mut tag = [0u8; 4];
                        let Ok((n, fd)) = recv_stream_fd(raw_fd, &mut tag, StreamFdKind::Socket)
                        else {
                            return None;
                        };
                        if n != 4 || u32::from_be_bytes(tag) != expected_stream_id {
                            return None;
                        }
                        if let Ok(guard) = service.lock() {
                            let _ = guard.attach_stream_fd(&purpose, fd, true);
                        }
                    }
                    "shm" => {
                        // Drain and drop the paired 4-byte tag + SCM_RIGHTS SHM FD so the control
                        // stream never desynchronizes if an unexpected `shm` stream is routed here.
                        let mut tag = [0u8; 4];
                        if recv_stream_fd(raw_fd, &mut tag, StreamFdKind::Shm).is_err() {
                            return None;
                        }
                    }
                    _ => return None,
                }
            }
            Envelope::Req { id, method, params } if method == "service.call" => {
                let (reply, mutated_topic) = handle_service_call(id, params, service);
                match write_frame(stream, &reply, MAX_FRAME_BYTES) {
                    Ok(()) => {}
                    Err(CtlError::FrameTooLarge { len, max }) => {
                        let fallback = Envelope::ResErr {
                            id,
                            error: ErrorObject::new(
                                ErrorCode::FrameTooLarge,
                                format!("ptyd response ({len} B) exceeded max frame {max} B"),
                            ),
                        };
                        if write_frame(stream, &fallback, MAX_FRAME_BYTES).is_err() {
                            return None;
                        }
                    }
                    Err(_) => return None,
                }
                if let Some((topic, action_name)) = mutated_topic {
                    emit_domain_event_notify(stream, topic, &action_name);
                    publish_state_notify(stream, service);
                }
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
) -> (Envelope, Option<(&'static str, String)>) {
    let parsed: Result<ForwardedServiceCallParams, _> =
        serde_json::from_value(Value::Object(params));
    let call = match parsed {
        Ok(c) => c,
        Err(err) => {
            return (
                Envelope::ResErr {
                    id: req_id,
                    error: ErrorObject::new(
                        ErrorCode::InvalidParams,
                        format!("invalid service.call params: {err}"),
                    ),
                },
                None,
            );
        }
    };
    if call.service_id != SERVICE_ID {
        return (
            Envelope::ResErr {
                id: req_id,
                error: ErrorObject::new(
                    ErrorCode::MethodNotFound,
                    format!(
                        "unexpected service_id '{}' routed to '{SERVICE_ID}'",
                        call.service_id
                    ),
                ),
            },
            None,
        );
    }

    let action_name = call.action.clone();
    let outcome = match service.lock() {
        Ok(mut guard) => guard.dispatch_action(&call.action, call.arguments),
        Err(_) => Err(PtydError::LockPoisoned),
    };
    match outcome {
        Ok(result) => {
            let topic = mutation_event_topic(&action_name).map(|t| (t, action_name));
            (Envelope::ResOk { id: req_id, result }, topic)
        }
        Err(err) => (
            Envelope::ResErr {
                id: req_id,
                error: err.to_error_object(),
            },
            None,
        ),
    }
}

fn emit_domain_event_notify(stream: &mut UnixStream, topic: &str, action: &str) {
    let mut payload = Map::new();
    payload.insert("action".into(), Value::String(action.to_owned()));
    let mut params = Map::new();
    params.insert("topic".into(), Value::String(topic.to_owned()));
    params.insert("source_service".into(), Value::String(SERVICE_ID.to_owned()));
    params.insert("payload".into(), Value::Object(payload));
    let _ = write_frame(
        stream,
        &Envelope::Notify {
            method: "events.emit".to_owned(),
            seq: None,
            ts_ms: None,
            params,
        },
        MAX_FRAME_BYTES,
    );
}

fn publish_state_notify(stream: &mut UnixStream, service: &Arc<Mutex<PtydService>>) {
    let (summary_state, payload) = match service.lock() {
        Ok(mut guard) => match guard.build_state_projection() {
            Ok(pair) => pair,
            Err(_) => return,
        },
        Err(_) => return,
    };
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String(SERVICE_ID.to_owned()));
    params.insert("key".into(), Value::String("overview".to_owned()));
    params.insert(
        "summary_state".into(),
        serde_json::to_value(summary_state).unwrap_or(Value::String("idle".into())),
    );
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
