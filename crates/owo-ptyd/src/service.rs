//! `owo-ptyd` service runtime (`service_id = "ptyd"`), Functional State Ownership dispatch,
//! and independent LaunchAgent `owod.sock` reconnect loop (`CHARTER.md` §§3, 10.2, 10.5).

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use owo_ctl::agent_registry::AgentRegistry;
use owo_ctl::helper::{
    build_contextual_agent_argv, find_executable_in_path, ContextBriefing, EffortLevel,
    HelperAgentKind, DEFAULT_CONTEXT_AGENT_EFFORT,
};
use owo_ctl::keychain::{KeychainBackend, MacOsKeychainBackend};
use owo_ctl::session_presets::validate_agent_kind;
use owo_ctl::{
    aggregate_scope_permission, generate_idempotency_key, is_valid_host_id,
    resolve_stream_fd_kind, set_fd_cloexec, wait_ready, AbilityManifest, ArtifactRef,
    BackoffConfig, Clock, CommandSpec, CtlError, DaemonHost, DaemonSessionState, DaemonStepError,
    Envelope, ErrorCode, ErrorObject, EventSpec, FdPollerWaker, ForwardedServiceCall, HelloParams,
    HostEvent, HostRpcSlot, IdempotencyTable, PeerAuthPolicy, PendingStreamOpen, PollInterest,
    ProductDaemonRunner, ReactorOptions, ReactorStep, RegisterParams, Reversibility, RiskTier,
    RunnerExit, SessionExit, StepAction, StreamFdKind, StreamOpenNotify, SummaryState, SyncStep,
    TccDrState, TccProtectedFolder, TccScopeGate, TccScopePermission, UptimeClock, WakePipeWaker,
    FEATURE_SCM_RIGHTS, MAX_STATE_PAYLOAD_BYTES, METHOD_STREAM_CLOSE, RESERVED_HOST_ALL,
    RESERVED_HOST_LOCAL,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::agent_profile::{
    detect_agent_profile, parse_ctx_pct_for_profile, probe_local_ctx_for_profile,
    split_command_line, AgentCapabilities, LocalSessionProbe, OscProgramStatus,
    OscProgramStatusKind, OscProgramStatusState, OscSessionResume, ProviderQuotaReading,
    SessionTelemetry, TelemetrySource, TokenUsage,
};
use crate::agents::AgentCatalog;
use crate::db::{
    default_ptyd_data_dir, default_ssh_control_dir, default_ssh_control_dir_path,
    ensure_hardened_dir, validate_auth_bindings, AuthBinding, DbError, FolderDeleteReport,
    FolderRecord, NewSessionRecord, PtydStore, SessionRecord, SESSION_ROLE_CONTEXTUAL,
    SESSION_ROLE_PRIMARY,
};
use crate::multibox::{
    build_handoff_resume_prompt, build_handoff_write_prompt, build_ssh_control_check_args,
    build_ssh_control_exit_args, build_ssh_session_args, build_ssm_session_args,
    prepare_handoff_markdown_path, provider_profile_env_vars, validate_auth_label,
    validate_control_path_str, ArtifactPullOutcome, ArtifactPuller, AuthHandoffReport,
    AuthRefResolver, AuthRotationHook, AuthSwitchTier, BoxLinkSnapshot, BoxLinkTracker,
    CommandRunner, FilePushOutcome, LinkState, MultiBoxError, NoopAuthRotationHook,
    ResolvedAuthRef, SystemCommandRunner, TransportKind, UnconfiguredAuthRefResolver,
    ValidateResolvedAuthRef,
};
use crate::presets::Catalog;
use crate::pty::{
    EphemeralSecretEnv, LivePtySession, PtyError, PtyIoPool, PtyLogChunk, PtySpawnConfig,
    PtyTelemetryEvent, PtyTelemetryUpdate, ReplayFraming, DEFAULT_PTY_LOG_QUEUE_CAPACITY,
};
use crate::ring::{
    count_logical_lines, tail_lines_slice, DEFAULT_MAX_RING_BYTES, DEFAULT_MAX_RING_LINES,
};

/// Canonical `owod` `service_id` for `owo-ptyd` (no `_`, matches `owo-component.json`).
pub const SERVICE_ID: &str = "ptyd";

/// Authoritative `StateTable` key for bounded session/folder/box overview (`ptyd.overview`).
pub const STATE_KEY_OVERVIEW: &str = "overview";

/// Authoritative `StateTable` key for bounded per-session explicit telemetry (`ptyd.telemetry`).
pub const STATE_KEY_TELEMETRY: &str = "telemetry";

/// Authoritative `StateTable` key for the active/latest explicit usage summary (`ptyd.usage`).
pub const STATE_KEY_USAGE: &str = "usage";

/// Authoritative `StateTable` key for read-only pending helper approval cards (`ptyd.helper.approvals`).
pub const STATE_KEY_HELPER_APPROVALS: &str = "helper.approvals";

/// Coalescing window for high-frequency streaming token/cost telemetry `state.publish` updates.
pub const TELEMETRY_PUBLISH_COALESCE: Duration = Duration::from_millis(250);

/// Default `stream.open` purpose prefix targeting a specific PTY session (`pty.<session_id>`).
pub const PTY_STREAM_PURPOSE_PREFIX: &str = "pty.";

/// `stream.open` purpose prefix opting into the 16-byte `OWOR` replay-end boundary header
/// (`pty-framed.<session_id>`), leaving legacy `pty.<session_id>` clients raw-byte compatible.
pub const PTY_FRAMED_STREAM_PURPOSE_PREFIX: &str = "pty-framed.";

/// Quiescence debounce before coalesced `session_resize` dimensions flush to `ptyd.db`.
const RESIZE_PERSIST_DEBOUNCE: Duration = Duration::from_millis(250);

/// Maximum age a dirty session geometry remains unflushed during continuous resizing.
const RESIZE_PERSIST_MAX_DELAY: Duration = Duration::from_secs(2);

/// Maximum UTF-8 byte budget returned inline over JSON `session_scrollback` RPC so replies
/// stay safely inside `owo_ctl::MAX_FRAME_BYTES` (`256 KiB`). Callers needing full `4 MiB`
/// replay open a direct VT100 `socketpair` via `stream.open`.
pub const MAX_RPC_SCROLLBACK_BYTES: usize = 192 * 1024;

/// Default bounded grace wait after injecting a Tier 2/3 handoff write prompt before stopping.
const DEFAULT_HANDOFF_GRACE_MS: u64 = 100;

/// Default bounded deadline when polling `ssh -O check` after respawning SSH PTYs during reconnect.
const DEFAULT_SSH_RECONNECT_TIMEOUT_MS: u64 = 5_000;

/// Poll interval between `ssh -O check` attempts while waiting for a respawned ControlMaster.
const SSH_RECONNECT_POLL_INTERVAL: Duration = Duration::from_millis(50);

static SESSION_ID_SEQ: AtomicU64 = AtomicU64::new(1);
static FOLDER_ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Unified service-level error type for `owo-ptyd`.
#[derive(Debug)]
#[non_exhaustive]
pub enum PtydError {
    InvalidParams(String),
    NotFound(String),
    Conflict(String),
    PtyAncestryDenied(String),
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
            Self::Conflict(_) => ErrorCode::Conflict,
            Self::PtyAncestryDenied(_) => ErrorCode::PtyAncestryDenied,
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
            Self::Conflict(msg) => write!(f, "conflict: {msg}"),
            Self::PtyAncestryDenied(msg) => write!(f, "pty ancestry denied: {msg}"),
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

/// Parsed logical workspace URI (`<host>:<workspace>[/<rel>]`) rejecting `..` traversal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceUri {
    pub host_id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
}

impl WorkspaceUri {
    /// Canonical logical URI string (`<host>:<workspace>` or `<host>:<workspace>/<rel>`).
    #[must_use]
    pub fn canonical(&self) -> String {
        match &self.rel_path {
            Some(rel) => format!("{}:{}/{rel}", self.host_id, self.workspace_id),
            None => format!("{}:{}", self.host_id, self.workspace_id),
        }
    }
}

/// Pure parser for logical workspace URIs (`<host>:<workspace>[/<rel>]`), rejecting `..`
/// traversal, empty segments, invalid `host_id`, and malformed syntax.
pub fn parse_workspace_uri(raw: &str) -> Result<WorkspaceUri, PtydError> {
    if raw.is_empty()
        || raw.len() > 512
        || raw.bytes().any(|b| b == 0 || b < 0x20 || b == b'\\')
        || raw.trim() != raw
    {
        return Err(PtydError::InvalidParams(format!(
            "invalid workspace URI '{raw}'"
        )));
    }
    let Some((host_id, rest)) = raw.split_once(':') else {
        return Err(PtydError::InvalidParams(format!(
            "workspace URI '{raw}' must have '<host>:<workspace>[/<rel>]' form"
        )));
    };
    if !is_valid_host_id(host_id) || host_id == RESERVED_HOST_ALL {
        return Err(PtydError::InvalidParams(format!(
            "invalid host_id '{host_id}' in workspace URI '{raw}'"
        )));
    }
    if rest.is_empty() || rest.starts_with('/') || rest.contains(':') {
        return Err(PtydError::InvalidParams(format!(
            "invalid workspace segment in URI '{raw}'"
        )));
    }

    let (workspace_id, rel_path) = match rest.split_once('/') {
        Some((ws, rel)) => {
            if rel.is_empty() || rel.ends_with('/') || rel.contains("//") {
                return Err(PtydError::InvalidParams(format!(
                    "invalid relative path in workspace URI '{raw}'"
                )));
            }
            for seg in rel.split('/') {
                if seg.is_empty() || seg == "." || seg == ".." {
                    return Err(PtydError::InvalidParams(format!(
                        "disallowed path segment '{seg}' in workspace URI '{raw}'"
                    )));
                }
            }
            (ws, Some(rel.to_owned()))
        }
        None => (rest, None),
    };

    if workspace_id.is_empty()
        || workspace_id.len() > 128
        || workspace_id == "."
        || workspace_id == ".."
        || !workspace_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(PtydError::InvalidParams(format!(
            "invalid workspace_id '{workspace_id}' in workspace URI '{raw}'"
        )));
    }

    Ok(WorkspaceUri {
        host_id: host_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        rel_path,
    })
}

/// Late resolver seam mapping `<host>:<workspace>[/<rel>]` URIs to local OS paths right before
/// PTY spawn so raw OS roots never leak into `owo-log` or `ptyd.db`.
pub trait WorkspaceResolver: Send + Sync {
    fn resolve_workspace_uri(&self, uri: &WorkspaceUri) -> Result<PathBuf, PtydError>;
}

/// Default resolver used when no `owod` socket or workspace map is configured.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnconfiguredWorkspaceResolver;

impl WorkspaceResolver for UnconfiguredWorkspaceResolver {
    fn resolve_workspace_uri(&self, uri: &WorkspaceUri) -> Result<PathBuf, PtydError> {
        Err(PtydError::NotFound(format!(
            "workspace '{}' is not registered (no workspace resolver configured)",
            uri.canonical()
        )))
    }
}

/// In-memory map-backed [`WorkspaceResolver`] ideal for unit/integration tests and static roots.
#[derive(Debug, Default, Clone)]
pub struct MapWorkspaceResolver {
    roots: HashMap<(String, String), PathBuf>,
}

impl MapWorkspaceResolver {
    /// Creates an empty map resolver.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a `local_root_path` for `(host_id, workspace_id)`.
    pub fn insert(
        &mut self,
        host_id: impl Into<String>,
        workspace_id: impl Into<String>,
        local_root_path: impl Into<PathBuf>,
    ) {
        self.roots.insert(
            (host_id.into(), workspace_id.into()),
            local_root_path.into(),
        );
    }
}

impl WorkspaceResolver for MapWorkspaceResolver {
    fn resolve_workspace_uri(&self, uri: &WorkspaceUri) -> Result<PathBuf, PtydError> {
        let Some(root) = self
            .roots
            .get(&(uri.host_id.clone(), uri.workspace_id.clone()))
        else {
            return Err(PtydError::NotFound(format!(
                "workspace '{}:{}' not found",
                uri.host_id, uri.workspace_id
            )));
        };
        join_validated_workspace_root(root, uri.rel_path.as_deref())
    }
}

/// Live `owod.sock`-backed [`WorkspaceResolver`] delegating to `config.workspace_resolve`.
///
/// When wired via [`Self::with_rpc_slot`] inside [`PtydDaemon`], routes directly over the
/// persistent `owod.sock` [`DaemonHost`] connection without dialing an ephemeral `PeerRole::Client`
/// socket.
#[derive(Debug, Clone)]
pub struct OwodWorkspaceResolver {
    rpc_slot: Option<HostRpcSlot<UnixStream>>,
}

impl OwodWorkspaceResolver {
    /// Creates a standalone resolver. Outbound RPCs fail closed until [`Self::with_rpc_slot`]
    /// wires the live [`DaemonHost`] session.
    #[must_use]
    pub fn new(_socket_path: PathBuf) -> Self {
        Self { rpc_slot: None }
    }

    /// Creates a resolver multiplexing `config.workspace_resolve` over the live [`DaemonHost`]
    /// connection (`0` ephemeral `PeerRole::Client` sockets).
    #[must_use]
    pub fn with_rpc_slot(rpc_slot: HostRpcSlot<UnixStream>) -> Self {
        Self {
            rpc_slot: Some(rpc_slot),
        }
    }
}

impl WorkspaceResolver for OwodWorkspaceResolver {
    fn resolve_workspace_uri(&self, uri: &WorkspaceUri) -> Result<PathBuf, PtydError> {
        let mut params = Map::new();
        params.insert("uri".into(), Value::String(uri.canonical()));
        let res = if let Some(ref slot) = self.rpc_slot {
            slot.call("config.workspace_resolve", params)?
        } else {
            return Err(PtydError::NotFound(
                "workspace resolver requires the live DaemonHost rpc slot".into(),
            ));
        };
        let resolved = res
            .get("resolved_path")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                PtydError::NotFound(format!(
                    "owod config.workspace_resolve returned no resolved_path for '{}'",
                    uri.canonical()
                ))
            })?;
        join_validated_workspace_root(Path::new(resolved), None)
    }
}

#[derive(Clone, Copy)]
struct AuthRefTarget<'a> {
    host_id: &'a str,
    provider: &'a str,
    profile: Option<&'a str>,
}

/// Live `owod.sock`-backed [`AuthRefResolver`] querying read-only, metadata-only
/// `auth.resolve_ref` from `owo-authd` (never transfers raw credential bytes over `owod.sock`).
#[derive(Debug, Clone)]
pub struct OwodAuthRefResolver {
    rpc_slot: Option<HostRpcSlot<UnixStream>>,
}

impl OwodAuthRefResolver {
    /// Creates a standalone [`OwodAuthRefResolver`]. Outbound RPCs fail closed until
    /// [`Self::with_rpc_slot`] wires the live [`DaemonHost`] session.
    #[must_use]
    pub fn new(_socket_path: PathBuf) -> Self {
        Self { rpc_slot: None }
    }

    /// Creates a resolver multiplexing `auth.resolve_ref` over the live [`DaemonHost`] session
    /// (`0` ephemeral `PeerRole::Client` sockets).
    #[must_use]
    pub fn with_rpc_slot(rpc_slot: HostRpcSlot<UnixStream>) -> Self {
        Self {
            rpc_slot: Some(rpc_slot),
        }
    }
}

impl AuthRefResolver for OwodAuthRefResolver {
    fn resolve_ref(
        &self,
        host_id: &str,
        provider: &str,
        profile: Option<&str>,
    ) -> Result<ResolvedAuthRef, MultiBoxError> {
        let mut args = Map::new();
        args.insert("host_id".to_owned(), Value::String(host_id.to_owned()));
        args.insert("provider".to_owned(), Value::String(provider.to_owned()));
        if let Some(p) = profile {
            args.insert("profile".to_owned(), Value::String(p.to_owned()));
        }
        let mut params = Map::new();
        params.insert("service_id".to_owned(), Value::String("auth".to_owned()));
        params.insert("action".to_owned(), Value::String("resolve_ref".to_owned()));
        params.insert("arguments".to_owned(), Value::Object(args));
        params.insert(
            "idempotency_key".to_owned(),
            Value::String(generate_idempotency_key("ptyd-auth-ref")),
        );

        let res = if let Some(ref slot) = self.rpc_slot {
            slot.call("service.call", params).map_err(|err| {
                MultiBoxError::AuthHandoffFailed(format!("auth.resolve_ref: {err}"))
            })?
        } else {
            return Err(MultiBoxError::AuthHandoffFailed(
                "auth ref resolver requires the live DaemonHost rpc slot".into(),
            ));
        };
        let resolved = ResolvedAuthRef::parse_map(&res, host_id, provider, profile).map_err(|err| {
            MultiBoxError::AuthHandoffFailed(format!("parse auth.resolve_ref: {}", err.reason))
        })?;
        let _ = ValidateResolvedAuthRef::validate_for(&resolved, host_id, provider, profile)?;
        Ok(resolved)
    }
}

/// Live `owod.sock`-backed [`AuthRotationHook`] that queries `owo-authd` (`auth.list`) for
/// target profile metadata (`config_dir`) and builds provider-specific child environment overrides
/// (`AWS_PROFILE`, `CODEX_HOME`, `CLAUDE_CONFIG_DIR`) without ever persisting raw secrets.
#[derive(Debug)]
pub struct OwodAuthRotationHook {
    rpc_slot: Option<HostRpcSlot<UnixStream>>,
    cached_config_dirs: Mutex<HashMap<(String, String), Option<String>>>,
}

impl OwodAuthRotationHook {
    /// Creates a standalone rotation hook. Outbound RPCs fail closed until
    /// [`Self::with_rpc_slot`] wires the live [`DaemonHost`] session.
    #[must_use]
    pub fn new(_socket_path: PathBuf) -> Self {
        Self {
            rpc_slot: None,
            cached_config_dirs: Mutex::new(HashMap::new()),
        }
    }

    /// Creates a rotation hook multiplexing `auth.list` over the live [`DaemonHost`] session
    /// (`0` ephemeral `PeerRole::Client` sockets).
    #[must_use]
    pub fn with_rpc_slot(rpc_slot: HostRpcSlot<UnixStream>) -> Self {
        Self {
            rpc_slot: Some(rpc_slot),
            cached_config_dirs: Mutex::new(HashMap::new()),
        }
    }

    fn fetch_profile_config_dir(&self, provider: &str, target_profile: &str) -> Option<String> {
        let mut args = Map::new();
        args.insert(
            "host_id".to_owned(),
            Value::String(RESERVED_HOST_LOCAL.to_owned()),
        );
        let mut params = Map::new();
        params.insert("service_id".to_owned(), Value::String("auth".to_owned()));
        params.insert("action".to_owned(), Value::String("list".to_owned()));
        params.insert("arguments".to_owned(), Value::Object(args));
        params.insert(
            "idempotency_key".to_owned(),
            Value::String(generate_idempotency_key("ptyd-auth-list")),
        );

        let res = {
            let slot = self.rpc_slot.as_ref()?;
            slot.call("service.call", params).ok()?
        };
        let profiles = res.get("profiles").and_then(Value::as_array)?;
        for entry in profiles {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            if obj.get("provider").and_then(Value::as_str) == Some(provider)
                && obj.get("profile").and_then(Value::as_str) == Some(target_profile)
            {
                return obj
                    .get("config_dir")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }
        None
    }
}

impl AuthRotationHook for OwodAuthRotationHook {
    fn rotate_auth(
        &self,
        provider: &str,
        target_profile: &str,
        _tier: AuthSwitchTier,
        _handoff_files: &[PathBuf],
    ) -> Result<(), MultiBoxError> {
        let config_dir = self.fetch_profile_config_dir(provider, target_profile);
        if let Ok(mut guard) = self.cached_config_dirs.lock() {
            guard.insert((provider.to_owned(), target_profile.to_owned()), config_dir);
        }
        Ok(())
    }

    fn resolve_spawn_env(
        &self,
        provider: &str,
        target_profile: &str,
        _tier: AuthSwitchTier,
    ) -> Result<Vec<(String, String)>, MultiBoxError> {
        let cached = self
            .cached_config_dirs
            .lock()
            .ok()
            .and_then(|g| {
                g.get(&(provider.to_owned(), target_profile.to_owned()))
                    .cloned()
            })
            .flatten();
        Ok(provider_profile_env_vars(
            provider,
            target_profile,
            cached.as_deref(),
        ))
    }
}

fn sanitize_context_key(raw: &str) -> String {
    let mut safe_key: String = raw
        .trim()
        .chars()
        .filter(|&c| c != '\0' && !c.is_control())
        .collect();
    if safe_key.len() > 256 {
        safe_key.truncate(256);
        while !safe_key.is_char_boundary(safe_key.len()) {
            safe_key.pop();
        }
    }
    if safe_key.is_empty() {
        "contextual".to_owned()
    } else {
        safe_key
    }
}

fn is_print_context_key(context_key: &str) -> bool {
    context_key
        .trim()
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("print:"))
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(Component::ParentDir.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn path_resolves_to_home(raw_cwd: &str, home_dir: Option<&std::ffi::OsStr>) -> bool {
    let trimmed = raw_cwd.trim();
    if trimmed.is_empty() || trimmed == "~" {
        return true;
    }
    let expanded: PathBuf;
    let candidate: &Path = if let Some(rest) = trimmed.strip_prefix("~/") {
        let norm_rest = normalize_lexical_path(Path::new(rest.trim_start_matches('/')));
        if norm_rest.as_os_str().is_empty() {
            return true;
        }
        let Some(home_os) = home_dir.filter(|h| !h.is_empty()) else {
            return false;
        };
        expanded = Path::new(home_os).join(norm_rest);
        &expanded
    } else {
        Path::new(trimmed)
    };
    let Some(home_os) = home_dir.filter(|h| !h.is_empty()) else {
        return false;
    };
    let home_path = Path::new(home_os);
    if normalize_lexical_path(candidate) == normalize_lexical_path(home_path) {
        return true;
    }
    match (std::fs::canonicalize(candidate), std::fs::canonicalize(home_path)) {
        (Ok(c), Ok(h)) => c == h,
        _ => false,
    }
}

fn join_validated_workspace_root(root: &Path, rel: Option<&str>) -> Result<PathBuf, PtydError> {
    if !root.is_absolute() {
        return Err(PtydError::InvalidParams(
            "workspace local_root_path must be absolute".into(),
        ));
    }
    if root.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(PtydError::InvalidParams(
            "workspace local_root_path must not contain '..'".into(),
        ));
    }
    let mut out = root.to_path_buf();
    if let Some(rel_str) = rel {
        for seg in rel_str.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." {
                return Err(PtydError::InvalidParams(format!(
                    "disallowed relative path segment '{seg}'"
                )));
            }
            out.push(seg);
        }
    }
    Ok(out)
}

/// Runtime configuration for [`PtydService`].
#[derive(Clone)]
pub struct PtydConfig {
    pub db_path: PathBuf,
    pub artifact_cache_dir: PathBuf,
    pub artifact_home: PathBuf,
    pub ssh_control_dir: PathBuf,
    pub handoff_scratch_dir: PathBuf,
    pub max_ring_bytes: usize,
    pub max_ring_lines: usize,
    pub handoff_grace_ms: u64,
    pub ssh_reconnect_timeout_ms: u64,
    pub log_queue_capacity: usize,
    pub clock: Arc<dyn Clock + Send + Sync>,
    pub command_runner: Arc<dyn CommandRunner>,
    pub auth_hook: Arc<dyn AuthRotationHook>,
    pub auth_ref_resolver: Arc<dyn AuthRefResolver>,
    pub keychain: Arc<dyn KeychainBackend>,
    pub workspace_resolver: Arc<dyn WorkspaceResolver>,
}

impl PtydConfig {
    /// Creates a [`PtydConfig`] rooted inside `data_dir` (ideal for tests and isolated roots).
    /// Keeps `ssh_control_dir` inside `data_dir/owo-ctl` when short enough for macOS `SUN_LEN`,
    /// otherwise falls back to `$DARWIN_USER_TEMP_DIR/owo-ctl`; tests may override the field directly.
    #[must_use]
    pub fn in_dir(data_dir: &Path) -> Self {
        let candidate_ctl = data_dir.join("owo-ctl");
        let ssh_control_dir = if validate_control_path_str(&candidate_ctl.join("%C")).is_ok() {
            candidate_ctl
        } else {
            default_ssh_control_dir_path()
        };
        Self {
            db_path: data_dir.join("ptyd.db"),
            artifact_cache_dir: data_dir.join("artifact-cache"),
            artifact_home: data_dir.to_owned(),
            ssh_control_dir,
            handoff_scratch_dir: data_dir.join("handoff"),
            max_ring_bytes: DEFAULT_MAX_RING_BYTES,
            max_ring_lines: DEFAULT_MAX_RING_LINES,
            handoff_grace_ms: DEFAULT_HANDOFF_GRACE_MS,
            ssh_reconnect_timeout_ms: DEFAULT_SSH_RECONNECT_TIMEOUT_MS,
            log_queue_capacity: DEFAULT_PTY_LOG_QUEUE_CAPACITY,
            clock: Arc::new(UptimeClock::new()),
            command_runner: Arc::new(SystemCommandRunner),
            auth_hook: Arc::new(NoopAuthRotationHook),
            auth_ref_resolver: Arc::new(UnconfiguredAuthRefResolver),
            keychain: Arc::new(MacOsKeychainBackend::new()),
            workspace_resolver: Arc::new(UnconfiguredWorkspaceResolver),
        }
    }

    /// Resolves the canonical production configuration under `~/.owo/products/ptyd/`,
    /// placing SSH ControlMaster sockets in hardened `$DARWIN_USER_TEMP_DIR/owo-ctl`.
    pub fn default_production() -> Result<Self, PtydError> {
        let dir = default_ptyd_data_dir()?;
        let mut cfg = Self::in_dir(&dir);
        cfg.artifact_home = dir
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| PtydError::InvalidParams("Missing OwO home".into()))?
            .to_owned();
        cfg.ssh_control_dir = default_ssh_control_dir()?;
        Ok(cfg)
    }
}

/// Enriched session view combining `ptyd.db` persistence, live PTY metrics, detected
/// `AgentProfile` / `AgentCapabilities`, explicit `SessionTelemetry`, and per-box `link_state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionView {
    pub session: SessionRecord,
    pub live: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_pid: Option<u32>,
    pub link_state: LinkState,
    pub ring_bytes: usize,
    pub ring_lines: usize,
    pub attached_viewers: usize,
    pub agent_profile: String,
    pub agent_capabilities: AgentCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctx_pct: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry_source: Option<TelemetrySource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<SessionTelemetry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_command: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_pinned: bool,
}

/// Three-state PATCH field distinguishing omitted (`Unchanged`), explicit `null` (`Clear`),
/// and a new value (`Set`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PatchField<T> {
    #[default]
    Unchanged,
    Clear,
    Set(T),
}

impl<T> PatchField<T> {
    fn apply(self, slot: &mut Option<T>) {
        match self {
            Self::Unchanged => {}
            Self::Clear => *slot = None,
            Self::Set(v) => *slot = Some(v),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for PatchField<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::<T>::deserialize(deserializer).map(|opt| match opt {
            Some(v) => Self::Set(v),
            None => Self::Clear,
        })
    }
}

/// Partial PATCH payload for `ptyd.session_telemetry`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionTelemetryPatch {
    pub session_id: String,
    #[serde(default)]
    pub clear: bool,
    #[serde(default)]
    pub agent: PatchField<String>,
    #[serde(default)]
    pub provider: PatchField<String>,
    #[serde(default)]
    pub model: PatchField<String>,
    #[serde(default)]
    pub ctx_pct: PatchField<u8>,
    #[serde(default)]
    pub tokens: PatchField<TokenUsage>,
    #[serde(default)]
    pub cost_usd: PatchField<f64>,
    #[serde(default)]
    pub status: PatchField<OscProgramStatusState>,
    #[serde(default)]
    pub attention_kind: PatchField<OscProgramStatusKind>,
    #[serde(default)]
    pub attention_message: PatchField<String>,
    #[serde(default)]
    pub progress: PatchField<u8>,
    #[serde(default)]
    pub resume_id: PatchField<String>,
    #[serde(default)]
    pub quota: PatchField<ProviderQuotaReading>,
}

impl SessionTelemetryPatch {
    const fn has_any_field(&self) -> bool {
        !matches!(self.agent, PatchField::Unchanged)
            || !matches!(self.provider, PatchField::Unchanged)
            || !matches!(self.model, PatchField::Unchanged)
            || !matches!(self.ctx_pct, PatchField::Unchanged)
            || !matches!(self.tokens, PatchField::Unchanged)
            || !matches!(self.cost_usd, PatchField::Unchanged)
            || !matches!(self.status, PatchField::Unchanged)
            || !matches!(self.attention_kind, PatchField::Unchanged)
            || !matches!(self.attention_message, PatchField::Unchanged)
            || !matches!(self.progress, PatchField::Unchanged)
            || !matches!(self.resume_id, PatchField::Unchanged)
            || !matches!(self.quota, PatchField::Unchanged)
    }
}

/// Structured RPC outcome for `ptyd.session_telemetry`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionTelemetryOutcome {
    pub session_id: String,
    pub cleared: bool,
    pub telemetry: Option<SessionTelemetry>,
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
    #[serde(default)]
    pub agent_kind: Option<String>,
    #[serde(default)]
    pub auth_bindings: Vec<AuthBinding>,
    /// When `false`, registers session metadata in `ptyd.db` without spawning a local PTY child.
    #[serde(default = "default_true")]
    pub spawn_pty: bool,
    /// `primary` (default) or `contextual`.
    #[serde(default)]
    pub session_role: Option<String>,
    /// Stable contextual surface key. Required when `session_role = contextual`.
    #[serde(default)]
    pub context_key: Option<String>,
    /// Coding-agent slug for a contextual session.
    #[serde(default)]
    pub context_agent: Option<String>,
    /// Effort tier for a contextual session (`low` / `fast` / `medium` / `high`).
    #[serde(default)]
    pub context_effort: Option<String>,
    /// Secret-free briefing passed via `OWO_CONTEXT_BRIEFING` env (and agent-native argv flag where supported).
    #[serde(default)]
    pub briefing: Option<String>,
}

impl Default for CreateSessionParams {
    fn default() -> Self {
        Self {
            session_id: None,
            title: String::new(),
            folder_id: None,
            host_id: None,
            transport: None,
            ssh_target: None,
            program: default_shell_program(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            cols: default_cols(),
            rows: default_rows(),
            provider: None,
            auth_profile: None,
            agent_kind: None,
            auth_bindings: Vec::new(),
            spawn_pty: true,
            session_role: None,
            context_key: None,
            context_agent: None,
            context_effort: None,
            briefing: None,
        }
    }
}

/// Request payload for `session_list`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SessionListParams {
    /// `primary` (default), `contextual`, or `all`.
    #[serde(default)]
    pub role: Option<String>,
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
#[serde(deny_unknown_fields)]
struct SessionSetCwdParams {
    session_id: String,
    cwd: String,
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
    #[serde(default)]
    xpixel: Option<u16>,
    #[serde(default)]
    ypixel: Option<u16>,
}

#[derive(Debug, Deserialize)]
struct SessionScrollbackParams {
    session_id: String,
    #[serde(default)]
    tail_lines: Option<usize>,
    #[serde(default)]
    strip_ansi: bool,
}

#[derive(Debug, Deserialize)]
struct SessionIdParams {
    session_id: String,
}

#[derive(Debug, Deserialize)]
struct FolderCreateParams {
    #[serde(default)]
    folder_id: Option<String>,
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
struct FilePushParams {
    host_id: String,
    local_path: String,
    #[serde(default)]
    remote_dest: Option<String>,
    #[serde(default)]
    ssh_target: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AuthHandoffParams {
    provider: String,
    target_profile: String,
    #[serde(default)]
    tier: Option<AuthSwitchTier>,
    #[serde(default)]
    config_dir: Option<String>,
}

/// Builds the canonical v2 [`AbilityManifest`] registered with `owod` under `service_id = "ptyd"`,
/// with compact JSON Schema input definitions for full Pillar 5 CLI + MCP parity.
// shortcut: keep service.register frame < 8 KiB Darwin AF_UNIX sendspace (owod uses O_NONBLOCK reactor); omits output_schema and lists core session_telemetry keys.
#[must_use]
pub fn build_ability_manifest() -> AbilityManifest {
    let schema = |req: &[&str], props: &[(&str, &str)]| -> Map<String, Value> {
        let mut root = Map::new();
        root.insert("type".into(), Value::String("object".into()));
        if !props.is_empty() {
            let mut prop_map = Map::new();
            for &(k, ty) in props {
                prop_map.insert(k.to_owned(), json!({ "type": ty }));
            }
            root.insert("properties".into(), Value::Object(prop_map));
        }
        if !req.is_empty() {
            root.insert(
                "required".into(),
                Value::Array(req.iter().map(|s| Value::String((*s).to_owned())).collect()),
            );
        }
        root
    };
    let cmd = |name: &str,
               desc: &str,
               risk: RiskTier,
               rev: Reversibility,
               idempotent: bool,
               in_schema: Map<String, Value>| CommandSpec {
        name: format!("{SERVICE_ID}.{name}"),
        description: desc.to_owned(),
        input_schema: in_schema,
        output_schema: Map::new(),
        risk_tier: risk,
        requires_approval: false,
        async_job: false,
        idempotent,
        deprecated: false,
        since_version: None,
        reversibility: (rev != Reversibility::Reversible).then_some(rev),
        extra: Map::new(),
    };

    let mut manifest = AbilityManifest {
        commands: vec![
            cmd(
                "agent",
                "Agents",
                RiskTier::Write,
                Reversibility::Reversible,
                false,
                schema(
                    &["op"],
                    &[("op", "string"), ("id", "string"), ("agent", "object")],
                ),
            ),
            cmd(
                "preset",
                "Presets",
                RiskTier::Write,
                Reversibility::Reversible,
                false,
                schema(
                    &["op"],
                    &[("op", "string"), ("id", "string"), ("preset", "object")],
                ),
            ),
            cmd(
                "session_create",
                "Create",
                RiskTier::Write,
                Reversibility::Reversible,
                false,
                schema(
                    &["title"],
                    &[
                        ("session_id", "string"),
                        ("title", "string"),
                        ("preset_id", "string"),
                        ("folder_id", "string"),
                        ("host_id", "string"),
                        ("transport", "string"),
                        ("program", "string"),
                        ("args", "array"),
                        ("cwd", "string"),
                        ("cols", "integer"),
                        ("rows", "integer"),
                        ("provider", "string"),
                        ("auth_profile", "string"),
                        ("agent_kind", "string"),
                        ("auth_bindings", "array"),
                        ("spawn_pty", "boolean"),
                        ("session_role", "string"),
                        ("context_key", "string"),
                        ("context_agent", "string"),
                        ("context_effort", "string"),
                        ("briefing", "string"),
                    ],
                ),
            ),
            cmd(
                "session_list",
                "List",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
                true,
                schema(&[], &[("role", "string")]),
            ),
            cmd(
                "session_rename",
                "Rename",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(
                    &["session_id", "title"],
                    &[("session_id", "string"), ("title", "string")],
                ),
            ),
            cmd(
                "session_move",
                "Move",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(
                    &["session_id"],
                    &[("session_id", "string"), ("folder_id", "string")],
                ),
            ),
            cmd(
                "session_set_cwd",
                "CWD",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(
                    &["session_id", "cwd"],
                    &[("session_id", "string"), ("cwd", "string")],
                ),
            ),
            cmd(
                "helper",
                "Helper",
                RiskTier::Write,
                Reversibility::Irreversible,
                false,
                schema(
                    &["op"],
                    &[
                        ("op", "string"),
                        ("id", "integer"),
                        ("turn", "object"),
                        ("approval_id", "string"),
                        ("decision", "string"),
                        ("value", "string"),
                    ],
                ),
            ),
            cmd(
                "session_send",
                "Send",
                RiskTier::Write,
                Reversibility::Irreversible,
                false,
                schema(
                    &["session_id", "input"],
                    &[("session_id", "string"), ("input", "string")],
                ),
            ),
            cmd(
                "session_resize",
                "Resize",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(
                    &["session_id", "cols", "rows"],
                    &[
                        ("session_id", "string"),
                        ("cols", "integer"),
                        ("rows", "integer"),
                        ("xpixel", "integer"),
                        ("ypixel", "integer"),
                    ],
                ),
            ),
            cmd(
                "session_scrollback",
                "Scrollback",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
                true,
                schema(
                    &["session_id"],
                    &[
                        ("session_id", "string"),
                        ("tail_lines", "integer"),
                        ("strip_ansi", "boolean"),
                    ],
                ),
            ),
            cmd(
                "session_close",
                "Close",
                RiskTier::Write,
                Reversibility::Irreversible,
                false,
                schema(&["session_id"], &[("session_id", "string")]),
            ),
            cmd(
                "session_telemetry",
                "Telemetry",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(
                    &["session_id"],
                    &[
                        ("session_id", "string"),
                        ("clear", "boolean"),
                        ("agent", "string"),
                        ("ctx_pct", "integer"),
                        ("tokens", "object"),
                        ("status", "string"),
                    ],
                ),
            ),
            cmd(
                "folder_create",
                "Create",
                RiskTier::Write,
                Reversibility::Reversible,
                false,
                schema(
                    &["name"],
                    &[
                        ("folder_id", "string"),
                        ("name", "string"),
                        ("sort_order", "integer"),
                    ],
                ),
            ),
            cmd(
                "folder_list",
                "List",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
                true,
                schema(&[], &[]),
            ),
            cmd(
                "folder_rename",
                "Rename",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(
                    &["folder_id", "name"],
                    &[("folder_id", "string"), ("name", "string")],
                ),
            ),
            cmd(
                "folder_delete",
                "Delete",
                RiskTier::Write,
                Reversibility::Compensatable,
                false,
                schema(&["folder_id"], &[("folder_id", "string")]),
            ),
            cmd(
                "box_register",
                "Add",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(
                    &["host_id", "transport"],
                    &[
                        ("host_id", "string"),
                        ("transport", "string"),
                        ("ssh_target", "string"),
                    ],
                ),
            ),
            cmd(
                "box_status",
                "Status",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
                true,
                schema(&[], &[]),
            ),
            cmd(
                "box_wake",
                "Wake",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(&[], &[]),
            ),
            cmd(
                "box_probe",
                "Probe",
                RiskTier::Write,
                Reversibility::Reversible,
                false,
                schema(
                    &["host_id", "ok"],
                    &[
                        ("host_id", "string"),
                        ("ok", "boolean"),
                        ("error", "string"),
                    ],
                ),
            ),
            cmd(
                "reconnect",
                "Reconnect",
                RiskTier::Write,
                Reversibility::Reversible,
                true,
                schema(&["host_id"], &[("host_id", "string")]),
            ),
            cmd(
                "artifact_list",
                "List",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
                true,
                schema(&[], &[("session_id", "string")]),
            ),
            cmd(
                "artifact_open",
                "Open",
                RiskTier::Write,
                Reversibility::Irreversible,
                false,
                schema(&["path"], &[("path", "string")]),
            ),
            cmd(
                "artifact_pull",
                "Pull",
                RiskTier::ReadOnly,
                Reversibility::Reversible,
                true,
                schema(
                    &["artifact"],
                    &[("artifact", "object"), ("ssh_target", "string")],
                ),
            ),
            cmd(
                "file_push",
                "Push",
                RiskTier::Write,
                Reversibility::Reversible,
                false,
                schema(
                    &["host_id", "local_path"],
                    &[
                        ("host_id", "string"),
                        ("local_path", "string"),
                        ("remote_dest", "string"),
                        ("ssh_target", "string"),
                    ],
                ),
            ),
            cmd(
                "auth_handoff",
                "Handoff",
                RiskTier::Write,
                Reversibility::Compensatable,
                false,
                schema(
                    &["provider", "target_profile"],
                    &[
                        ("provider", "string"),
                        ("target_profile", "string"),
                        ("tier", "string"),
                    ],
                ),
            ),
        ],
        events: vec![
            EventSpec {
                topic: "ptyd.session.changed".to_owned(),
                description: "Session".to_owned(),
                payload_schema: None,
                extra: Map::new(),
            },
            EventSpec {
                topic: "ptyd.folder.changed".to_owned(),
                description: "Folder".to_owned(),
                payload_schema: None,
                extra: Map::new(),
            },
            EventSpec {
                topic: "ptyd.link.changed".to_owned(),
                description: "Link".to_owned(),
                payload_schema: None,
                extra: Map::new(),
            },
            EventSpec {
                topic: "ptyd.helper.approval_required".to_owned(),
                description: "Approval".to_owned(),
                payload_schema: None,
                extra: Map::new(),
            },
        ],
        surfaces: Vec::new(),
        macro_layers: Vec::new(),
        extra: Map::new(),
    };
    for cmd in &mut manifest.commands {
        if cmd.name == "ptyd.helper" {
            cmd.extra
                .insert("forward_caller_pid".into(), Value::Bool(true));
        }
        if cmd.name == "ptyd.session_send" {
            cmd.extra.insert(
                "redact_args".into(),
                Value::Array(vec![Value::String("input".into())]),
            );
        }
    }
    manifest
}

/// Precomputed O(N) lookup tables for a single [`PtydService::list_sessions`] call so
/// per-session view construction never repeats SQL queries, `foreground_process_name()`, or
/// `fs::canonicalize()` across sibling sessions.
struct SessionViewBatchContext {
    home_dir: Option<PathBuf>,
    codex_home: Option<PathBuf>,
    claude_dir: Option<PathBuf>,
    now_unix_ms: u64,
    fg_procs: HashMap<String, Option<String>>,
    canonical_cwds: HashMap<String, PathBuf>,
    shared_cwd_counts: HashMap<(&'static str, PathBuf), usize>,
}

/// Tracks explicit CWD ownership for a live local session so `PROC_PIDVNODEPATHINFO`
/// polling respects terminal OSC 7 and explicit `ptyd.session_set_cwd` calls.
enum CwdOwnership {
    Osc7,
    ExplicitBaseline(PathBuf),
}

/// Live dynamic terminal title / active command metadata captured from OSC 0/2, OSC 7501,
/// and OSC 133 without ever overwriting persisted `SessionRecord.title`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DynamicTitleState {
    terminal_title: Option<String>,
    program_title: Option<String>,
    active_command: Option<String>,
}

impl DynamicTitleState {
    fn effective_title(&self) -> Option<&str> {
        self.program_title
            .as_deref()
            .or(self.terminal_title.as_deref())
            .or(self.active_command.as_deref())
    }

    const fn is_empty(&self) -> bool {
        self.terminal_title.is_none()
            && self.program_title.is_none()
            && self.active_command.is_none()
    }
}

/// Core stateful `owo-ptyd` service owning `ptyd.db`, live PTY child processes, multi-box
/// `link_state` tracker, `ArtifactPuller`, bounded PTY log channel, and Tier 2/3 auth handoff.
pub struct PtydService {
    config: PtydConfig,
    store: PtydStore,
    helpers: crate::helper::Helpers,
    live_ptys: HashMap<String, LivePtySession>,
    io_pool: Arc<PtyIoPool>,
    spawn_configs: HashMap<String, PtySpawnConfig>,
    local_hostname: String,
    cwd_ownership: HashMap<String, CwdOwnership>,
    dynamic_titles: HashMap<String, DynamicTitleState>,
    pinned_titles: HashSet<String>,
    telemetry: HashMap<String, SessionTelemetry>,
    exited_telemetry_cleared: HashSet<String>,
    telemetry_tx: SyncSender<PtyTelemetryEvent>,
    telemetry_rx: Option<Receiver<PtyTelemetryEvent>>,
    telemetry_queue: Arc<Mutex<VecDeque<PtyTelemetryEvent>>>,
    telemetry_dirty_since: Option<Instant>,
    telemetry_last_published_at: Option<Instant>,
    telemetry_immediate_pending: bool,
    ever_published_usage: bool,
    dirty_sizes: HashMap<String, (u16, u16)>,
    dirty_sizes_first_at: Option<Instant>,
    dirty_sizes_last_at: Option<Instant>,
    boxes: BoxLinkTracker,
    puller: ArtifactPuller,
    log_tx: SyncSender<PtyLogChunk>,
    log_rx: Arc<Mutex<Receiver<PtyLogChunk>>>,
    has_custom_workspace_resolver: bool,
    tcc_gate: TccScopeGate,
}

impl PtydService {
    /// Configure a process-local helper search path without changing the environment.
    pub fn set_helper_search_path(&mut self, path: std::ffi::OsString) {
        self.helpers.search = Some(path);
    }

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
                let _ =
                    boxes.register_restored_box(&rec.host_id, transport, rec.ssh_target.clone());
            }
        }

        let puller = ArtifactPuller::new(
            config.artifact_cache_dir.clone(),
            config.ssh_control_dir.clone(),
            Arc::clone(&config.command_runner),
        );
        let cap = config.log_queue_capacity.max(1);
        let (log_tx, log_rx) = mpsc::sync_channel(cap);
        let (telemetry_tx, telemetry_rx) = mpsc::sync_channel(cap);
        let io_pool = PtyIoPool::with_default_shards()?;
        Ok(Self {
            config,
            store,
            helpers: Default::default(),
            live_ptys: HashMap::new(),
            io_pool,
            spawn_configs: HashMap::new(),
            local_hostname: local_hostname(),
            cwd_ownership: HashMap::new(),
            dynamic_titles: HashMap::new(),
            pinned_titles: HashSet::new(),
            telemetry: HashMap::new(),
            exited_telemetry_cleared: HashSet::new(),
            telemetry_tx,
            telemetry_rx: Some(telemetry_rx),
            telemetry_queue: Arc::new(Mutex::new(VecDeque::new())),
            telemetry_dirty_since: None,
            telemetry_last_published_at: None,
            telemetry_immediate_pending: false,
            ever_published_usage: false,
            dirty_sizes: HashMap::new(),
            dirty_sizes_first_at: None,
            dirty_sizes_last_at: None,
            boxes,
            puller,
            log_tx,
            log_rx: Arc::new(Mutex::new(log_rx)),
            has_custom_workspace_resolver: false,
            tcc_gate: TccScopeGate::new(),
        })
    }

    /// Returns a read-only reference to the per-scope macOS TCC circuit breaker.
    #[must_use]
    pub fn tcc_gate(&self) -> &TccScopeGate {
        &self.tcc_gate
    }

    /// Returns a mutable reference to the per-scope macOS TCC circuit breaker.
    pub fn tcc_gate_mut(&mut self) -> &mut TccScopeGate {
        &mut self.tcc_gate
    }

    /// Synchronizes `ptyd`'s [`TccScopeGate`] from an `auth:permissions.local` `StateTable` payload.
    /// Requires `dev.owo.ptyd` affirmatively audited with `dr_stable == true` and zero unstable
    /// Mux/bare-daemon DR rows.
    pub fn sync_tcc_from_permissions_payload(&mut self, payload: &Map<String, Value>) {
        let mut any_unstable = payload
            .get("bare_daemon_warnings")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty());
        let mut own_verified_stable = false;
        let mut scopes: BTreeMap<TccProtectedFolder, (TccScopePermission, bool)> = BTreeMap::new();

        if let Some(items) = payload.get("items").and_then(Value::as_array) {
            for obj in items.iter().filter_map(Value::as_object) {
                let bid = obj
                    .get("bundle_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let id = obj
                    .get("id")
                    .or_else(|| obj.get("permission"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let dr_stable = obj.get("dr_stable").and_then(Value::as_bool);
                let has_fp = obj
                    .get("dr_fingerprint")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                let is_unstable = dr_stable == Some(false) && (has_fp || id == "code_signing");
                if is_unstable
                    && matches!(
                        bid,
                        "dev.owo.ptyd"
                            | "dev.owo.mux"
                            | "dev.owo.authd"
                            | "dev.owo.auth-probe"
                            | "dev.owo.owod"
                            | "dev.owo.buddyd"
                            | "dev.owo.hw-broker"
                            | "dev.owo.stats"
                            | "dev.owo.ssh-bridge"
                            | "dev.owo.updater"
                    )
                {
                    any_unstable = true;
                }
                if bid == "dev.owo.ptyd" && dr_stable == Some(true) {
                    own_verified_stable = true;
                }
                if matches!(bid, "dev.owo.ptyd" | "dev.owo.mux" | "dev.owo.authd") {
                    if let Some(folder) = TccProtectedFolder::from_permission_slug(id) {
                        let status = obj
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        let latched = status != "granted"
                            && (obj.get("latched").and_then(Value::as_bool).unwrap_or(false)
                                || matches!(status, "latched" | "paused"));
                        let perm = TccScopePermission::parse_status(status);
                        let next =
                            aggregate_scope_permission(scopes.get(&folder).copied(), perm, latched);
                        scopes.insert(folder, next);
                    }
                }
            }
        }

        for arr_key in ["latched_folders", "paused_scopes"] {
            if let Some(entries) = payload.get(arr_key).and_then(Value::as_array) {
                for entry in entries {
                    let slug = match entry {
                        Value::String(s) => s.as_str(),
                        Value::Object(m) => m
                            .get("permission")
                            .or_else(|| m.get("id"))
                            .or_else(|| m.get("folder"))
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                        _ => "",
                    };
                    if let Some(folder) = TccProtectedFolder::from_permission_slug(slug) {
                        let next = aggregate_scope_permission(
                            scopes.get(&folder).copied(),
                            TccScopePermission::Unknown,
                            true,
                        );
                        scopes.insert(folder, next);
                    }
                }
            }
        }

        let dr_state = if any_unstable {
            TccDrState::Unstable
        } else if own_verified_stable {
            TccDrState::Stable
        } else {
            TccDrState::Unaudited
        };
        self.tcc_gate.apply_permission_snapshot(dr_state, &scopes);
        // When permissions.local reports an explicit Granted (not latched) under healthy DR,
        // release any prior local EPERM latch for that folder so artifact scans resume cleanly.
        if dr_state == TccDrState::Stable {
            for (&folder, &(perm, latched)) in &scopes {
                if perm == TccScopePermission::Granted && !latched {
                    let _ = self.tcc_gate.unlock_scope(folder);
                    self.tcc_gate
                        .set_scope_permission(folder, TccScopePermission::Granted);
                }
            }
        }
    }

    /// Replaces the late [`WorkspaceResolver`] used when `session_create` receives a
    /// `<host>:<workspace>[/<rel>]` logical `cwd`.
    pub fn set_workspace_resolver(&mut self, resolver: Arc<dyn WorkspaceResolver>) {
        self.config.workspace_resolver = resolver;
        self.has_custom_workspace_resolver = true;
    }

    /// Replaces the [`AuthRefResolver`] used to query metadata-only `auth.resolve_ref`.
    pub fn set_auth_ref_resolver(&mut self, resolver: Arc<dyn AuthRefResolver>) {
        self.config.auth_ref_resolver = resolver;
    }

    /// Returns the non-secret cached `PtySpawnConfig::env` slice for `session_id` (read-only audit seam).
    #[must_use]
    pub fn cached_spawn_env(&self, session_id: &str) -> Option<&[(String, String)]> {
        self.spawn_configs
            .get(session_id.trim())
            .map(|cfg| cfg.env.as_slice())
    }

    /// Resolves metadata-only `auth.resolve_ref` references and loads Keychain items directly
    /// in-process into a zeroizing [`EphemeralSecretEnv`] bundle.
    ///
    /// - Explicit `bindings` (non-empty) are fail-closed: every bound provider must resolve,
    ///   match the requested `(host_id, provider, profile)`, and any declared `keychain_ref`
    ///   must exist in the Keychain backend.
    /// - Legacy single-provider sessions (empty `bindings` with `legacy_provider`) resolve
    ///   best-effort when `auth.resolve_ref` is unavailable/not-found, while still failing
    ///   closed on any security/validation error in a returned reference.
    fn resolve_spawn_auth_bundle(
        &self,
        host_id: &str,
        bindings: &[AuthBinding],
        legacy_provider: Option<&str>,
        legacy_profile: Option<&str>,
    ) -> Result<(Vec<(String, String)>, EphemeralSecretEnv), PtydError> {
        let mut non_secret_env: Vec<(String, String)> = Vec::new();
        let mut secrets = EphemeralSecretEnv::new();

        if !bindings.is_empty() {
            for binding in bindings {
                let target = AuthRefTarget {
                    host_id,
                    provider: &binding.provider,
                    profile: binding.profile.as_deref(),
                };
                let resolved = self.config.auth_ref_resolver.resolve_ref(
                    target.host_id,
                    target.provider,
                    target.profile,
                )?;
                self.collect_resolved_auth_ref(
                    target,
                    &resolved,
                    true,
                    &mut non_secret_env,
                    &mut secrets,
                )?;
            }
            return Ok((non_secret_env, secrets));
        }

        if let Some(prov) = legacy_provider {
            if !self.config.auth_ref_resolver.is_unconfigured() {
                let target = AuthRefTarget {
                    host_id,
                    provider: prov,
                    profile: legacy_profile,
                };
                if let Ok(resolved) = self.config.auth_ref_resolver.resolve_ref(
                    target.host_id,
                    target.provider,
                    target.profile,
                ) {
                    self.collect_resolved_auth_ref(
                        target,
                        &resolved,
                        false,
                        &mut non_secret_env,
                        &mut secrets,
                    )?;
                }
            }
        }

        Ok((non_secret_env, secrets))
    }

    fn collect_resolved_auth_ref(
        &self,
        target: AuthRefTarget<'_>,
        resolved: &ResolvedAuthRef,
        fail_closed: bool,
        non_secret_env: &mut Vec<(String, String)>,
        secrets: &mut EphemeralSecretEnv,
    ) -> Result<(), PtydError> {
        let verified_ref = ValidateResolvedAuthRef::validate_for(
            resolved,
            target.host_id,
            target.provider,
            target.profile,
        )?;
        for (env_name, env_val) in &resolved.non_secret_env {
            non_secret_env.retain(|(existing, _)| existing != env_name);
            non_secret_env.push((env_name.clone(), env_val.clone()));
        }
        if let Some(kref) = verified_ref {
            match self.config.keychain.load_credential(&kref)? {
                Some(cred_blob) => secrets.push(resolved.env_var.clone(), cred_blob),
                None if fail_closed => {
                    return Err(PtydError::MultiBox(MultiBoxError::AuthHandoffFailed(
                        format!(
                            "Keychain item missing for provider '{}' profile '{}'",
                            resolved.provider, resolved.profile
                        ),
                    )));
                }
                None => {}
            }
        }
        Ok(())
    }

    fn take_log_receiver_for_daemon(&mut self) -> Result<Receiver<PtyLogChunk>, PtydError> {
        let (_tx, empty_rx) = mpsc::sync_channel(1);
        let prev = std::mem::replace(&mut self.log_rx, Arc::new(Mutex::new(empty_rx)));
        match Arc::try_unwrap(prev) {
            Ok(mutex) => Ok(match mutex.into_inner() {
                Ok(rx) => rx,
                Err(poisoned) => poisoned.into_inner(),
            }),
            Err(shared) => {
                self.log_rx = shared;
                Err(PtydError::InvalidParams(
                    "cannot start PtydDaemon while log_receiver() handle is still held".into(),
                ))
            }
        }
    }

    fn take_telemetry_receiver_for_daemon(&mut self) -> Option<Receiver<PtyTelemetryEvent>> {
        self.telemetry_rx.take()
    }

    /// Shared receiver for non-blocking semantic PTY lifecycle/activity events (`kind = "event"`).
    #[must_use]
    pub fn log_receiver(&self) -> Arc<Mutex<Receiver<PtyLogChunk>>> {
        Arc::clone(&self.log_rx)
    }

    /// Drains up to `max_items` pending edge-scrubbed PTY log chunks without blocking.
    #[must_use]
    pub fn drain_pty_logs(&self, max_items: usize) -> Vec<PtyLogChunk> {
        let mut out = Vec::new();
        if let Ok(rx) = self.log_rx.lock() {
            for _ in 0..max_items {
                match rx.try_recv() {
                    Ok(chunk) => out.push(chunk),
                    Err(_) => break,
                }
            }
        }
        out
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
    pub fn create_session(
        &mut self,
        mut params: CreateSessionParams,
    ) -> Result<SessionView, PtydError> {
        let requested_role = params
            .session_role
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(SESSION_ROLE_PRIMARY)
            .to_owned();
        if let Some(session_id) = params
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(existing) = self.store.get_session(session_id)? {
                if existing.session_role == SESSION_ROLE_CONTEXTUAL
                    && requested_role.eq_ignore_ascii_case(SESSION_ROLE_PRIMARY)
                {
                    self.store.promote_session(session_id)?;
                    return self.session_view(session_id);
                }
            }
        }
        let mut contextual_launch_args: Option<Vec<String>> = None;
        if requested_role.eq_ignore_ascii_case(SESSION_ROLE_CONTEXTUAL) {
            let context_key = params
                .context_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    PtydError::InvalidParams(
                        "contextual session_create requires context_key".into(),
                    )
                })?
                .to_owned();
            params.context_key = Some(context_key.clone());
            if let Some(existing) = self.store.find_live_contextual_session(&context_key)? {
                return self.session_view(&existing.session_id);
            }
            contextual_launch_args = Some(self.prepare_contextual_launch(&mut params)?);
        }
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
            let target = params.ssh_target.clone().unwrap_or_else(|| host_id.clone());
            let control_dir = ensure_hardened_dir(&self.config.ssh_control_dir)?;
            let ssh_args = build_ssh_session_args(&target, &control_dir.join("%C"), None)?;
            ("ssh".to_owned(), ssh_args)
        } else if transport == TransportKind::Ssm
            && params.program == "/bin/sh"
            && params.args.is_empty()
        {
            let target = params.ssh_target.clone().unwrap_or_else(|| host_id.clone());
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

        // Parse logical `<host>:<workspace>[/<rel>]` URIs early (failing closed on `..` or
        // invalid syntax) while keeping the logical URI in `ptyd.db` and resolving the raw OS
        // path late right before `LivePtySession::spawn`.
        let (mut stored_cwd, parsed_workspace_uri) = match params.cwd.as_deref() {
            Some(raw_cwd) if raw_cwd.contains(':') && !raw_cwd.starts_with('/') => {
                let parsed = parse_workspace_uri(raw_cwd)?;
                (Some(parsed.canonical()), Some(parsed))
            }
            other => (other.map(str::to_owned), None),
        };

        let mut resolved_spawn_cwd = match (&parsed_workspace_uri, &stored_cwd, params.spawn_pty) {
            (Some(uri), _, true) => {
                Some(self.config.workspace_resolver.resolve_workspace_uri(uri)?)
            }
            (None, Some(path_str), true) => Some(PathBuf::from(path_str)),
            _ => None,
        };
        if requested_role.eq_ignore_ascii_case(SESSION_ROLE_CONTEXTUAL) {
            let safe_key =
                sanitize_context_key(params.context_key.as_deref().unwrap_or("contextual"));
            let home_dir = std::env::var_os("HOME");
            let needs_isolated_cwd = if is_print_context_key(&safe_key) {
                true
            } else if let Some(ref resolved) = resolved_spawn_cwd {
                path_resolves_to_home(&resolved.to_string_lossy(), home_dir.as_deref())
            } else if let Some(ref uri) = parsed_workspace_uri {
                // Resolve logical URIs even when `spawn_pty == false` so a URI targeting `$HOME`
                // cannot persist into `ptyd.db` and later respawn inside `$HOME`.
                let resolved = self.config.workspace_resolver.resolve_workspace_uri(uri)?;
                path_resolves_to_home(&resolved.to_string_lossy(), home_dir.as_deref())
            } else {
                stored_cwd
                    .as_deref()
                    .is_none_or(|cwd| path_resolves_to_home(cwd, home_dir.as_deref()))
            };
            if needs_isolated_cwd {
                let ctx_dir = self.ensure_contextual_cwd()?;
                stored_cwd = Some(ctx_dir.to_string_lossy().into_owned());
                if params.spawn_pty {
                    resolved_spawn_cwd = Some(ctx_dir);
                }
            }
        }

        let persisted_ssh_target = params.ssh_target.clone().or_else(|| {
            if transport == TransportKind::Local {
                None
            } else {
                self.boxes.get(&host_id).and_then(|b| b.ssh_target)
            }
        });
        let validated_bindings = validate_auth_bindings(&params.auth_bindings)?;
        let ephemeral_auth = if params.spawn_pty {
            Some(self.resolve_spawn_auth_bundle(
                &host_id,
                &validated_bindings,
                params.provider.as_deref(),
                params.auth_profile.as_deref(),
            )?)
        } else {
            None
        };

        let record = match self.store.create_session(&NewSessionRecord {
            session_id: raw_session_id,
            title: params.title,
            folder_id: params.folder_id,
            host_id,
            transport: transport.as_str().to_owned(),
            command: cmd_str,
            cwd: stored_cwd,
            cols: params.cols,
            rows: params.rows,
            provider: params.provider,
            auth_profile: params.auth_profile,
            agent_kind: params.agent_kind,
            auth_bindings: validated_bindings,
            ssh_target: persisted_ssh_target,
            program: Some(program.clone()),
            args: Some(args.clone()),
            session_role: params
                .session_role
                .clone()
                .unwrap_or_else(|| SESSION_ROLE_PRIMARY.to_owned()),
            context_key: params.context_key.clone(),
            context_agent: params.context_agent.clone(),
            context_effort: params.context_effort.clone(),
        }) {
            Ok(record) => record,
            Err(err) => {
                if requested_role.eq_ignore_ascii_case(SESSION_ROLE_CONTEXTUAL) {
                    if let Some(key) = params.context_key.as_deref() {
                        if let Some(existing) = self.store.find_live_contextual_session(key)? {
                            return self.session_view(&existing.session_id);
                        }
                    }
                }
                return Err(err.into());
            }
        };
        // Always key live maps and views by the canonical trimmed `record.session_id`.
        let canonical_id = record.session_id.clone();

        if let Some((ephemeral_non_secret, ephemeral_secrets)) = ephemeral_auth {
            let spawn_cfg = PtySpawnConfig {
                program,
                args: contextual_launch_args.unwrap_or(args),
                cwd: resolved_spawn_cwd,
                env: params.env,
                cols: record.cols,
                rows: record.rows,
                max_ring_bytes: self.config.max_ring_bytes,
                max_ring_lines: self.config.max_ring_lines,
                initial_scrollback: Vec::new(),
            };
            match LivePtySession::spawn_with_sinks_and_ephemeral_env_in_pool(
                Arc::clone(&self.io_pool),
                canonical_id.clone(),
                &spawn_cfg,
                &ephemeral_non_secret,
                ephemeral_secrets,
                Some(self.log_tx.clone()),
                Some(self.telemetry_tx.clone()),
            ) {
                Ok(live) => {
                    self.live_ptys.insert(canonical_id.clone(), live);
                    self.spawn_configs.insert(canonical_id.clone(), spawn_cfg);
                    self.exited_telemetry_cleared.remove(&canonical_id);
                    self.cwd_ownership.remove(&canonical_id);
                    self.dynamic_titles.remove(&canonical_id);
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

    fn is_trusted_search_dir(dir: &Path) -> bool {
        if !dir.is_absolute()
            || dir
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            return false;
        }
        let s = dir.to_string_lossy();
        if s.is_empty() || s.chars().any(|c| c == '\0' || c.is_control()) {
            return false;
        }
        let Ok(meta) = std::fs::symlink_metadata(dir) else {
            return false;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let mode = meta.permissions().mode();
            let euid = owo_ctl::transport::current_euid();
            // Reject world-writable directories and directories owned by another non-root user.
            if (mode & 0o002) != 0 || (meta.uid() != 0 && meta.uid() != euid) {
                return false;
            }
        }
        true
    }

    fn collect_trusted_search_dirs(
        path_var: Option<&std::ffi::OsStr>,
        brew_prefix: Option<&std::ffi::OsStr>,
        exe_parent: Option<&Path>,
        home_dir: Option<&std::ffi::OsStr>,
    ) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut push_trusted = |dir: PathBuf| {
            if Self::is_trusted_search_dir(&dir) && !dirs.contains(&dir) {
                dirs.push(dir);
            }
        };
        if let Some(raw_path) = path_var {
            for dir in std::env::split_paths(raw_path) {
                push_trusted(dir);
            }
        }
        if let Some(brew) = brew_prefix.map(PathBuf::from) {
            push_trusted(brew.join("bin"));
        }
        if let Some(parent) = exe_parent {
            push_trusted(parent.to_path_buf());
        }
        if let Some(home) = home_dir.map(PathBuf::from) {
            push_trusted(home.join(".local/bin"));
        }
        push_trusted(PathBuf::from("/usr/local/bin"));
        for sys in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
            push_trusted(PathBuf::from(sys));
        }
        dirs
    }

    fn contextual_search_path(&self) -> Option<std::ffi::OsString> {
        if let Some(ref explicit) = self.helpers.search {
            let trusted: Vec<PathBuf> = std::env::split_paths(explicit)
                .filter(|dir| Self::is_trusted_search_dir(dir))
                .collect();
            return std::env::join_paths(trusted).ok();
        }
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let dirs = Self::collect_trusted_search_dirs(
            std::env::var_os("PATH").as_deref(),
            std::env::var_os("HOMEBREW_PREFIX").as_deref(),
            exe_dir.as_deref(),
            std::env::var_os("HOME").as_deref(),
        );
        std::env::join_paths(dirs).ok()
    }

    fn contextual_child_path(&self, resolved_dir: Option<&Path>) -> Option<String> {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let mut dirs = Self::collect_trusted_search_dirs(
            std::env::var_os("PATH").as_deref(),
            std::env::var_os("HOMEBREW_PREFIX").as_deref(),
            exe_dir.as_deref(),
            std::env::var_os("HOME").as_deref(),
        );
        if let Some(extra) = resolved_dir {
            let p = extra.to_path_buf();
            if p.is_absolute()
                && !p.components().any(|c| matches!(c, Component::ParentDir))
                && !dirs.contains(&p)
            {
                dirs.insert(0, p);
            }
        }
        std::env::join_paths(dirs)
            .ok()
            .map(|os| os.to_string_lossy().into_owned())
    }

    fn ensure_contextual_cwd(&self) -> Result<PathBuf, PtydError> {
        owo_ctl::sqlite_fs::ensure_dir_0700(&self.config.artifact_home)?;
        let ctx_dir = self.config.artifact_home.join("context");
        owo_ctl::sqlite_fs::ensure_dir_0700(&ctx_dir)?;
        Ok(ctx_dir)
    }

    fn prepare_contextual_launch(
        &self,
        params: &mut CreateSessionParams,
    ) -> Result<Vec<String>, PtydError> {
        let registry = AgentRegistry::load_from_owo_home(&self.config.artifact_home);
        let raw_pref = params
            .context_agent
            .as_deref()
            .or(params.agent_kind.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if raw_pref.is_some_and(|s| s.eq_ignore_ascii_case("off")) {
            return Err(PtydError::InvalidParams(
                "context_agent is set to 'off'".into(),
            ));
        }
        let safe_key = sanitize_context_key(params.context_key.as_deref().unwrap_or("contextual"));
        if is_print_context_key(&safe_key) {
            // Clear caller cwd so print:* never resolves an unrelated workspace URI.
            params.cwd = None;
        }
        let validated_briefing = params
            .briefing
            .as_deref()
            .map(|raw| ContextBriefing::new(&safe_key, raw))
            .filter(|b| !b.text.trim().is_empty() && !b.contains_raw_secret());

        let force_shell = raw_pref.is_some_and(|s| s.eq_ignore_ascii_case("shell"));
        let auto_mode = raw_pref.is_none_or(|s| {
            s.eq_ignore_ascii_case("auto") || s.eq_ignore_ascii_case("buddy")
        });
        let effort = params
            .context_effort
            .as_deref()
            .and_then(EffortLevel::parse)
            .unwrap_or(DEFAULT_CONTEXT_AGENT_EFFORT);
        let search_path = self.contextual_search_path();
        let try_manifest = |id: &str| -> Option<(PathBuf, Vec<String>, Vec<String>, String)> {
            let (program, persisted_args, launch_args, agent_id) =
                if let Some(manifest) = registry.get(id) {
                    let (prog, base_argv) = build_contextual_agent_argv(manifest, effort, None);
                    let (_, full_argv) =
                        build_contextual_agent_argv(manifest, effort, validated_briefing.as_ref());
                    (prog, base_argv, full_argv, manifest.id.clone())
                } else {
                    let kind = HelperAgentKind::parse_cli(id)?;
                    (
                        kind.program().to_owned(),
                        Vec::new(),
                        Vec::new(),
                        kind.program().to_owned(),
                    )
                };
            let resolved = find_executable_in_path(&program, search_path.as_deref())?;
            Some((resolved, persisted_args, launch_args, agent_id))
        };
        let resolved_launch = if force_shell {
            None
        } else if auto_mode {
            HelperAgentKind::CLI_AUTO_ORDER
                .into_iter()
                .find_map(|kind| try_manifest(kind.program()))
        } else {
            raw_pref.and_then(try_manifest)
        };
        let resolved_parent = resolved_launch
            .as_ref()
            .and_then(|(p, _, _, _)| p.parent().map(Path::to_path_buf));
        let launch_args = if let Some((program, persisted_args, launch_args, agent_id)) =
            resolved_launch
        {
            params.program = program.to_string_lossy().into_owned();
            params.args = persisted_args;
            params.agent_kind = Some(agent_id.clone());
            params.context_agent = Some(agent_id);
            params.context_effort = Some(effort.as_str().to_owned());
            launch_args
        } else {
            let fallback_label = if auto_mode || force_shell {
                "shell".to_owned()
            } else {
                raw_pref.unwrap_or("shell").to_owned()
            };
            params.program = "/bin/sh".to_owned();
            params.args = Vec::new();
            params.agent_kind = Some("shell".to_owned());
            params.context_agent = Some(fallback_label);
            params.context_effort = Some(effort.as_str().to_owned());
            Vec::new()
        };
        params
            .env
            .retain(|(k, _)| k != "OWO_CONTEXT_KEY" && k != "OWO_CONTEXT_BRIEFING");
        params
            .env
            .push(("OWO_CONTEXT_KEY".to_owned(), safe_key));
        if let Some(briefing) = validated_briefing {
            params
                .env
                .push(("OWO_CONTEXT_BRIEFING".to_owned(), briefing.text));
        } else if std::env::var_os("OWO_CONTEXT_BRIEFING").is_some() {
            params
                .env
                .push(("OWO_CONTEXT_BRIEFING".to_owned(), String::new()));
        }
        if !params.env.iter().any(|(k, _)| k == "PATH") {
            if let Some(child_path) = self.contextual_child_path(resolved_parent.as_deref()) {
                params.env.push(("PATH".to_owned(), child_path));
            }
        }
        params.session_role = Some(SESSION_ROLE_CONTEXTUAL.to_owned());
        Ok(launch_args)
    }

    fn effective_program_args(&self, record: &SessionRecord) -> (String, Vec<String>) {
        if let Some(cfg) = self.spawn_configs.get(&record.session_id) {
            (cfg.program.clone(), cfg.args.clone())
        } else if let Some(ref prog) = record.program {
            (prog.clone(), record.args.clone().unwrap_or_default())
        } else {
            split_command_line(&record.command)
        }
    }

    fn precompute_session_view_batch(
        &self,
        rows: &[(SessionRecord, usize)],
    ) -> SessionViewBatchContext {
        let mut fg_procs = HashMap::with_capacity(self.live_ptys.len());
        let mut canonical_cwds: HashMap<String, PathBuf> = HashMap::new();
        let mut shared_cwd_counts: HashMap<(&'static str, PathBuf), usize> = HashMap::new();

        for (rec, _) in rows {
            let Some(pty) = self.live_ptys.get(&rec.session_id) else {
                continue;
            };
            let (program, args) = self.effective_program_args(rec);
            let fg_proc = pty.foreground_process_name();
            let profile = detect_agent_profile(&program, &args, fg_proc.as_deref());
            if profile.capabilities().supports_ctx {
                if let Some(raw_cwd) = rec.cwd.as_deref() {
                    let canon = canonical_cwds
                        .entry(raw_cwd.to_owned())
                        .or_insert_with(|| {
                            let path = PathBuf::from(raw_cwd);
                            std::fs::canonicalize(&path).unwrap_or(path)
                        })
                        .clone();
                    *shared_cwd_counts.entry((profile.id(), canon)).or_insert(0) += 1;
                }
            }
            fg_procs.insert(rec.session_id.clone(), fg_proc);
        }

        SessionViewBatchContext {
            home_dir: std::env::var_os("HOME").map(PathBuf::from),
            codex_home: std::env::var_os("CODEX_HOME").map(PathBuf::from),
            claude_dir: std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from),
            now_unix_ms: crate::db::now_unix_ms(),
            fg_procs,
            canonical_cwds,
            shared_cwd_counts,
        }
    }

    fn build_session_view(
        &mut self,
        mut record: SessionRecord,
        saved_scrollback_len: usize,
        registry: &AgentRegistry,
        batch: Option<&SessionViewBatchContext>,
    ) -> Result<SessionView, PtydError> {
        if let Some(&(cols, rows)) = self.dirty_sizes.get(&record.session_id) {
            record.cols = cols;
            record.rows = rows;
        }
        let link_state = self
            .boxes
            .get(&record.host_id)
            .map_or(LinkState::Connected, |b| b.link_state);
        let (program, args) = self.effective_program_args(&record);
        let explicit_telemetry = self.telemetry.get(&record.session_id).cloned();
        if let Some(pty) = self.live_ptys.get(&record.session_id) {
            let metrics = pty.metrics()?;
            let fg_proc = match batch {
                Some(ctx) => ctx.fg_procs.get(&record.session_id).cloned().flatten(),
                None => pty.foreground_process_name(),
            };
            let profile = detect_agent_profile(&program, &args, fg_proc.as_deref());
            let mut agent_profile = resolve_agent_profile(
                profile.id(),
                &program,
                &args,
                fg_proc.as_deref(),
                record.agent_kind.as_deref().or(record.provider.as_deref()),
                registry,
            );
            apply_explicit_agent_profile(&mut agent_profile, explicit_telemetry.as_ref());
            let (ctx_pct, telemetry_source) = if let Some(ref explicit) = explicit_telemetry {
                (explicit.effective_ctx_pct(), Some(explicit.source))
            } else if metrics.alive && profile.capabilities().supports_ctx {
                let layer_a = pty.scrollback_tail(6).ok().and_then(|raw| {
                    parse_ctx_pct_for_profile(profile.id(), &String::from_utf8_lossy(&raw))
                });
                if let Some(pct) = layer_a {
                    (Some(pct), Some(TelemetrySource::LegacyLayerA))
                } else {
                    let owned_batch;
                    let ctx = match batch {
                        Some(ctx) => ctx,
                        None => {
                            let rows = self.store.list_sessions_with_scrollback_len()?;
                            owned_batch = self.precompute_session_view_batch(&rows);
                            &owned_batch
                        }
                    };
                    let cwd_path = record.cwd.as_deref().map(PathBuf::from);
                    let shared_cwd_ambiguous = record
                        .cwd
                        .as_deref()
                        .and_then(|raw| ctx.canonical_cwds.get(raw))
                        .is_some_and(|canon| {
                            ctx.shared_cwd_counts
                                .get(&(profile.id(), canon.clone()))
                                .copied()
                                .unwrap_or(0)
                                > 1
                        });
                    let agent_start_time = std::time::UNIX_EPOCH
                        .checked_add(std::time::Duration::from_millis(record.created_ts_ms));
                    let probe = LocalSessionProbe {
                        cwd: cwd_path.as_deref(),
                        fg_args: &args,
                        home_dir: ctx.home_dir.as_deref(),
                        codex_home: ctx.codex_home.as_deref(),
                        claude_config_dir: ctx.claude_dir.as_deref(),
                        now_unix_ms: ctx.now_unix_ms,
                        agent_start_time,
                        open_paths: &[],
                        shared_cwd_ambiguous,
                    };
                    match probe_local_ctx_for_profile(profile.id(), &probe) {
                        Some(r) => (Some(r.ctx_pct), Some(TelemetrySource::LegacyLayerB)),
                        None => (None, None),
                    }
                }
            } else {
                (None, None)
            };
            let title_state = self.dynamic_titles.get(&record.session_id);
            let dynamic_title = title_state
                .and_then(DynamicTitleState::effective_title)
                .map(str::to_owned);
            let active_command = title_state.and_then(|s| s.active_command.clone());
            let title_pinned = self.pinned_titles.contains(&record.session_id);
            Ok(SessionView {
                session: record,
                live: metrics.alive,
                child_pid: Some(metrics.child_pid),
                link_state,
                ring_bytes: metrics.ring_bytes,
                ring_lines: metrics.ring_lines,
                attached_viewers: metrics.attached_viewers,
                agent_profile,
                agent_capabilities: profile.capabilities(),
                ctx_pct,
                telemetry_source,
                telemetry: explicit_telemetry,
                dynamic_title,
                active_command,
                title_pinned,
            })
        } else {
            let profile = detect_agent_profile(&program, &args, None);
            let mut agent_profile = resolve_agent_profile(
                profile.id(),
                &program,
                &args,
                None,
                record.agent_kind.as_deref().or(record.provider.as_deref()),
                registry,
            );
            apply_explicit_agent_profile(&mut agent_profile, explicit_telemetry.as_ref());
            let (ctx_pct, telemetry_source) = match explicit_telemetry.as_ref() {
                Some(explicit) => (explicit.effective_ctx_pct(), Some(explicit.source)),
                None => (None, None),
            };
            let title_pinned = self.pinned_titles.contains(&record.session_id);
            Ok(SessionView {
                session: record,
                live: false,
                child_pid: None,
                link_state,
                ring_bytes: saved_scrollback_len,
                ring_lines: 0,
                attached_viewers: 0,
                agent_profile,
                agent_capabilities: profile.capabilities(),
                ctx_pct,
                telemetry_source,
                telemetry: explicit_telemetry,
                dynamic_title: None,
                active_command: None,
                title_pinned,
            })
        }
    }

    fn sync_live_cwd_for_session_with_cache(
        &mut self,
        record: &mut SessionRecord,
        canon_cache: &mut HashMap<PathBuf, PathBuf>,
    ) {
        if record.host_id != RESERVED_HOST_LOCAL {
            return;
        }
        if record.cwd.as_deref().is_some_and(is_workspace_uri) {
            return;
        }
        if matches!(
            self.cwd_ownership.get(&record.session_id),
            Some(CwdOwnership::Osc7)
        ) {
            return;
        }
        let Some(probed) = self
            .live_ptys
            .get(&record.session_id)
            .and_then(LivePtySession::live_cwd)
        else {
            return;
        };
        if let Some(CwdOwnership::ExplicitBaseline(baseline)) =
            self.cwd_ownership.get(&record.session_id)
        {
            if paths_same_dir_cached(baseline, &probed, canon_cache) {
                return;
            }
            self.cwd_ownership.remove(&record.session_id);
        }
        if record.cwd.is_none() && probed == Path::new("/") {
            return;
        }
        if record
            .cwd
            .as_deref()
            .is_some_and(|raw| paths_same_dir_cached(Path::new(raw), &probed, canon_cache))
        {
            return;
        }
        let Some(probed_str) = probed.to_str().map(str::to_owned) else {
            return;
        };
        if crate::db::validate_clean_abs_cwd(&probed_str).is_err()
            || !std::fs::metadata(&probed).is_ok_and(|m| m.is_dir())
        {
            return;
        }
        if self
            .store
            .update_session_cwd(&record.session_id, &probed_str)
            .is_ok()
        {
            if let Some(cfg) = self.spawn_configs.get_mut(&record.session_id) {
                cfg.cwd = Some(probed);
            }
            record.cwd = Some(probed_str);
        }
    }

    fn sync_live_cwd_for_session(&mut self, record: &mut SessionRecord) {
        let mut canon_cache = HashMap::new();
        self.sync_live_cwd_for_session_with_cache(record, &mut canon_cache);
    }

    /// Returns a live [`SessionView`] for `session_id` without copying persisted scrollback BLOBs.
    pub fn session_view(&mut self, session_id: &str) -> Result<SessionView, PtydError> {
        self.drain_pty_telemetry();
        let trimmed = session_id.trim();
        let mut record = self
            .store
            .get_session(trimmed)?
            .ok_or_else(|| PtydError::NotFound(format!("session '{trimmed}' not found")))?;
        self.sync_live_cwd_for_session(&mut record);
        let saved_len = if self.live_ptys.contains_key(&record.session_id) {
            0
        } else {
            self.store
                .session_scrollback_len(&record.session_id)?
                .unwrap_or(0)
        };
        let registry = AgentRegistry::load_from_owo_home(&self.config.artifact_home);
        self.build_session_view(record, saved_len, &registry, None)
    }

    /// Lists all persisted sessions enriched with live PTY metrics and per-box `link_state`
    /// in O(N) with a single SQL query (zero N+1 / O(N²) scans and zero 4 MiB BLOB reads).
    pub fn list_sessions(&mut self) -> Result<Vec<SessionView>, PtydError> {
        self.drain_pty_telemetry();
        let mut rows = self.store.list_sessions_with_scrollback_len()?;
        let mut canon_cache = HashMap::new();
        for (rec, _) in &mut rows {
            self.sync_live_cwd_for_session_with_cache(rec, &mut canon_cache);
        }
        let registry = AgentRegistry::load_from_owo_home(&self.config.artifact_home);
        let batch = self.precompute_session_view_batch(&rows);
        let mut out = Vec::with_capacity(rows.len());
        for (rec, saved_len) in rows {
            out.push(self.build_session_view(rec, saved_len, &registry, Some(&batch))?);
        }
        Ok(out)
    }

    /// Lists sessions filtered by role. `None` or `"primary"` hides contextual sessions.
    pub fn list_sessions_filtered(
        &mut self,
        role: Option<&str>,
    ) -> Result<Vec<SessionView>, PtydError> {
        let sessions = self.list_sessions()?;
        let wanted = role
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(SESSION_ROLE_PRIMARY);
        if wanted.eq_ignore_ascii_case("all") {
            return Ok(sessions);
        }
        if !wanted.eq_ignore_ascii_case(SESSION_ROLE_PRIMARY)
            && !wanted.eq_ignore_ascii_case(SESSION_ROLE_CONTEXTUAL)
        {
            return Err(PtydError::InvalidParams(
                "session_list role must be 'primary', 'contextual', or 'all'".into(),
            ));
        }
        Ok(sessions
            .into_iter()
            .filter(|view| view.session.session_role.eq_ignore_ascii_case(wanted))
            .collect())
    }

    /// Returns the current explicit [`SessionTelemetry`] for `session_id`, if any.
    pub fn get_session_telemetry(&mut self, session_id: &str) -> Option<SessionTelemetry> {
        self.drain_pty_telemetry();
        self.telemetry.get(session_id.trim()).cloned()
    }

    /// Applies a validated partial PATCH (`ptyd.session_telemetry`) using the current monotonic clock.
    pub fn update_session_telemetry(
        &mut self,
        patch: SessionTelemetryPatch,
    ) -> Result<SessionTelemetryOutcome, PtydError> {
        self.update_session_telemetry_at(patch, Instant::now())
    }

    /// Applies a validated partial PATCH (`ptyd.session_telemetry`) at `now`, failing closed
    /// with zero state mutation on invalid parameters or unknown `session_id`.
    pub fn update_session_telemetry_at(
        &mut self,
        patch: SessionTelemetryPatch,
        now: Instant,
    ) -> Result<SessionTelemetryOutcome, PtydError> {
        let sid = patch.session_id.trim();
        if sid.is_empty() {
            return Err(PtydError::InvalidParams(
                "session_id must not be empty".into(),
            ));
        }
        let record = self
            .store
            .get_session(sid)?
            .ok_or_else(|| PtydError::NotFound(format!("session '{sid}' not found")))?;
        let canonical_id = record.session_id;

        self.drain_pty_telemetry_at(now);

        if !patch.clear && !patch.has_any_field() {
            return Err(PtydError::InvalidParams(
                "session_telemetry requires at least one field or clear=true".into(),
            ));
        }

        if patch.clear && !patch.has_any_field() {
            let _ = self.telemetry.remove(&canonical_id);
            self.ever_published_usage = true;
            self.mark_telemetry_dirty(true, now);
            return Ok(SessionTelemetryOutcome {
                session_id: canonical_id,
                cleared: true,
                telemetry: None,
            });
        }

        let prev = self.telemetry.get(&canonical_id);
        let prev_status = prev.and_then(|t| t.status);
        let prev_attention_kind = prev.and_then(|t| t.attention_kind);
        let prev_attention_message = prev.and_then(|t| t.attention_message.clone());

        let mut candidate = if patch.clear {
            SessionTelemetry::default()
        } else {
            prev.cloned().unwrap_or_default()
        };
        candidate.source = TelemetrySource::Explicit;

        let SessionTelemetryPatch {
            clear: patch_clear,
            agent,
            provider,
            model,
            ctx_pct,
            tokens,
            cost_usd,
            status,
            attention_kind,
            attention_message,
            progress,
            resume_id,
            quota,
            ..
        } = patch;

        apply_non_empty_patch_text("agent", &agent, &mut candidate.agent)?;
        apply_non_empty_patch_text("provider", &provider, &mut candidate.provider)?;
        apply_non_empty_patch_text("model", &model, &mut candidate.model)?;

        let incoming_ctx_tokens = match &tokens {
            PatchField::Set(inc) => inc.context_used.is_some() || inc.context_window.is_some(),
            _ => false,
        };
        let incoming_has_context_used = match &tokens {
            PatchField::Set(inc) => inc.context_used.is_some(),
            _ => false,
        };
        match tokens {
            PatchField::Unchanged => {}
            PatchField::Clear => candidate.tokens = None,
            PatchField::Set(inc) => {
                let mut merged = candidate.tokens.unwrap_or_default();
                merge_token_usage(&mut merged, inc);
                candidate.tokens = (!merged.is_empty()).then_some(merged);
            }
        }

        let explicit_ctx_clear = matches!(ctx_pct, PatchField::Clear);
        match ctx_pct {
            PatchField::Unchanged => {
                if incoming_ctx_tokens {
                    candidate.ctx_pct = candidate
                        .tokens
                        .as_ref()
                        .and_then(TokenUsage::derived_ctx_pct);
                }
            }
            PatchField::Clear => {
                candidate.ctx_pct = None;
                // Keep `effective_ctx_pct()` truthful after an explicit `ctx_pct: null` clear.
                if !incoming_has_context_used {
                    if let Some(ref mut tok) = candidate.tokens {
                        tok.context_used = None;
                        if tok.is_empty() {
                            candidate.tokens = None;
                        }
                    }
                }
            }
            PatchField::Set(pct) => candidate.ctx_pct = Some(pct),
        }

        cost_usd.apply(&mut candidate.cost_usd);
        let kind_changed = !matches!(attention_kind, PatchField::Unchanged);
        match attention_kind {
            PatchField::Unchanged => {}
            PatchField::Clear | PatchField::Set(OscProgramStatusKind::None) => {
                candidate.attention_kind = None;
            }
            PatchField::Set(kind) => candidate.attention_kind = Some(kind),
        }
        let msg_changed = !matches!(attention_message, PatchField::Unchanged);
        attention_message.apply(&mut candidate.attention_message);
        let progress_changed = !matches!(progress, PatchField::Unchanged);
        progress.apply(&mut candidate.progress);
        resume_id.apply(&mut candidate.resume_id);
        quota.apply(&mut candidate.quota);

        match status {
            PatchField::Unchanged => {}
            PatchField::Clear => {
                apply_status_transition(
                    &mut candidate,
                    OscProgramStatusState::Clear,
                    false,
                    false,
                    false,
                );
            }
            PatchField::Set(next_status) => {
                apply_status_transition(
                    &mut candidate,
                    next_status,
                    kind_changed,
                    msg_changed,
                    progress_changed,
                );
            }
        }

        candidate
            .validate()
            .map_err(|err| PtydError::InvalidParams(err.to_string()))?;
        if let Some(cost) = candidate.cost_usd {
            if cost == 0.0 {
                candidate.cost_usd = Some(0.0);
            }
        }
        if candidate.ctx_pct.is_none() && !explicit_ctx_clear {
            candidate.ctx_pct = candidate
                .tokens
                .as_ref()
                .and_then(TokenUsage::derived_ctx_pct);
        }
        candidate.updated_unix_ms = crate::db::now_unix_ms();

        let immediate = patch_clear
            || prev_status != candidate.status
            || prev_attention_kind != candidate.attention_kind
            || prev_attention_message != candidate.attention_message;

        self.telemetry
            .insert(canonical_id.clone(), candidate.clone());
        self.ever_published_usage = true;
        self.mark_telemetry_dirty(immediate, now);

        Ok(SessionTelemetryOutcome {
            session_id: canonical_id,
            cleared: false,
            telemetry: Some(candidate),
        })
    }

    /// Drains non-blocking OSC 7501/7577/21337 telemetry updates and child-exit auto-clears.
    pub fn drain_pty_telemetry(&mut self) -> bool {
        self.drain_pty_telemetry_at(Instant::now())
    }

    /// Deterministic clock variant of [`Self::drain_pty_telemetry`].
    pub fn drain_pty_telemetry_at(&mut self, now: Instant) -> bool {
        let mut any_changed = false;
        let mut pending = Vec::new();
        if let Some(ref rx) = self.telemetry_rx {
            while let Ok(ev) = rx.try_recv() {
                pending.push(ev);
            }
        }
        if let Ok(mut queue) = self.telemetry_queue.lock() {
            pending.extend(queue.drain(..));
        }
        for ev in pending {
            if self.apply_pty_telemetry_event(ev, now) {
                any_changed = true;
            }
        }

        let newly_exited: Vec<String> = self
            .live_ptys
            .iter()
            .filter(|(sid, pty)| {
                !self.exited_telemetry_cleared.contains(sid.as_str()) && !pty.is_alive()
            })
            .map(|(sid, _)| sid.clone())
            .collect();
        for sid in newly_exited {
            self.exited_telemetry_cleared.insert(sid.clone());
            self.cwd_ownership.remove(&sid);
            let removed_title = self.dynamic_titles.remove(&sid).is_some();
            if self.telemetry.remove(&sid).is_some() {
                self.ever_published_usage = true;
                self.mark_telemetry_dirty(true, now);
                any_changed = true;
            } else if removed_title {
                self.mark_telemetry_dirty(false, now);
                any_changed = true;
            }
        }
        any_changed
    }

    fn apply_pty_telemetry_event(&mut self, ev: PtyTelemetryEvent, now: Instant) -> bool {
        let sid = ev.session_id;
        // Ignore stale events from a previously closed or respawned PTY sharing the same session_id.
        if !self
            .live_ptys
            .get(&sid)
            .is_some_and(|pty| pty.child_pid() == ev.child_pid)
        {
            return false;
        }
        match ev.update {
            PtyTelemetryUpdate::Osc7Cwd { path, host } => {
                self.apply_osc7_cwd(&sid, &path, &host);
                false
            }
            PtyTelemetryUpdate::TerminalTitle(title) => {
                self.apply_osc_terminal_title(&sid, title, now)
            }
            PtyTelemetryUpdate::ActiveCommand(cmd) => self.apply_osc_active_command(&sid, cmd, now),
            PtyTelemetryUpdate::ChildExited => {
                self.exited_telemetry_cleared.insert(sid.clone());
                self.cwd_ownership.remove(&sid);
                let removed_title = self.dynamic_titles.remove(&sid).is_some();
                if self.telemetry.remove(&sid).is_some() {
                    self.ever_published_usage = true;
                    self.mark_telemetry_dirty(true, now);
                    return true;
                }
                if removed_title {
                    self.mark_telemetry_dirty(false, now);
                    return true;
                }
                false
            }
            PtyTelemetryUpdate::ProgramStatus(status) => {
                self.apply_osc_program_status(&sid, status, now)
            }
            PtyTelemetryUpdate::SessionResume(resume) => {
                self.apply_osc_session_resume(&sid, resume, now)
            }
            PtyTelemetryUpdate::CompactTelemetry(incoming) => {
                self.apply_osc_compact_telemetry(&sid, *incoming, now)
            }
        }
    }

    fn set_dynamic_title_field(
        &mut self,
        sid: &str,
        raw: Option<&str>,
        select: fn(&mut DynamicTitleState) -> &mut Option<String>,
    ) -> bool {
        let next = raw.and_then(|s| crate::pty::sanitize_osc_title_text(s, 96));
        match next {
            Some(val) => {
                if let Some(entry) = self.dynamic_titles.get_mut(sid) {
                    let slot = select(entry);
                    if slot.as_deref() == Some(val.as_str()) {
                        return false;
                    }
                    *slot = Some(val);
                    return true;
                }
                let mut entry = DynamicTitleState::default();
                *select(&mut entry) = Some(val);
                self.dynamic_titles.insert(sid.to_owned(), entry);
                true
            }
            None => {
                if let Some(entry) = self.dynamic_titles.get_mut(sid) {
                    let had = select(entry).take().is_some();
                    if entry.is_empty() {
                        self.dynamic_titles.remove(sid);
                    }
                    had
                } else {
                    false
                }
            }
        }
    }

    fn apply_osc_terminal_title(&mut self, sid: &str, title: Option<String>, now: Instant) -> bool {
        let changed =
            self.set_dynamic_title_field(sid, title.as_deref(), |e| &mut e.terminal_title);
        if changed {
            self.mark_telemetry_dirty(false, now);
        }
        changed
    }

    fn apply_osc_active_command(
        &mut self,
        sid: &str,
        command: Option<String>,
        now: Instant,
    ) -> bool {
        let changed =
            self.set_dynamic_title_field(sid, command.as_deref(), |e| &mut e.active_command);
        if changed {
            self.mark_telemetry_dirty(false, now);
        }
        changed
    }

    fn apply_osc7_cwd(&mut self, sid: &str, path: &str, host: &str) {
        if !is_local_osc7_host(host, &self.local_hostname) {
            return;
        }
        // Check local-session & workspace-URI trust boundary BEFORE touching the local filesystem.
        let Ok(Some(record)) = self.store.get_session(sid) else {
            return;
        };
        if record.host_id != RESERVED_HOST_LOCAL
            || record.cwd.as_deref().is_some_and(is_workspace_uri)
        {
            return;
        }
        let Ok(clean_path) = crate::db::validate_clean_abs_cwd(path) else {
            return;
        };
        if !std::fs::metadata(clean_path).is_ok_and(|m| m.is_dir()) {
            return;
        }
        self.cwd_ownership
            .insert(record.session_id.clone(), CwdOwnership::Osc7);
        if record.cwd.as_deref() == Some(path) {
            return;
        }
        if self
            .store
            .update_session_cwd(&record.session_id, path)
            .is_ok()
        {
            if let Some(cfg) = self.spawn_configs.get_mut(&record.session_id) {
                cfg.cwd = Some(PathBuf::from(path));
            }
        }
    }

    fn apply_osc_program_status(
        &mut self,
        sid: &str,
        status: OscProgramStatus,
        now: Instant,
    ) -> bool {
        if status.is_clear() {
            let mut cleared_program_title = false;
            if let Some(dt) = self.dynamic_titles.get_mut(sid) {
                cleared_program_title = dt.program_title.take().is_some();
                if dt.is_empty() {
                    self.dynamic_titles.remove(sid);
                }
            }
            let Some(entry) = self.telemetry.get_mut(sid) else {
                if cleared_program_title {
                    self.mark_telemetry_dirty(false, now);
                }
                return cleared_program_title;
            };
            let had_status = entry.status.is_some()
                || entry.attention_kind.is_some()
                || entry.attention_message.is_some()
                || entry.progress.is_some();
            apply_status_transition(entry, OscProgramStatusState::Clear, false, false, false);
            entry.updated_unix_ms = crate::db::now_unix_ms();
            if is_telemetry_empty(entry) {
                self.telemetry.remove(sid);
            }
            if had_status {
                self.ever_published_usage = true;
                self.mark_telemetry_dirty(true, now);
            } else if cleared_program_title {
                self.mark_telemetry_dirty(false, now);
            }
            return had_status || cleared_program_title;
        }

        let _ =
            self.set_dynamic_title_field(sid, status.title.as_deref(), |e| &mut e.program_title);

        let entry = self.telemetry.entry(sid.to_owned()).or_default();
        entry.source = TelemetrySource::Explicit;
        entry.status = Some(status.state);
        entry.attention_kind = (status.state == OscProgramStatusState::Blocked
            && status.kind != OscProgramStatusKind::None)
            .then_some(status.kind);
        // OSC 7501 is a full status report; replace attention_message unconditionally.
        entry.attention_message = status.message;
        entry.progress = status.progress;
        if let Some(app) = status.app {
            entry.agent = Some(app);
        }
        entry.updated_unix_ms = crate::db::now_unix_ms();
        self.ever_published_usage = true;
        self.mark_telemetry_dirty(true, now);
        true
    }

    fn apply_osc_session_resume(
        &mut self,
        sid: &str,
        resume: OscSessionResume,
        now: Instant,
    ) -> bool {
        if resume.clear {
            let Some(entry) = self.telemetry.get_mut(sid) else {
                return false;
            };
            let had_resume = entry.resume_id.take().is_some();
            if is_telemetry_empty(entry) {
                self.telemetry.remove(sid);
            }
            if had_resume {
                self.ever_published_usage = true;
                self.mark_telemetry_dirty(false, now);
            }
            return had_resume;
        }

        let entry = self.telemetry.entry(sid.to_owned()).or_default();
        entry.source = TelemetrySource::Explicit;
        if let Some(tok) = resume.resume.or(resume.session_id) {
            entry.resume_id = Some(tok);
        }
        if let Some(app) = resume.app {
            if entry.agent.is_none() {
                entry.agent = Some(app);
            }
        }
        entry.updated_unix_ms = crate::db::now_unix_ms();
        self.ever_published_usage = true;
        self.mark_telemetry_dirty(false, now);
        true
    }

    fn apply_osc_compact_telemetry(
        &mut self,
        sid: &str,
        incoming: SessionTelemetry,
        now: Instant,
    ) -> bool {
        let prev = self.telemetry.get(sid);
        let prev_status = prev.and_then(|t| t.status);
        let prev_kind = prev.and_then(|t| t.attention_kind);
        let prev_msg = prev.and_then(|t| t.attention_message.clone());

        let entry = self.telemetry.entry(sid.to_owned()).or_default();
        entry.source = TelemetrySource::Explicit;
        if let Some(agent) = incoming.agent {
            entry.agent = Some(agent);
        }
        if let Some(provider) = incoming.provider {
            entry.provider = Some(provider);
        }
        if let Some(model) = incoming.model {
            entry.model = Some(model);
        }
        let incoming_ctx_tokens = incoming
            .tokens
            .is_some_and(|t| t.context_used.is_some() || t.context_window.is_some());
        if let Some(inc_tokens) = incoming.tokens {
            let mut merged = entry.tokens.unwrap_or_default();
            merge_token_usage(&mut merged, inc_tokens);
            entry.tokens = (!merged.is_empty()).then_some(merged);
        }
        if let Some(pct) = incoming.ctx_pct {
            entry.ctx_pct = Some(pct);
        } else if incoming_ctx_tokens || entry.ctx_pct.is_none() {
            entry.ctx_pct = entry.tokens.as_ref().and_then(TokenUsage::derived_ctx_pct);
        }
        if let Some(cost) = incoming.cost_usd {
            entry.cost_usd = Some(cost);
        }
        let has_kind = incoming.attention_kind.is_some();
        if let Some(kind) = incoming.attention_kind {
            entry.attention_kind = (kind != OscProgramStatusKind::None).then_some(kind);
        }
        let has_msg = incoming.attention_message.is_some();
        if let Some(msg) = incoming.attention_message {
            entry.attention_message = Some(msg);
        }
        let has_progress = incoming.progress.is_some();
        if let Some(p) = incoming.progress {
            entry.progress = Some(p);
        }
        if let Some(status) = incoming.status {
            apply_status_transition(entry, status, has_kind, has_msg, has_progress);
        }
        if let Some(r) = incoming.resume_id {
            entry.resume_id = Some(r);
        }
        if let Some(q) = incoming.quota {
            entry.quota = Some(q);
        }
        entry.updated_unix_ms = if incoming.updated_unix_ms > 0 {
            incoming.updated_unix_ms
        } else {
            crate::db::now_unix_ms()
        };

        let next_status = entry.status;
        let next_kind = entry.attention_kind;
        let next_msg = entry.attention_message.clone();
        if is_telemetry_empty(entry) {
            self.telemetry.remove(sid);
        }

        let immediate =
            prev_status != next_status || prev_kind != next_kind || prev_msg != next_msg;
        self.ever_published_usage = true;
        self.mark_telemetry_dirty(immediate, now);
        true
    }

    fn mark_telemetry_dirty(&mut self, immediate: bool, now: Instant) {
        if immediate {
            self.telemetry_immediate_pending = true;
            self.telemetry_dirty_since = None;
        } else if self.telemetry_dirty_since.is_none() {
            self.telemetry_dirty_since = Some(now);
        }
    }

    /// Returns `true` when telemetry `StateTable` projections should be published at `now`:
    /// - immediately on status/attention/clear/exit changes,
    /// - immediately on the leading edge of streaming updates (`>= 250ms` since last publish),
    /// - coalesced (`<= 250ms`) during rapid streaming token/cost bursts.
    pub fn take_due_telemetry_publish(&mut self, now: Instant) -> bool {
        if self.telemetry_immediate_pending {
            self.telemetry_immediate_pending = false;
            self.telemetry_dirty_since = None;
            self.telemetry_last_published_at = Some(now);
            return true;
        }
        if self.telemetry_dirty_since.is_some()
            && self.telemetry_last_published_at.is_none_or(|last| {
                now.saturating_duration_since(last) >= TELEMETRY_PUBLISH_COALESCE
            })
        {
            self.telemetry_dirty_since = None;
            self.telemetry_last_published_at = Some(now);
            return true;
        }
        false
    }

    /// Returns the shortest remaining wait until a pending coalesced telemetry publish or
    /// debounced `session_resize` flush is due, or `None` when completely idle (`0 Hz`).
    fn next_maintenance_deadline(&self, now: Instant) -> Option<Duration> {
        if self.telemetry_immediate_pending {
            return Some(Duration::ZERO);
        }
        let mut min_wait: Option<Duration> = None;
        let mut consider = |d: Duration| {
            min_wait = Some(match min_wait {
                Some(prev) => prev.min(d),
                None => d,
            });
        };
        if self.telemetry_dirty_since.is_some() {
            match self.telemetry_last_published_at {
                None => return Some(Duration::ZERO),
                Some(last) => {
                    let due_at = last + TELEMETRY_PUBLISH_COALESCE;
                    consider(due_at.saturating_duration_since(now));
                }
            }
        }
        if !self.dirty_sizes.is_empty() {
            if let Some(last) = self.dirty_sizes_last_at {
                let due_at = last + RESIZE_PERSIST_DEBOUNCE;
                consider(due_at.saturating_duration_since(now));
            }
            if let Some(first) = self.dirty_sizes_first_at {
                let due_at = first + RESIZE_PERSIST_MAX_DELAY;
                consider(due_at.saturating_duration_since(now));
            }
        }
        min_wait
    }

    /// Returns `true` if `ptyd.usage` should be included in `StateTable` publications.
    #[must_use]
    pub fn should_publish_usage(&self) -> bool {
        self.ever_published_usage || !self.telemetry.is_empty()
    }

    /// Inline-renames a session in `ptyd.db` and marks its title as explicitly user-pinned
    /// so passive OSC 0/2 / OSC 133 / OSC 7501 updates never overwrite it.
    pub fn rename_session(
        &mut self,
        session_id: &str,
        new_title: &str,
    ) -> Result<SessionView, PtydError> {
        let updated = self.store.rename_session(session_id, new_title)?;
        self.pinned_titles.insert(updated.session_id.clone());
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

    /// Updates a local session's current working directory in both `ptyd.db` and `spawn_configs`.
    pub fn set_session_cwd(
        &mut self,
        session_id: &str,
        cwd: &str,
    ) -> Result<SessionView, PtydError> {
        self.drain_pty_telemetry();
        let sid = session_id.trim();
        let existing = self
            .store
            .get_session(sid)?
            .ok_or_else(|| PtydError::NotFound(format!("session '{sid}' not found")))?;
        if existing.host_id != RESERVED_HOST_LOCAL {
            return Err(PtydError::InvalidParams(format!(
                "session '{sid}' is not local and cannot accept a local cwd"
            )));
        }
        let path = crate::db::validate_clean_abs_cwd(cwd)
            .map_err(|err| PtydError::InvalidParams(err.to_string()))?;
        if !std::fs::metadata(path).is_ok_and(|m| m.is_dir()) {
            return Err(PtydError::InvalidParams(
                "cwd must refer to an existing local directory".to_owned(),
            ));
        }
        let updated = self.store.update_session_cwd(sid, cwd)?;
        if let Some(cfg) = self.spawn_configs.get_mut(&updated.session_id) {
            cfg.cwd = Some(PathBuf::from(cwd));
        }
        if !matches!(
            self.cwd_ownership.get(&updated.session_id),
            Some(CwdOwnership::Osc7)
        ) {
            if let Some(live_baseline) = self
                .live_ptys
                .get(&updated.session_id)
                .and_then(LivePtySession::live_cwd)
            {
                self.cwd_ownership.insert(
                    updated.session_id.clone(),
                    CwdOwnership::ExplicitBaseline(live_baseline),
                );
            } else {
                self.cwd_ownership.remove(&updated.session_id);
            }
        }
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

    /// Resizes a live PTY session, updates cached spawn geometry, and queues debounced
    /// persistence of `(cols, rows)` without blocking on synchronous `F_FULLFSYNC`.
    pub fn resize_session(
        &mut self,
        session_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<(), PtydError> {
        self.resize_session_with_pixels(session_id, cols, rows, 0, 0)
    }

    /// Resizes a live PTY session (including pixel dimensions for `TIOCSWINSZ`), updates cached
    /// spawn geometry, and coalesces `(cols, rows)` persistence off the hot path.
    pub fn resize_session_with_pixels(
        &mut self,
        session_id: &str,
        cols: u16,
        rows: u16,
        xpixel: u16,
        ypixel: u16,
    ) -> Result<(), PtydError> {
        let sid = session_id.trim();
        let cols = cols.max(1);
        let rows = rows.max(1);
        if let Some(pty) = self.live_ptys.get(sid) {
            pty.resize_with_pixels(cols, rows, xpixel, ypixel)?;
        } else if !self.spawn_configs.contains_key(sid) && self.store.get_session(sid)?.is_none() {
            return Err(PtydError::NotFound(format!("session '{sid}' not found")));
        }
        if let Some(cfg) = self.spawn_configs.get_mut(sid) {
            cfg.cols = cols;
            cfg.rows = rows;
        }
        let now = Instant::now();
        self.dirty_sizes.insert(sid.to_owned(), (cols, rows));
        if self.dirty_sizes_first_at.is_none() {
            self.dirty_sizes_first_at = Some(now);
        }
        self.dirty_sizes_last_at = Some(now);
        Ok(())
    }

    /// Flushes all pending debounced `(cols, rows)` updates to `ptyd.db` in a single transaction.
    pub fn flush_dirty_sizes(&mut self) -> Result<usize, PtydError> {
        if self.dirty_sizes.is_empty() {
            self.dirty_sizes_first_at = None;
            self.dirty_sizes_last_at = None;
            return Ok(0);
        }
        let batch: Vec<(String, u16, u16)> = self
            .dirty_sizes
            .iter()
            .map(|(sid, &(cols, rows))| (sid.clone(), cols, rows))
            .collect();
        let updated = self.store.update_session_sizes_batch(&batch)?;
        self.dirty_sizes.clear();
        self.dirty_sizes_first_at = None;
        self.dirty_sizes_last_at = None;
        Ok(updated)
    }

    fn flush_dirty_sizes_if_due(&mut self, now: Instant) -> Result<usize, PtydError> {
        if self.dirty_sizes.is_empty() {
            return Ok(0);
        }
        let quiescent = self
            .dirty_sizes_last_at
            .is_some_and(|t| now.saturating_duration_since(t) >= RESIZE_PERSIST_DEBOUNCE);
        let max_aged = self
            .dirty_sizes_first_at
            .is_some_and(|t| now.saturating_duration_since(t) >= RESIZE_PERSIST_MAX_DELAY);
        if quiescent || max_aged {
            let res = self.flush_dirty_sizes();
            if res.is_err() {
                // Back off retries so transient SQLite errors never hot-spin the control loop.
                self.dirty_sizes_first_at = Some(now);
                self.dirty_sizes_last_at = Some(now);
            }
            res
        } else {
            Ok(0)
        }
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

    /// Checkpoints every live session's bounded scrollback ring into `ptyd.db` (called on
    /// clean daemon shutdown after [`Self::flush_dirty_sizes`] so terminal history and geometry
    /// survive `owo-ptyd` restarts).
    pub fn checkpoint_all_live_scrollbacks(&self) {
        for (sid, pty) in &self.live_ptys {
            if let Ok(snap) = pty.scrollback_snapshot() {
                if !snap.is_empty() {
                    let _ = self.store.save_session_scrollback(sid, &snap);
                }
            }
        }
    }

    fn spawn_config_for_record(&self, rec: &SessionRecord) -> Result<PtySpawnConfig, PtydError> {
        if let Some(cfg) = self.spawn_configs.get(&rec.session_id) {
            return Ok(cfg.clone());
        }
        let (program, args) = match rec.program.as_deref().map(str::trim) {
            Some(prog) if !prog.is_empty() => {
                (prog.to_owned(), rec.args.clone().unwrap_or_default())
            }
            _ => split_command_line(&rec.command),
        };
        if program.trim().is_empty() {
            return Err(PtydError::InvalidParams(format!(
                "session '{}' has no spawnable program",
                rec.session_id
            )));
        }
        let cwd = match rec.cwd.as_deref() {
            Some(raw) if raw.contains(':') && !raw.starts_with('/') => {
                let parsed = parse_workspace_uri(raw)?;
                Some(
                    self.config
                        .workspace_resolver
                        .resolve_workspace_uri(&parsed)?,
                )
            }
            Some(raw) => Some(PathBuf::from(raw)),
            None => None,
        };
        let (cols, rows) = self
            .dirty_sizes
            .get(&rec.session_id)
            .copied()
            .unwrap_or((rec.cols, rec.rows));
        Ok(PtySpawnConfig {
            program,
            args,
            cwd,
            env: Vec::new(),
            cols: cols.max(1),
            rows: rows.max(1),
            max_ring_bytes: self.config.max_ring_bytes,
            max_ring_lines: self.config.max_ring_lines,
            initial_scrollback: Vec::new(),
        })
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
        self.attach_stream_fd_with_close(purpose, stream_fd, replay_scrollback, None)
    }

    /// Attaches a `stream.open` `socketpair` FD (selecting raw `pty.<id>` or framed
    /// `pty-framed.<id>` replay framing) and registers an optional `stream.close` notifier.
    pub fn attach_stream_fd_with_close(
        &self,
        purpose: &str,
        stream_fd: OwnedFd,
        replay_scrollback: bool,
        close_notify: Option<(u32, mpsc::Sender<u32>)>,
    ) -> Result<u64, PtydError> {
        let (session_id, framing) = parse_stream_purpose(purpose);
        let pty = self
            .live_ptys
            .get(session_id)
            .ok_or_else(|| PtydError::NotFound(format!("live PTY '{session_id}' not found")))?;
        Ok(pty.attach_stream_with_options(stream_fd, replay_scrollback, framing, close_notify)?)
    }

    /// Terminates a live PTY session and removes its persisted record from `ptyd.db`.
    pub fn close_session(&mut self, session_id: &str) -> Result<bool, PtydError> {
        let sid = session_id.trim();
        if let Some(mut pty) = self.live_ptys.remove(sid) {
            pty.terminate();
        }
        self.spawn_configs.remove(sid);
        self.exited_telemetry_cleared.remove(sid);
        self.cwd_ownership.remove(sid);
        self.dynamic_titles.remove(sid);
        self.pinned_titles.remove(sid);
        if self.telemetry.remove(sid).is_some() {
            self.ever_published_usage = true;
            self.mark_telemetry_dirty(true, Instant::now());
        }
        self.dirty_sizes.remove(sid);
        if self.dirty_sizes.is_empty() {
            self.dirty_sizes_first_at = None;
            self.dirty_sizes_last_at = None;
        }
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

    fn allocate_folder_id(&self, name: &str) -> Result<String, PtydError> {
        let mut slug = String::new();
        let mut prev_dash = false;
        for ch in name.trim().chars() {
            if ch.is_ascii_alphanumeric() {
                slug.push(ch.to_ascii_lowercase());
                prev_dash = false;
            } else if !prev_dash && !slug.is_empty() {
                slug.push('-');
                prev_dash = true;
            }
            if slug.len() >= 32 {
                break;
            }
        }
        let base = slug.trim_matches('-');
        let base = if base.is_empty() { "folder" } else { base };
        if self.store.get_folder(base)?.is_none() {
            return Ok(base.to_owned());
        }
        loop {
            let seq = FOLDER_ID_SEQ.fetch_add(1, Ordering::AcqRel);
            let candidate = format!("{base}-{seq}");
            if self.store.get_folder(&candidate)?.is_none() {
                return Ok(candidate);
            }
        }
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

    /// Triggers reconnect on a remote box:
    /// - For `TransportKind::Ssh`, probes `ssh -O check`; on failure clears stale ControlMasters
    ///   (`ssh -O exit` + unlinking unconnectable sockets), respawns dead PTYs from `spawn_configs`
    ///   if present, and transitions [`BoxLinkTracker`] to `Connected` or `Disconnected`/`Offline`.
    /// - For `TransportKind::Ssm`, checks/respawns active SSM PTYs and always transitions out of
    ///   `Reconnecting` (`Connected` when a live PTY exists, `Disconnected` otherwise).
    pub fn reconnect_box(&mut self, host_id: &str) -> Result<BoxLinkSnapshot, PtydError> {
        let snap = self.boxes.begin_reconnect(host_id)?;
        match snap.transport {
            TransportKind::Local => Ok(snap),
            TransportKind::Ssh => {
                let target = snap
                    .ssh_target
                    .clone()
                    .unwrap_or_else(|| host_id.to_owned());
                let control_dir = ensure_hardened_dir(&self.config.ssh_control_dir)?;
                let control_path = control_dir.join("%C");
                let check_args = build_ssh_control_check_args(&target, &control_path)?;
                let first_err = match self.config.command_runner.run("ssh", &check_args) {
                    Ok(out) if out.success() => {
                        let _ = self.respawn_sessions_for_host(host_id, false);
                        return Ok(self.boxes.record_probe_success(host_id)?);
                    }
                    Ok(out) => {
                        let msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                        if msg.is_empty() {
                            format!("ssh -O check exited with status {}", out.status_code)
                        } else {
                            msg
                        }
                    }
                    Err(err) => err.to_string(),
                };

                // Clear any stale ControlMaster before terminating stale SSH PTYs and respawning.
                if let Ok(exit_args) = build_ssh_control_exit_args(&target, &control_path) {
                    let _ = self.config.command_runner.run("ssh", &exit_args);
                }
                remove_stale_sockets_in_dir(&control_dir);

                if self.respawn_sessions_for_host(host_id, true) > 0 {
                    let poll_deadline = Instant::now()
                        + Duration::from_millis(self.config.ssh_reconnect_timeout_ms);
                    loop {
                        if let Ok(out) = self.config.command_runner.run("ssh", &check_args) {
                            if out.success() {
                                return Ok(self.boxes.record_probe_success(host_id)?);
                            }
                        }
                        if Instant::now() >= poll_deadline
                            || !self.has_live_session_for_host(host_id)?
                        {
                            break;
                        }
                        let rem = poll_deadline.saturating_duration_since(Instant::now());
                        thread::sleep(rem.min(SSH_RECONNECT_POLL_INTERVAL));
                    }
                }
                Ok(self.boxes.record_probe_failure(host_id, first_err, false)?)
            }
            TransportKind::Ssm => {
                let _ = self.respawn_sessions_for_host(host_id, false);
                let has_live = self.has_live_session_for_host(host_id)?;
                if has_live {
                    Ok(self.boxes.record_probe_success(host_id)?)
                } else {
                    Ok(self.boxes.record_probe_failure(
                        host_id,
                        "no live SSM session available after reconnect",
                        false,
                    )?)
                }
            }
        }
    }

    fn has_live_session_for_host(&self, host_id: &str) -> Result<bool, PtydError> {
        for rec in self.store.list_sessions()? {
            if rec.host_id == host_id {
                if let Some(pty) = self.live_ptys.get(&rec.session_id) {
                    if pty.metrics().is_ok_and(|m| m.alive) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    fn respawn_sessions_for_host(&mut self, host_id: &str, force_respawn_live: bool) -> usize {
        let Ok(records) = self.store.list_sessions() else {
            return 0;
        };
        let mut respawned = 0usize;
        for rec in records {
            if rec.host_id != host_id {
                continue;
            }
            let sid = rec.session_id.clone();
            let already_alive = self
                .live_ptys
                .get(&sid)
                .is_some_and(|pty| pty.metrics().is_ok_and(|m| m.alive));
            if already_alive && !force_respawn_live {
                continue;
            }
            let Ok(mut cfg) = self.spawn_config_for_record(&rec) else {
                continue;
            };
            let Ok((ephemeral_non_secret, ephemeral_secrets)) = self.resolve_spawn_auth_bundle(
                &rec.host_id,
                &rec.auth_bindings,
                rec.provider.as_deref(),
                rec.auth_profile.as_deref(),
            ) else {
                if let Some(mut prev) = self.live_ptys.remove(&sid) {
                    if let Ok(snap) = prev.scrollback_snapshot() {
                        let _ = self.store.save_session_scrollback(&sid, &snap);
                    }
                    prev.terminate();
                    if self.telemetry.remove(&sid).is_some() {
                        self.ever_published_usage = true;
                        self.mark_telemetry_dirty(true, Instant::now());
                    }
                }
                let _ = self.store.update_session_status(&sid, "exited");
                continue;
            };
            if let Some(mut prev) = self.live_ptys.remove(&sid) {
                if let Ok(snap) = prev.scrollback_snapshot() {
                    let _ = self.store.save_session_scrollback(&sid, &snap);
                    cfg.initial_scrollback = snap;
                }
                prev.terminate();
                if self.telemetry.remove(&sid).is_some() {
                    self.ever_published_usage = true;
                    self.mark_telemetry_dirty(true, Instant::now());
                }
            } else if let Ok(Some(saved)) = self.store.load_session_scrollback(&sid) {
                cfg.initial_scrollback = saved;
            }
            match LivePtySession::spawn_with_sinks_and_ephemeral_env_in_pool(
                Arc::clone(&self.io_pool),
                sid.clone(),
                &cfg,
                &ephemeral_non_secret,
                ephemeral_secrets,
                Some(self.log_tx.clone()),
                Some(self.telemetry_tx.clone()),
            ) {
                Ok(live) => {
                    cfg.initial_scrollback.clear();
                    self.live_ptys.insert(sid.clone(), live);
                    self.spawn_configs.insert(sid.clone(), cfg);
                    self.exited_telemetry_cleared.remove(&sid);
                    self.cwd_ownership.remove(&sid);
                    self.dynamic_titles.remove(&sid);
                    let _ = self.store.update_session_status(&sid, "running");
                    respawned = respawned.saturating_add(1);
                }
                Err(_) => {
                    let _ = self.store.update_session_status(&sid, "exited");
                }
            }
        }
        respawned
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

    /// Uploads a validated local regular file to a remote SSH host over its active ControlMaster
    /// (`ssh -O check` + hardened `scp -s`) and returns the uploaded remote path.
    pub fn push_file(
        &mut self,
        host_id: &str,
        local_path: &Path,
        remote_dest: Option<&str>,
        ssh_target: Option<&str>,
    ) -> Result<FilePushOutcome, PtydError> {
        Ok(self.puller.push_file(
            &mut self.boxes,
            host_id,
            local_path,
            remote_dest,
            ssh_target,
        )?)
    }

    /// Executes the Tier 1 / Tier 2 / Tier 3 fleet auth switch handoff across all active sessions
    /// tagged with `provider` (`v2-master.md` §8), with safe rollback/recovery if rotation fails.
    pub fn execute_auth_handoff(
        &mut self,
        provider: &str,
        target_profile: &str,
        tier_override: Option<AuthSwitchTier>,
    ) -> Result<AuthHandoffReport, PtydError> {
        self.execute_auth_handoff_with_config_dir(provider, target_profile, tier_override, None)
    }

    /// Executes fleet auth switch handoff with an optional provider `config_dir` metadata hint
    /// (used for `CODEX_HOME` / `CLAUDE_CONFIG_DIR` / `OWO_AUTH_CONFIG_DIR` env injection).
    pub fn execute_auth_handoff_with_config_dir(
        &mut self,
        provider: &str,
        target_profile: &str,
        tier_override: Option<AuthSwitchTier>,
        config_dir: Option<&str>,
    ) -> Result<AuthHandoffReport, PtydError> {
        let provider = validate_auth_label(provider, "provider")?;
        let target_profile = validate_auth_label(target_profile, "target_profile")?;
        let tier = tier_override.unwrap_or_else(|| AuthSwitchTier::default_for_provider(&provider));

        let matching: Vec<SessionRecord> = self
            .store
            .list_sessions()?
            .into_iter()
            .filter(|s| {
                if !s.auth_bindings.is_empty() {
                    s.auth_bindings.iter().any(|b| b.provider == provider)
                } else {
                    s.provider.as_deref() == Some(provider.as_str())
                }
            })
            .collect();
        let affected_ids: Vec<String> = matching.iter().map(|s| s.session_id.clone()).collect();

        if tier == AuthSwitchTier::Tier1Instant {
            self.config
                .auth_hook
                .rotate_auth(&provider, &target_profile, tier, &[])?;
            let extra_env = merge_handoff_env(
                self.config
                    .auth_hook
                    .resolve_spawn_env(&provider, &target_profile, tier)?,
                provider_profile_env_vars(&provider, &target_profile, config_dir),
            );
            for rec in &matching {
                let sid = &rec.session_id;
                if let Ok(mut cfg) = self.spawn_config_for_record(rec) {
                    apply_env_overrides(&mut cfg.env, &extra_env);
                    self.spawn_configs.insert(sid.clone(), cfg);
                }
                if rec.provider.as_deref() == Some(provider.as_str()) {
                    self.store
                        .update_session_auth_profile(sid, Some(&target_profile))?;
                }
                if rec.auth_bindings.iter().any(|b| b.provider == provider) {
                    let updated =
                        rebind_provider_profile(&rec.auth_bindings, &provider, &target_profile);
                    self.store.update_session_auth_bindings(sid, &updated)?;
                }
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
            if self.telemetry.remove(sid).is_some() {
                self.ever_published_usage = true;
                self.mark_telemetry_dirty(true, Instant::now());
            }
        }

        // (c) Invoke the registered auth rotation hook once (recovering stopped PTYs on error!).
        let matching_by_id: HashMap<&str, &SessionRecord> = matching
            .iter()
            .map(|r| (r.session_id.as_str(), r))
            .collect();
        let path_list: Vec<PathBuf> = handoff_paths.iter().map(|(_, p)| p.clone()).collect();
        if let Err(err) =
            self.config
                .auth_hook
                .rotate_auth(&provider, &target_profile, tier, &path_list)
        {
            for sid in &stopped_live_ids {
                if let Some(mut cfg) = self.spawn_configs.get(sid).cloned() {
                    cfg.initial_scrollback = preserved_scrollbacks.remove(sid).unwrap_or_default();
                    let resolved_recovery = matching_by_id.get(sid.as_str()).map(|rec| {
                        self.resolve_spawn_auth_bundle(
                            &rec.host_id,
                            &rec.auth_bindings,
                            rec.provider.as_deref(),
                            rec.auth_profile.as_deref(),
                        )
                    });
                    if let Some(Ok((ephemeral_non_secret, ephemeral_secrets))) = resolved_recovery {
                        if let Ok(recovered) =
                            LivePtySession::spawn_with_sinks_and_ephemeral_env_in_pool(
                                Arc::clone(&self.io_pool),
                                sid.clone(),
                                &cfg,
                                &ephemeral_non_secret,
                                ephemeral_secrets,
                                Some(self.log_tx.clone()),
                                Some(self.telemetry_tx.clone()),
                            )
                        {
                            self.live_ptys.insert(sid.clone(), recovered);
                            self.exited_telemetry_cleared.remove(sid);
                            self.cwd_ownership.remove(sid);
                            self.dynamic_titles.remove(sid);
                            continue;
                        }
                    }
                }
                let _ = self.store.update_session_status(sid, "exited");
            }
            return Err(err.into());
        }

        let extra_env = merge_handoff_env(
            self.config
                .auth_hook
                .resolve_spawn_env(&provider, &target_profile, tier)?,
            provider_profile_env_vars(&provider, &target_profile, config_dir),
        );

        // (d) Respawn each session under the new profile (reconstructing spawn config from
        // `ptyd.db` when `owo-ptyd` restarted) without duplicating env vars, storing secrets
        // in `spawn_configs`/`ptyd.db`, or aborting siblings.
        let mut restarted_sessions = Vec::new();
        let mut first_spawn_err: Option<PtydError> = None;
        for (sid, handoff_path) in &handoff_paths {
            let rec_opt = matching_by_id.get(sid.as_str()).copied();
            let has_matching_binding =
                rec_opt.is_some_and(|rec| rec.auth_bindings.iter().any(|b| b.provider == provider));
            let has_legacy_provider =
                rec_opt.is_some_and(|rec| rec.provider.as_deref() == Some(provider.as_str()));
            let updated_bindings = rec_opt
                .map(|rec| {
                    if has_matching_binding {
                        rebind_provider_profile(&rec.auth_bindings, &provider, &target_profile)
                    } else {
                        rec.auth_bindings.clone()
                    }
                })
                .unwrap_or_default();
            let reconstructed = rec_opt.and_then(|rec| self.spawn_config_for_record(rec).ok());
            if let Some(mut next_cfg) = reconstructed {
                let host_id = rec_opt.map_or(RESERVED_HOST_LOCAL, |r| r.host_id.as_str());
                let legacy_provider = rec_opt.and_then(|r| r.provider.as_deref());
                let legacy_profile = if has_legacy_provider {
                    Some(target_profile.as_str())
                } else {
                    rec_opt.and_then(|r| r.auth_profile.as_deref())
                };
                let (ephemeral_non_secret, ephemeral_secrets) = match self
                    .resolve_spawn_auth_bundle(
                        host_id,
                        &updated_bindings,
                        legacy_provider,
                        legacy_profile,
                    ) {
                    Ok(bundle) => bundle,
                    Err(err) => {
                        let _ = self.store.update_session_status(sid, "exited");
                        if first_spawn_err.is_none() {
                            first_spawn_err = Some(err);
                        }
                        continue;
                    }
                };
                next_cfg.initial_scrollback = match preserved_scrollbacks.remove(sid) {
                    Some(snap) => snap,
                    None => self.store.load_session_scrollback(sid)?.unwrap_or_default(),
                };
                next_cfg.env.retain(|(k, _)| {
                    k != "OWO_AUTH_PROVIDER" && k != "OWO_AUTH_PROFILE" && k != "OWO_HANDOFF_FILE"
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
                apply_env_overrides(&mut next_cfg.env, &extra_env);

                match LivePtySession::spawn_with_sinks_and_ephemeral_env_in_pool(
                    Arc::clone(&self.io_pool),
                    sid.clone(),
                    &next_cfg,
                    &ephemeral_non_secret,
                    ephemeral_secrets,
                    Some(self.log_tx.clone()),
                    Some(self.telemetry_tx.clone()),
                ) {
                    Ok(live) => {
                        let resume = build_handoff_resume_prompt(handoff_path, &target_profile);
                        let _ = live.write_input(resume.as_bytes());
                        next_cfg.initial_scrollback.clear();
                        self.live_ptys.insert(sid.clone(), live);
                        self.spawn_configs.insert(sid.clone(), next_cfg);
                        self.exited_telemetry_cleared.remove(sid);
                        self.cwd_ownership.remove(sid);
                        self.dynamic_titles.remove(sid);
                        let _ = self.store.update_session_status(sid, "running");
                        restarted_sessions.push(sid.clone());
                    }
                    Err(err) => {
                        let _ = self.store.update_session_status(sid, "exited");
                        if first_spawn_err.is_none() {
                            first_spawn_err = Some(err.into());
                        }
                        continue;
                    }
                }
            }
            if has_legacy_provider {
                self.store
                    .update_session_auth_profile(sid, Some(&target_profile))?;
            }
            if has_matching_binding {
                self.store
                    .update_session_auth_bindings(sid, &updated_bindings)?;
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
        self.dispatch_action_with_context(action, arguments, None, None)
    }

    /// Dispatches a `service.call` action against this [`PtydService`] with an optional Pillar 5
    /// single-use `approval_token` forwarded from `owod`.
    pub fn dispatch_action_with_approval(
        &mut self,
        action: &str,
        arguments: Map<String, Value>,
        approval_token: Option<&str>,
    ) -> Result<Map<String, Value>, PtydError> {
        self.dispatch_action_with_context(action, arguments, approval_token, None)
    }

    /// Dispatches a `service.call` action against this [`PtydService`] with an optional Pillar 5
    /// single-use `approval_token` and kernel-verified `caller_pid` forwarded from `owod`.
    pub fn dispatch_action_with_context(
        &mut self,
        action: &str,
        arguments: Map<String, Value>,
        approval_token: Option<&str>,
        caller_pid: Option<i32>,
    ) -> Result<Map<String, Value>, PtydError> {
        if let Some(token) = approval_token {
            if !owo_ctl::is_valid_approval_id(token) {
                return Err(PtydError::InvalidParams(
                    "invalid approval_token: expected apr_<16..64 lowercase hex>".into(),
                ));
            }
        }
        let _metric = owo_ctl::metrics::span("ptyd", "ptyd.action").with_field("action", action);
        let val = Value::Object(arguments);
        match action {
            "agent" => AgentCatalog::in_home(&self.config.artifact_home).dispatch(val),
            "helper" => self.helpers.dispatch_with_caller(val, caller_pid),
            "preset" => Catalog::beside(&self.config.db_path).dispatch(val),
            "session_create" => {
                let preset_id = val.get("preset_id").filter(|v| !v.is_null()).cloned();
                let mut params: CreateSessionParams = parse_args(val, action)?;
                let mut created = None;
                if let Some(id) = preset_id {
                    let id = id.as_str().ok_or_else(|| {
                        PtydError::InvalidParams("expected string preset_id".into())
                    })?;
                    if let Some(sid) = params
                        .session_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        if self.store.get_session(sid)?.is_some() {
                            return Err(PtydError::InvalidParams("duplicate session_id".into()));
                        }
                    }
                    let registry = AgentRegistry::load_from_owo_home(&self.config.artifact_home);
                    created = Catalog::beside(&self.config.db_path).prepare(
                        id,
                        &registry,
                        &mut params,
                    )?;
                }
                match self.create_session(params) {
                    Ok(view) => to_map(&view),
                    Err(err) => {
                        if let Some(dir) = created {
                            if let Err(cleanup) = std::fs::remove_dir(dir) {
                                eprintln!("ptyd: preserving failed session workspace: {cleanup}");
                            }
                        }
                        Err(err)
                    }
                }
            }
            "session_list" => {
                let params: SessionListParams = parse_args(val, action)?;
                let sessions = self.list_sessions_filtered(params.role.as_deref())?;
                to_map(&json!({ "sessions": sessions }))
            }
            "session_rename" => {
                let params: SessionRenameParams = parse_args(val, action)?;
                let view = self.rename_session(&params.session_id, &params.title)?;
                to_map(&view)
            }
            "session_move" => {
                let params: SessionMoveParams = parse_args(val, action)?;
                let view =
                    self.move_session_to_folder(&params.session_id, params.folder_id.as_deref())?;
                to_map(&view)
            }
            "session_set_cwd" => {
                let params: SessionSetCwdParams = parse_args(val, action)?;
                let view = self.set_session_cwd(&params.session_id, &params.cwd)?;
                to_map(&view)
            }
            "session_send" => {
                let params: SessionSendParams = parse_args(val, action)?;
                let written = self.send_input(&params.session_id, params.input.as_bytes())?;
                to_map(&json!({ "session_id": params.session_id, "bytes_written": written }))
            }
            "session_resize" => {
                let params: SessionResizeParams = parse_args(val, action)?;
                let cols = params.cols.max(1);
                let rows = params.rows.max(1);
                let xpixel = params.xpixel.unwrap_or(0);
                let ypixel = params.ypixel.unwrap_or(0);
                self.resize_session_with_pixels(&params.session_id, cols, rows, xpixel, ypixel)?;
                to_map(&json!({
                    "session_id": params.session_id,
                    "cols": cols,
                    "rows": rows,
                    "xpixel": xpixel,
                    "ypixel": ypixel
                }))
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
                let raw_text = String::from_utf8_lossy(slice);
                let text = if params.strip_ansi {
                    owo_ctl::strip_ansi(&raw_text)
                } else {
                    raw_text.into_owned()
                };
                let returned_bytes = if params.strip_ansi {
                    text.len()
                } else {
                    slice.len()
                };
                to_map(&json!({
                    "session_id": params.session_id,
                    "byte_len": total_bytes,
                    "returned_bytes": returned_bytes,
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
            "session_telemetry" => {
                let patch: SessionTelemetryPatch = parse_args(val, action)?;
                let outcome = self.update_session_telemetry(patch)?;
                to_map(&outcome)
            }
            "folder_create" => {
                let params: FolderCreateParams = parse_args(val, action)?;
                let folder_id = match params.folder_id.as_deref().map(str::trim) {
                    Some(id) if !id.is_empty() => id.to_owned(),
                    _ => self.allocate_folder_id(&params.name)?,
                };
                let rec = self.create_folder(&folder_id, &params.name, params.sort_order)?;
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
                let snap = self.boxes.register_box(
                    &params.host_id,
                    params.transport,
                    params.ssh_target,
                )?;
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
            "artifact_list" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct List {
                    session_id: Option<String>,
                }
                let args: List = parse_args(val, action)?;
                let scan = if let Some(ref id) = args.session_id {
                    self.drain_pty_telemetry();
                    let mut record = self
                        .store
                        .get_session(id)?
                        .ok_or_else(|| PtydError::NotFound("Unknown PTY session".into()))?;
                    self.sync_live_cwd_for_session(&mut record);
                    let home = self.config.artifact_home.clone();
                    let cwd = self
                        .spawn_configs
                        .get(&record.session_id)
                        .and_then(|cfg| cfg.cwd.clone())
                        .or_else(|| record.cwd.map(PathBuf::from).filter(|p| p.is_absolute()));
                    match cwd.filter(|_| record.host_id == RESERVED_HOST_LOCAL) {
                        Some(dir) => crate::artifacts::scan_session_artifacts_gated(
                            id,
                            &dir,
                            Some(&home),
                            25,
                            &mut self.tcc_gate,
                        ),
                        None => {
                            crate::artifacts::session_history_gated(&home, id, &mut self.tcc_gate)
                        }
                    }
                } else {
                    let dir = self.config.artifact_home.join("artifacts");
                    crate::artifacts::scan_artifacts_dir_gated(&dir, 25, &mut self.tcc_gate)
                };
                let mut payload = json!({"session_id": args.session_id, "files": scan.files});
                if scan.tcc_paused {
                    if let Some(obj) = payload.as_object_mut() {
                        obj.insert("tcc_paused".into(), Value::Bool(true));
                        if let Some(folder) = scan.paused_folder {
                            if let Some(slug) = folder.permission_slug() {
                                obj.insert("tcc_folder".into(), Value::String(slug.to_owned()));
                            }
                            if let Some(label) = folder.display_name() {
                                obj.insert(
                                    "tcc_folder_label".into(),
                                    Value::String(label.to_owned()),
                                );
                            }
                        }
                        if let Some(reason) = scan.paused_reason {
                            obj.insert(
                                "tcc_reason".into(),
                                Value::String(reason.as_str().to_owned()),
                            );
                        }
                    }
                }
                to_map(&payload)
            }
            "artifact_open" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Open {
                    path: PathBuf,
                }
                let args: Open = parse_args(val, action)?;
                to_map(&crate::artifacts::open(
                    &args.path,
                    self.config.command_runner.as_ref(),
                    &self.store,
                )?)
            }
            "artifact_pull" => {
                let params: ArtifactPullParams = parse_args(val, action)?;
                let outcome = self.pull_artifact(&params.artifact, params.ssh_target.as_deref())?;
                to_map(&outcome)
            }
            "file_push" => {
                let params: FilePushParams = parse_args(val, action)?;
                let outcome = self.push_file(
                    &params.host_id,
                    Path::new(&params.local_path),
                    params.remote_dest.as_deref(),
                    params.ssh_target.as_deref(),
                )?;
                to_map(&outcome)
            }
            "auth_handoff" => {
                let params: AuthHandoffParams = parse_args(val, action)?;
                let report = self.execute_auth_handoff_with_config_dir(
                    &params.provider,
                    &params.target_profile,
                    params.tier,
                    params.config_dir.as_deref(),
                )?;
                to_map(&report)
            }
            other => Err(PtydError::InvalidParams(format!(
                "unknown ptyd action '{other}'"
            ))),
        }
    }

    /// Builds a strictly bounded (`<= 4_096` B) read-only `StateTable` projection plus
    /// accurate [`SummaryState`] for `state.publish` (`ptyd.overview`).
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
        let has_attention = sessions.iter().any(|s| {
            s.telemetry.as_ref().is_some_and(|t| {
                matches!(
                    t.status,
                    Some(OscProgramStatusState::Blocked | OscProgramStatusState::Error)
                )
            })
        });
        let summary_state = if has_disconnected_box || has_attention {
            SummaryState::Alert
        } else if active_live > 0 {
            SummaryState::Working
        } else {
            SummaryState::Idle
        };

        let mut session_items: Vec<Value> = sessions
            .iter()
            .map(|s| {
                let mut item = Map::new();
                item.insert(
                    "id".to_owned(),
                    Value::String(truncate_chars(&s.session.session_id, 36)),
                );
                item.insert(
                    "title".to_owned(),
                    Value::String(truncate_chars(&s.session.title, 64)),
                );
                if let Some(dt) = s.dynamic_title.as_deref() {
                    item.insert(
                        "dynamic_title".to_owned(),
                        Value::String(truncate_chars(dt, 64)),
                    );
                }
                if s.title_pinned {
                    item.insert("title_pinned".to_owned(), Value::Bool(true));
                }
                item.insert(
                    "folder_id".to_owned(),
                    json!(s
                        .session
                        .folder_id
                        .as_deref()
                        .map(|f| truncate_chars(f, 24))),
                );
                item.insert(
                    "host_id".to_owned(),
                    Value::String(truncate_chars(&s.session.host_id, 24)),
                );
                item.insert("live".to_owned(), Value::Bool(s.live));
                item.insert("link_state".to_owned(), json!(s.link_state));
                item.insert(
                    "agent_profile".to_owned(),
                    Value::String(s.agent_profile.clone()),
                );
                item.insert("agent_capabilities".to_owned(), json!(s.agent_capabilities));
                if let Some(src) = s.telemetry_source {
                    item.insert("telemetry_source".to_owned(), json!(src));
                }
                if let Some(agent) = s.telemetry.as_ref().and_then(|t| t.agent.as_deref()) {
                    item.insert("agent".to_owned(), Value::String(truncate_chars(agent, 32)));
                }
                if let Some(ctx) = s.ctx_pct {
                    item.insert("ctx_pct".to_owned(), Value::from(ctx));
                }
                if let Some(kind) = s.telemetry.as_ref().and_then(|t| t.attention_kind) {
                    item.insert("attention_kind".to_owned(), json!(kind));
                }
                Value::Object(item)
            })
            .collect();

        let mut folder_items: Vec<Value> = folders
            .iter()
            .map(|f| {
                json!({
                    "folder_id": truncate_chars(&f.folder_id, 36),
                    "name": truncate_chars(&f.name, 32),
                    "sort_order": f.sort_order,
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
                "folders": folder_items,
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
            } else if !folder_items.is_empty() {
                let keep = folder_items.len() / 2;
                folder_items.truncate(keep);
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

    /// Builds a strictly bounded (`<= 4_096` B) per-session explicit telemetry projection
    /// (`ptyd.telemetry`) prioritizing sessions needing attention and most recently updated.
    pub fn build_telemetry_projection(
        &mut self,
    ) -> Result<(SummaryState, Map<String, Value>), PtydError> {
        self.drain_pty_telemetry();
        let total = self.telemetry.len();
        let has_attention = self.telemetry.values().any(|t| {
            matches!(
                t.status,
                Some(OscProgramStatusState::Blocked | OscProgramStatusState::Error)
            )
        });
        let summary_state = if has_attention {
            SummaryState::Alert
        } else if total > 0 {
            SummaryState::Working
        } else {
            SummaryState::Idle
        };

        let mut ordered: Vec<(String, SessionTelemetry)> = self
            .telemetry
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        ordered.sort_by_key(|(sid, t)| {
            let attention_rank = u8::from(!matches!(
                t.status,
                Some(OscProgramStatusState::Blocked | OscProgramStatusState::Error)
            ));
            (attention_rank, Reverse(t.updated_unix_ms), sid.clone())
        });

        let mut keep = ordered.len();
        let mut truncated = false;
        loop {
            let mut sessions_map = Map::with_capacity(keep);
            for (sid, t) in ordered.iter().take(keep) {
                let key = truncate_chars(sid, 64);
                if let Ok(val) = serde_json::to_value(t) {
                    sessions_map.insert(key, val);
                }
            }
            let candidate = to_map(&json!({
                "service_id": SERVICE_ID,
                "session_count": total,
                "truncated": truncated,
                "sessions": sessions_map,
            }))?;
            let encoded_len = serde_json::to_vec(&candidate).map_or(usize::MAX, |v| v.len());
            if encoded_len <= MAX_STATE_PAYLOAD_BYTES {
                return Ok((summary_state, candidate));
            }
            truncated = true;
            if keep == 0 {
                let minimal = to_map(&json!({
                    "service_id": SERVICE_ID,
                    "session_count": total,
                    "truncated": true,
                    "sessions": {}
                }))?;
                return Ok((summary_state, minimal));
            }
            keep = if keep > 4 { keep / 2 } else { keep - 1 };
        }
    }

    /// Builds a strictly bounded (`<= 4_096` B) active/latest explicit usage summary (`ptyd.usage`)
    /// automatically consumed by `owo-stats`.
    pub fn build_usage_projection(
        &mut self,
    ) -> Result<(SummaryState, Map<String, Value>), PtydError> {
        self.drain_pty_telemetry();
        let rank = |sid: &str, t: &SessionTelemetry| {
            (
                self.live_ptys
                    .get(sid)
                    .is_some_and(LivePtySession::is_alive),
                t.effective_ctx_pct().is_some() || t.quota.is_some(),
                t.updated_unix_ms,
                Reverse(sid.to_owned()),
            )
        };
        let selected = self
            .telemetry
            .iter()
            .max_by_key(|(sid, t)| rank(sid.as_str(), t))
            .map(|(sid, t)| (sid.clone(), t.clone()));

        let mut payload = Map::new();
        payload.insert("service_id".into(), Value::String(SERVICE_ID.to_owned()));
        payload.insert("source".into(), json!(TelemetrySource::Explicit));

        let summary_state = match selected {
            Some((sid, t)) => {
                payload.insert("session_id".into(), Value::String(truncate_chars(&sid, 64)));
                if let Some(ref agent) = t.agent {
                    payload.insert("agent".into(), Value::String(truncate_chars(agent, 32)));
                }
                if let Some(ref provider) = t.provider {
                    payload.insert(
                        "provider".into(),
                        Value::String(truncate_chars(provider, 32)),
                    );
                }
                if let Some(ref model) = t.model {
                    payload.insert("model".into(), Value::String(truncate_chars(model, 64)));
                }
                match t.effective_ctx_pct() {
                    Some(ctx) => {
                        payload.insert("ctx_pct".into(), Value::from(ctx));
                    }
                    None => {
                        payload.insert("ctx_pct".into(), Value::Null);
                    }
                }
                if let Some(ref quota) = t.quota {
                    if let Some(v) = quota.five_h_pct {
                        payload.insert("window_5h_pct".into(), Value::from(v));
                    }
                    if let Some(v) = quota.seven_d_pct {
                        payload.insert("window_7d_pct".into(), Value::from(v));
                    }
                }
                if let Some(cost) = t.cost_usd {
                    payload.insert("cost_usd".into(), json!(cost));
                }
                if let Some(tokens) = t.tokens {
                    if let Ok(tok_val) = serde_json::to_value(tokens) {
                        payload.insert("tokens".into(), tok_val);
                    }
                }
                if let Some(status) = t.status {
                    payload.insert("status".into(), json!(status));
                }
                payload.insert("updated_unix_ms".into(), Value::from(t.updated_unix_ms));

                if matches!(
                    t.status,
                    Some(OscProgramStatusState::Blocked | OscProgramStatusState::Error)
                ) {
                    SummaryState::Alert
                } else {
                    SummaryState::Working
                }
            }
            None => {
                payload.insert("clear".into(), Value::Bool(true));
                payload.insert("session_id".into(), Value::Null);
                payload.insert("ctx_pct".into(), Value::Null);
                payload.insert(
                    "updated_unix_ms".into(),
                    Value::from(crate::db::now_unix_ms()),
                );
                SummaryState::Idle
            }
        };

        let encoded_len = serde_json::to_vec(&payload).map_or(usize::MAX, |v| v.len());
        if encoded_len > MAX_STATE_PAYLOAD_BYTES {
            let mut minimal = Map::new();
            minimal.insert("service_id".into(), Value::String(SERVICE_ID.to_owned()));
            minimal.insert("source".into(), json!(TelemetrySource::Explicit));
            if let Some(ctx) = payload.get("ctx_pct").cloned() {
                minimal.insert("ctx_pct".into(), ctx);
            }
            return Ok((summary_state, minimal));
        }

        Ok((summary_state, payload))
    }
}

impl Drop for PtydService {
    fn drop(&mut self) {
        if let Err(err) = self.flush_dirty_sizes() {
            eprintln!("owo-ptyd: failed to flush dirty session sizes on drop: {err}");
        }
    }
}

fn apply_explicit_agent_profile(agent_profile: &mut String, explicit: Option<&SessionTelemetry>) {
    if agent_profile == "generic_shell" {
        if let Some(agent) = explicit
            .and_then(|t| t.agent.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            *agent_profile = agent.to_owned();
        }
    }
}

fn apply_status_transition(
    entry: &mut SessionTelemetry,
    status: OscProgramStatusState,
    preserve_kind: bool,
    preserve_msg: bool,
    preserve_progress: bool,
) {
    if status.is_clear() {
        entry.status = None;
        entry.attention_kind = None;
        entry.attention_message = None;
        entry.progress = None;
        return;
    }
    entry.status = Some(status);
    if status != OscProgramStatusState::Blocked && !preserve_kind {
        entry.attention_kind = None;
    }
    if !matches!(
        status,
        OscProgramStatusState::Blocked | OscProgramStatusState::Error
    ) && !preserve_msg
    {
        entry.attention_message = None;
    }
    if !matches!(
        status,
        OscProgramStatusState::Working | OscProgramStatusState::Blocked
    ) && !preserve_progress
    {
        entry.progress = None;
    }
}

fn apply_non_empty_patch_text(
    field: &'static str,
    patch: &PatchField<String>,
    slot: &mut Option<String>,
) -> Result<(), PtydError> {
    match patch {
        PatchField::Unchanged => Ok(()),
        PatchField::Clear => {
            *slot = None;
            Ok(())
        }
        PatchField::Set(raw) => {
            if raw.trim().is_empty() {
                return Err(PtydError::InvalidParams(format!(
                    "telemetry field `{field}` must not be empty"
                )));
            }
            *slot = Some(raw.clone());
            Ok(())
        }
    }
}

fn merge_token_usage(dst: &mut TokenUsage, inc: TokenUsage) {
    if inc.input.is_some() {
        dst.input = inc.input;
    }
    if inc.output.is_some() {
        dst.output = inc.output;
    }
    if inc.cache_read.is_some() {
        dst.cache_read = inc.cache_read;
    }
    if inc.cache_write.is_some() {
        dst.cache_write = inc.cache_write;
    }
    if inc.context_used.is_some() {
        dst.context_used = inc.context_used;
    }
    if inc.context_window.is_some() {
        dst.context_window = inc.context_window;
    }
}

fn is_telemetry_empty(t: &SessionTelemetry) -> bool {
    t.agent.is_none()
        && t.provider.is_none()
        && t.model.is_none()
        && t.ctx_pct.is_none()
        && t.tokens.as_ref().is_none_or(TokenUsage::is_empty)
        && t.cost_usd.is_none()
        && t.status.is_none()
        && t.attention_kind.is_none()
        && t.attention_message.is_none()
        && t.progress.is_none()
        && t.resume_id.is_none()
        && t.quota.is_none()
}

fn resolve_agent_profile(
    builtin_id: &str,
    program: &str,
    args: &[String],
    fg_proc: Option<&str>,
    provider: Option<&str>,
    registry: &AgentRegistry,
) -> String {
    if builtin_id != "generic_shell" {
        return builtin_id.to_owned();
    }
    if let Some(manifest) = registry.match_process(program, args, fg_proc) {
        return manifest.id.clone();
    }
    if let Some(raw_provider) = provider {
        if let Ok(slug) = validate_agent_kind(raw_provider) {
            if slug != "shell" {
                return slug;
            }
        }
    }
    "generic_shell".to_owned()
}

fn parse_stream_purpose(purpose: &str) -> (&str, ReplayFraming) {
    if let Some(sid) = purpose.strip_prefix(PTY_FRAMED_STREAM_PURPOSE_PREFIX) {
        (sid, ReplayFraming::Framed)
    } else if let Some(sid) = purpose.strip_prefix(PTY_STREAM_PURPOSE_PREFIX) {
        (sid, ReplayFraming::Raw)
    } else {
        (purpose, ReplayFraming::Raw)
    }
}

fn remove_stale_sockets_in_dir(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let dir_deadline = Instant::now() + Duration::from_secs(1);
    for entry in entries.flatten() {
        if Instant::now() >= dir_deadline {
            break;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_socket() {
            continue;
        }
        let probe_budget = dir_deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(100));
        if is_unix_socket_stale_nonblocking(&path, probe_budget) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Probes an `AF_UNIX` socket non-blockingly with a bounded timeout so a hung ControlMaster
/// with a full listen backlog can never wedge `owo-ptyd`. Returns `true` only when the socket
/// is confirmed unconnectable (`ECONNREFUSED` / `ENOENT`).
fn is_unix_socket_stale_nonblocking(path: &Path, timeout: Duration) -> bool {
    use std::os::unix::ffi::OsStrExt;

    let raw_bytes = path.as_os_str().as_bytes();
    // SAFETY: zeroed `sockaddr_un` is valid; check length before copying path bytes.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if raw_bytes.is_empty() || raw_bytes.len() >= addr.sun_path.len() || raw_bytes.contains(&0) {
        return false;
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, &src) in addr.sun_path.iter_mut().zip(raw_bytes.iter()) {
        *dst = src as libc::c_char;
    }

    // SAFETY: opening a local `AF_UNIX` stream socket requires no network entitlement.
    let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw_fd < 0 {
        return false;
    }
    // SAFETY: `raw_fd` is a freshly created valid file descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    if set_fd_cloexec(fd.as_raw_fd()).is_err() {
        return false;
    }
    // SAFETY: set `O_NONBLOCK` on our freshly created probe socket.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        return false;
    }

    let addr_len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    // SAFETY: `addr` is a properly populated `sockaddr_un` valid for the duration of `connect`.
    let rc = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
            addr_len,
        )
    };
    if rc == 0 {
        return false;
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ECONNREFUSED | libc::ENOENT) => true,
        Some(libc::EINPROGRESS | libc::EAGAIN) => {
            if let Ok(ready) = wait_ready(fd.as_raw_fd(), PollInterest::Writable, timeout) {
                if ready.writable || ready.hangup {
                    let mut so_err: libc::c_int = 0;
                    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                    // SAFETY: `so_err` is writable `c_int` matching `len`.
                    let g_rc = unsafe {
                        libc::getsockopt(
                            fd.as_raw_fd(),
                            libc::SOL_SOCKET,
                            libc::SO_ERROR,
                            (&mut so_err as *mut libc::c_int).cast::<libc::c_void>(),
                            &mut len,
                        )
                    };
                    return g_rc == 0 && matches!(so_err, libc::ECONNREFUSED | libc::ENOENT);
                }
            }
            false
        }
        _ => false,
    }
}

fn rebind_provider_profile(
    bindings: &[AuthBinding],
    provider: &str,
    target_profile: &str,
) -> Vec<AuthBinding> {
    bindings
        .iter()
        .map(|b| {
            if b.provider == provider {
                AuthBinding {
                    provider: b.provider.clone(),
                    profile: Some(target_profile.to_owned()),
                }
            } else {
                b.clone()
            }
        })
        .collect()
}

fn merge_handoff_env(
    base: Vec<(String, String)>,
    overrides: Vec<(String, String)>,
) -> Vec<(String, String)> {
    let mut out = base;
    apply_env_overrides(&mut out, &overrides);
    out
}

fn apply_env_overrides(target: &mut Vec<(String, String)>, overrides: &[(String, String)]) {
    for (k, v) in overrides {
        target.retain(|(existing_k, _)| existing_k != k);
        target.push((k.clone(), v.clone()));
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
        "session_create" | "session_rename" | "session_move" | "session_set_cwd"
        | "session_close" | "auth_handoff" => Some("ptyd.session.changed"),
        "folder_create" | "folder_rename" | "folder_delete" => Some("ptyd.folder.changed"),
        "box_register" | "box_wake" | "box_probe" | "reconnect" => Some("ptyd.link.changed"),
        _ => None,
    }
}

#[derive(Clone, Default)]
struct ControlWakerSlot(Arc<Mutex<Option<FdPollerWaker>>>);

impl ControlWakerSlot {
    fn set(&self, waker: Option<FdPollerWaker>) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = waker;
        }
    }

    fn wake(&self) {
        let waker = self.0.lock().ok().and_then(|g| g.clone());
        if let Some(w) = waker {
            let _ = w.wake();
        }
    }
}

struct ControlWakerGuard<'a>(&'a ControlWakerSlot);

impl Drop for ControlWakerGuard<'_> {
    fn drop(&mut self) {
        self.0.set(None);
    }
}

struct ExitNotifier {
    exited: Arc<AtomicBool>,
    exit_waker: Option<WakePipeWaker>,
}

impl Drop for ExitNotifier {
    fn drop(&mut self) {
        self.exited.store(true, Ordering::Release);
        if let Some(ref waker) = self.exit_waker {
            let _ = waker.wake();
        }
    }
}

fn spawn_wake_relay<T: Send + 'static>(
    thread_name: &str,
    rx: Receiver<T>,
    queue: Arc<Mutex<VecDeque<T>>>,
    max_len: Option<usize>,
    waker: ControlWakerSlot,
) -> Result<JoinHandle<()>, PtydError> {
    let cap = max_len.map(|n| n.max(1));
    thread::Builder::new()
        .name(thread_name.to_owned())
        .spawn(move || {
            while let Ok(item) = rx.recv() {
                if let Ok(mut guard) = queue.lock() {
                    if let Some(limit) = cap {
                        if guard.len() >= limit {
                            let _ = guard.pop_front();
                        }
                    }
                    guard.push_back(item);
                }
                waker.wake();
            }
        })
        .map_err(|source| PtydError::Io {
            context: format!("spawn {thread_name} thread"),
            source,
        })
}

struct ControlLoopState {
    service: Arc<Mutex<PtydService>>,
    rpc_slot: HostRpcSlot<UnixStream>,
    log_queue: Arc<Mutex<VecDeque<PtyLogChunk>>>,
    close_tx: Sender<u32>,
    close_queue: Arc<Mutex<VecDeque<u32>>>,
    next_close_token: Arc<AtomicU32>,
    control_waker: ControlWakerSlot,
    shutdown: Arc<AtomicBool>,
    reactor_wakeups: Arc<AtomicU64>,
    // Persisted across hub reconnects so an in-flight helper turn continues publishing approval
    // updates after `owod` restarts.
    active_helper_deadlines: HashMap<u64, Instant>,
    clock: UptimeClock,
}

struct DaemonLoopCtx {
    socket_path: PathBuf,
    control: ControlLoopState,
    exited: Arc<AtomicBool>,
    exit_waker: Option<WakePipeWaker>,
    connected: Arc<AtomicBool>,
    halted: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
    registrations: Arc<AtomicU64>,
}

/// Independent LaunchAgent daemon host connecting outbound-only to `owod.sock`, surviving
/// `owod` and `OwO Mux` restarts without dropping active PTYs or scrollback.
pub struct PtydDaemon {
    service: Option<Arc<Mutex<PtydService>>>,
    shutdown: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    halted: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
    registrations: Arc<AtomicU64>,
    reactor_wakeups: Arc<AtomicU64>,
    control_waker: ControlWakerSlot,
    worker: Option<JoinHandle<()>>,
    relay_workers: Vec<JoinHandle<()>>,
}

impl PtydDaemon {
    /// Starts the background outbound `owod.sock` connection + reconnect loop owning `service`.
    pub fn start(socket_path: PathBuf, service: PtydService) -> Result<Self, PtydError> {
        Self::start_with_exit_waker(socket_path, service, None)
    }

    /// Starts the background `owod.sock` reconnect loop with an optional [`WakePipeWaker`]
    /// signaled as soon as the worker exits (allowing `owo-ptyd serve` to wait with `0 Hz`
    /// idle wakeups instead of polling `is_finished()`).
    pub fn start_with_exit_waker(
        socket_path: PathBuf,
        mut service: PtydService,
        exit_waker: Option<WakePipeWaker>,
    ) -> Result<Self, PtydError> {
        let rpc_slot = HostRpcSlot::new();
        if !service.has_custom_workspace_resolver {
            service.config.workspace_resolver =
                Arc::new(OwodWorkspaceResolver::with_rpc_slot(rpc_slot.clone()));
        }
        if service.config.auth_hook.is_noop() {
            service.config.auth_hook =
                Arc::new(OwodAuthRotationHook::with_rpc_slot(rpc_slot.clone()));
        }
        if service.config.auth_ref_resolver.is_unconfigured() {
            service.config.auth_ref_resolver =
                Arc::new(OwodAuthRefResolver::with_rpc_slot(rpc_slot.clone()));
        }
        let queue_cap = service.config.log_queue_capacity.max(1);
        let raw_log_rx = service.take_log_receiver_for_daemon()?;
        let raw_telemetry_rx = service.take_telemetry_receiver_for_daemon();
        let telemetry_queue = Arc::clone(&service.telemetry_queue);
        let log_queue = Arc::new(Mutex::new(VecDeque::new()));
        let (close_tx, raw_close_rx) = mpsc::channel::<u32>();
        let close_queue = Arc::new(Mutex::new(VecDeque::new()));
        let next_close_token = Arc::new(AtomicU32::new(1));
        let control_waker = ControlWakerSlot::default();

        let service = Arc::new(Mutex::new(service));
        let shutdown = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));
        let connected = Arc::new(AtomicBool::new(false));
        let halted = Arc::new(AtomicBool::new(false));
        let last_error = Arc::new(Mutex::new(None));
        let registrations = Arc::new(AtomicU64::new(0));
        let reactor_wakeups = Arc::new(AtomicU64::new(0));

        let mut relay_workers = Vec::with_capacity(3);
        let start_result: Result<JoinHandle<()>, PtydError> = (|| {
            relay_workers.push(spawn_wake_relay(
                "owo-ptyd-log-wake",
                raw_log_rx,
                Arc::clone(&log_queue),
                Some(queue_cap),
                control_waker.clone(),
            )?);
            if let Some(tel_rx) = raw_telemetry_rx {
                relay_workers.push(spawn_wake_relay(
                    "owo-ptyd-tel-wake",
                    tel_rx,
                    telemetry_queue,
                    Some(queue_cap.max(256)),
                    control_waker.clone(),
                )?);
            }
            relay_workers.push(spawn_wake_relay(
                "owo-ptyd-close-wake",
                raw_close_rx,
                Arc::clone(&close_queue),
                None,
                control_waker.clone(),
            )?);

            let ctx = DaemonLoopCtx {
                socket_path,
                control: ControlLoopState {
                    service: Arc::clone(&service),
                    rpc_slot,
                    log_queue,
                    close_tx,
                    close_queue,
                    next_close_token,
                    control_waker: control_waker.clone(),
                    shutdown: Arc::clone(&shutdown),
                    reactor_wakeups: Arc::clone(&reactor_wakeups),
                    active_helper_deadlines: HashMap::new(),
                    clock: UptimeClock::new(),
                },
                exited: Arc::clone(&exited),
                exit_waker,
                connected: Arc::clone(&connected),
                halted: Arc::clone(&halted),
                last_error: Arc::clone(&last_error),
                registrations: Arc::clone(&registrations),
            };
            thread::Builder::new()
                .name("owo-ptyd-host".to_owned())
                .spawn(move || {
                    if let Err(err) =
                        owo_ctl::set_current_thread_qos(owo_ctl::ThreadQos::UserInteractive)
                    {
                        eprintln!(
                            "owo-ptyd: failed to set UserInteractive QoS on owo-ptyd-host: {err}"
                        );
                    }
                    daemon_reconnect_loop(ctx);
                })
                .map_err(|source| PtydError::Io {
                    context: "spawn owo-ptyd daemon thread".into(),
                    source,
                })
        })();

        let worker = match start_result {
            Ok(worker) => worker,
            Err(err) => {
                drop(service);
                for h in relay_workers {
                    let _ = h.join();
                }
                return Err(err);
            }
        };

        Ok(Self {
            service: Some(service),
            shutdown,
            exited,
            connected,
            halted,
            last_error,
            registrations,
            reactor_wakeups,
            control_waker,
            worker: Some(worker),
            relay_workers,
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

    /// Returns `true` when the background `owod` worker thread has exited (either on clean
    /// `lifecycle.quit`/shutdown or terminal `SecurityHalted`).
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.exited.load(Ordering::Acquire)
            || self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Returns `true` when clean shutdown was requested (either externally or via `lifecycle.quit`).
    #[must_use]
    pub fn is_shutdown_requested(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    /// Total number of successful `service.register` handshakes across `owod` restarts.
    #[must_use]
    pub fn registration_count(&self) -> u64 {
        self.registrations.load(Ordering::Acquire)
    }

    /// Total number of [`owo_ctl::EventReactor::wait`] returns observed by the control loop across
    /// connected hub sessions (used to verify `0 Hz` idle wakeups).
    #[must_use]
    pub fn reactor_wakeups(&self) -> u64 {
        self.reactor_wakeups.load(Ordering::Acquire)
    }

    /// Requests clean shutdown of the `owod` loop, checkpoints all live session scrollbacks
    /// into `ptyd.db`, and terminates live PTYs on drop.
    pub fn stop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.control_waker.wake();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
            if let Some(ref svc) = self.service {
                if let Ok(mut guard) = svc.lock() {
                    if let Err(err) = guard.flush_dirty_sizes() {
                        eprintln!("owo-ptyd: failed to flush dirty session sizes on stop: {err}");
                    }
                    guard.checkpoint_all_live_scrollbacks();
                }
            }
        }
        // A stopped daemon is no longer the `ptyd.db` writer; release the flock so a
        // subsequent in-process restart can acquire it.
        self.service = None;
    }
}

impl Drop for PtydDaemon {
    fn drop(&mut self) {
        self.stop();
        // Drop `service` (releasing live PTYs + `log_tx` / `telemetry_tx` / viewer `close_tx`)
        // before joining the blocking wake-relay threads so all receivers close immediately.
        self.service = None;
        for handle in self.relay_workers.drain(..) {
            let _ = handle.join();
        }
    }
}

fn daemon_reconnect_loop(ctx: DaemonLoopCtx) {
    let DaemonLoopCtx {
        socket_path,
        mut control,
        exited,
        exit_waker,
        connected,
        halted,
        last_error,
        registrations,
    } = ctx;
    let _exit_notifier = ExitNotifier { exited, exit_waker };

    let mut runner = ProductDaemonRunner::new_uptime(
        BackoffConfig::default(),
        0x5054_5944_u64 ^ u64::from(std::process::id()),
    )
    .with_socket_path(&socket_path);
    let mut last_logged_err: Option<String> = None;
    let shutdown = Arc::clone(&control.shutdown);
    let service = Arc::clone(&control.service);

    let exit = match runner.run_stateful::<_, _, CtlError, _, _>(
        &shutdown,
        &mut control,
        |_, session_state| match connect_and_register(&socket_path, &service, session_state) {
            Ok(session) => {
                last_logged_err = None;
                connected.store(true, Ordering::Release);
                registrations.fetch_add(1, Ordering::AcqRel);
                Ok(session)
            }
            Err(CtlError::LockPoisoned) => {
                connected.store(false, Ordering::Release);
                if let Ok(mut slot) = last_error.lock() {
                    *slot = Some(CtlError::LockPoisoned.to_string());
                }
                Err(DaemonStepError::Fatal(CtlError::LockPoisoned))
            }
            Err(err) => {
                connected.store(false, Ordering::Release);
                let msg = err.to_string();
                if let Ok(mut slot) = last_error.lock() {
                    *slot = Some(msg.clone());
                }
                if last_logged_err.as_deref() != Some(msg.as_str()) {
                    eprintln!("owo-ptyd: hub connect/register failed: {msg}");
                    last_logged_err = Some(msg);
                }
                Err(DaemonStepError::Ctl(err))
            }
        },
        |control, session_state, host| {
            let outcome = serve_control_loop(host, control, session_state);
            connected.store(false, Ordering::Release);
            if let Ok(mut guard) = service.lock() {
                if let Err(err) = guard.flush_dirty_sizes() {
                    eprintln!(
                        "owo-ptyd: failed to flush dirty session sizes after disconnect: {err}"
                    );
                }
            }
            if matches!(outcome, SessionExit::Error(CtlError::LockPoisoned)) {
                return Err(DaemonStepError::Fatal(CtlError::LockPoisoned));
            }
            Ok(outcome)
        },
    ) {
        Ok(exit) => exit,
        Err(_) => RunnerExit::Shutdown,
    };

    if exit == RunnerExit::SecurityHalted {
        if let Some(err) = runner.last_error() {
            if let Ok(mut slot) = last_error.lock() {
                *slot = Some(err.to_string());
            }
        }
        halted.store(true, Ordering::Release);
    }
    connected.store(false, Ordering::Release);
}

fn connect_and_register(
    socket_path: &Path,
    service: &Arc<Mutex<PtydService>>,
    session_state: &mut DaemonSessionState,
) -> Result<DaemonHost<UnixStream>, CtlError> {
    let hello = HelloParams::product(
        SERVICE_ID,
        env!("CARGO_PKG_VERSION"),
        &["state", "streams"],
        &[FEATURE_SCM_RIGHTS],
    );
    let reg = RegisterParams {
        service_id: SERVICE_ID.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        pid: std::process::id(),
        host_id: None,
        capabilities: vec!["state".to_owned(), "streams".to_owned()],
        abilities: build_ability_manifest(),
        extra: Map::new(),
    };

    let (host, ()) = DaemonHost::connect_and_init_with_state(
        socket_path,
        Duration::from_secs(2),
        &PeerAuthPolicy::default(),
        &hello,
        session_state,
        |host| -> Result<(), CtlError> {
            host.set_drain_unexpected_stream_fds(false);
            let mut applied_config_rev = host.hello().snapshot.config_rev;
            // Import the old config before exposing the owner. An empty catalog records
            // intentional deletion, so a restart can never resurrect removed entries.
            let catalog = service
                .lock()
                .map(|guard| Catalog::beside(&guard.config.db_path))
                .map_err(|_| CtlError::LockPoisoned)?;
            if catalog
                .missing()
                .map_err(|e| CtlError::InvalidFrame(e.to_string()))?
            {
                let mut params = Map::new();
                params.insert("key".into(), json!("mux.session_presets"));
                match host.call("config.get", params) {
                    Ok(config) => {
                        if let Some(rev) = config.get("config_rev").and_then(Value::as_u64) {
                            applied_config_rev = applied_config_rev.max(rev);
                        }
                        if let Some(entries) = config.get("value").filter(|v| !v.is_null()) {
                            catalog
                                .import_legacy(entries)
                                .map_err(|e| CtlError::InvalidFrame(e.to_string()))?;
                        }
                    }
                    Err(_) if host.has_pending_exit() => return Ok(()),
                    Err(err) => return Err(err),
                }
            }
            // Subscribe to `auth:permissions.local` and `config.changed` BEFORE `service.register` so no
            // inbound `service.call` or `stream.open` can race with the watch round-trip; `DaemonHost`
            // buffers interleaved frames and auto-resyncs on transition gaps.
            match host.watch_state_with_cursor(
                Some("auth".to_owned()),
                Some("permissions.local".to_owned()),
                None,
            ) {
                Ok(watch_out) => {
                    apply_ptyd_permissions_snapshot(service, &watch_out.result.snapshot);
                }
                Err(_) if host.has_pending_exit() => return Ok(()),
                Err(err) if owo_ctl::is_security_error(&err) => return Err(err),
                Err(_) => {}
            }
            match host.subscribe_events_with_cursor(vec!["config.changed".to_owned()]) {
                Ok(sub_out) => {
                    if sub_out.resync_required {
                        match host.resync_state_and_config(&[(
                            Some("auth".to_owned()),
                            Some("permissions.local".to_owned()),
                        )]) {
                            Ok(snap) => {
                                apply_ptyd_permissions_snapshot(service, &snap.state_entries);
                                if let Some(rev) = snap.config_rev {
                                    applied_config_rev = applied_config_rev.max(rev);
                                }
                            }
                            Err(_) if host.has_pending_exit() => return Ok(()),
                            Err(err) if owo_ctl::is_security_error(&err) => return Err(err),
                            Err(_) => {}
                        }
                    }
                }
                Err(_) if host.has_pending_exit() => return Ok(()),
                Err(err) if owo_ctl::is_security_error(&err) => return Err(err),
                Err(_) => {}
            }

            if let Err(err) = host.register(&reg).map(|_| ()) {
                if host.has_pending_exit() {
                    return Ok(());
                }
                return Err(err);
            }

            if let Ok(mut guard) = service.lock() {
                if let Ok((summary_state, payload)) = guard.build_state_projection() {
                    write_state_publish_notify(host, STATE_KEY_OVERVIEW, summary_state, payload);
                }
                if let Ok((summary_state, payload)) = guard.build_telemetry_projection() {
                    write_state_publish_notify(host, STATE_KEY_TELEMETRY, summary_state, payload);
                }
                if guard.should_publish_usage() {
                    if let Ok((summary_state, payload)) = guard.build_usage_projection() {
                        write_state_publish_notify(host, STATE_KEY_USAGE, summary_state, payload);
                    }
                }
                let (approval_summary, approval_payload) =
                    guard.helpers.build_approvals_projection();
                write_state_publish_notify(
                    host,
                    STATE_KEY_HELPER_APPROVALS,
                    approval_summary,
                    approval_payload,
                );
            }
            let _ = host.publish_config_applied(SERVICE_ID, applied_config_rev);
            Ok(())
        },
    )?;

    Ok(host)
}

fn apply_ptyd_permissions_snapshot(
    service: &Arc<Mutex<PtydService>>,
    entries: &[owo_ctl::StateEntry],
) {
    for entry in entries {
        if entry.service_id == "auth" && entry.key == "permissions.local" {
            if let Ok(mut guard) = service.lock() {
                guard.sync_tcc_from_permissions_payload(&entry.payload);
            }
        }
    }
}

struct RpcSlotGuard<'a> {
    slot: &'a HostRpcSlot<UnixStream>,
    session_state: &'a mut DaemonSessionState,
}

impl Drop for RpcSlotGuard<'_> {
    fn drop(&mut self) {
        if let Some(mut host) = self.slot.take() {
            let preserved_idem = std::mem::take(&mut self.session_state.idempotency);
            host.set_idempotency(preserved_idem);
            host.save_session_state(self.session_state);
        }
    }
}

/// Processes incoming `service.call`, `stream.open` (+ `SCM_RIGHTS` FD), `ping`,
/// `lifecycle.quit`, and `hub.draining` frames from `owod` over [`DaemonHost`] + [`HostRpcSlot`]
/// so outbound workspace/auth lookups multiplex on the persistent session (zero ephemeral client
/// sockets) while keeping `0 Hz` idle wakeups on [`owo_ctl::EventReactor`].
fn serve_control_loop(
    mut host: DaemonHost<UnixStream>,
    state: &mut ControlLoopState,
    session_state: &mut DaemonSessionState,
) -> SessionExit {
    const HELPER_POLL_INTERVAL: Duration = Duration::from_millis(50);

    if let Some(exit) = host.take_pending_exit() {
        host.save_session_state(session_state);
        return exit;
    }

    // Keep `idempotency` outside `rpc_slot` while serving so `handle_service_call` can execute
    // re-entrant `rpc_slot.call(...)` workspace/auth lookups without holding the slot mutex.
    session_state.idempotency = host.take_idempotency();
    if let Err(err) = state.rpc_slot.install(host) {
        return SessionExit::Error(err);
    }
    let slot_guard = RpcSlotGuard {
        slot: &state.rpc_slot,
        session_state,
    };
    let _waker_guard = ControlWakerGuard(&state.control_waker);

    if let Ok(mut queue) = state.close_queue.lock() {
        queue.clear();
    }

    let mut active_streams: HashMap<u32, u32> = HashMap::new();
    let outcome = match state.rpc_slot.run_reactor_with_options::<CtlError, _, _>(
        &state.shutdown,
        ReactorOptions {
            wake_fd: None,
            extra_fds: &[],
            wakeups_counter: Some(&state.reactor_wakeups),
        },
        |waker| state.control_waker.set(Some(waker)),
        |rpc_slot, step| match step {
            ReactorStep::Tick => {
                let Ok((close_ok, has_more_closes, logs_ok, has_more_logs)) =
                    rpc_slot.with_host(|h| {
                        let (c_ok, more_c) =
                            drain_and_emit_stream_closes(h, &state.close_queue, &mut active_streams);
                        let (l_ok, more_l) = if c_ok {
                            drain_and_emit_pty_logs(h, &state.log_queue)
                        } else {
                            (false, false)
                        };
                        (c_ok, more_c, l_ok, more_l)
                    })
                else {
                    return Ok(StepAction::Exit(SessionExit::Disconnected));
                };
                if !close_ok || !logs_ok {
                    return Ok(StepAction::Exit(SessionExit::Disconnected));
                }

                let mut maintenance_wait = None;
                if let Ok(mut guard) = state.service.lock() {
                    let now = Instant::now();
                    if let Err(err) = guard.flush_dirty_sizes_if_due(now) {
                        eprintln!("owo-ptyd: failed to flush dirty session sizes: {err}");
                    }
                    guard.drain_pty_telemetry_at(now);
                    let publish_due = guard.take_due_telemetry_publish(now);
                    let approval_updates = guard.helpers.take_approval_updates();
                    maintenance_wait = guard.next_maintenance_deadline(now);
                    drop(guard);
                    if publish_due || approval_updates.is_some() {
                        // Build projections before acquiring `rpc_slot` to preserve strict `service -> rpc_slot` lock ordering.
                        let bundle = publish_due
                            .then(|| build_telemetry_bundle_projections(&state.service));
                        let _ = rpc_slot.with_host(|h| {
                            if let Some(bundle) = bundle {
                                write_telemetry_bundle_notify(h, bundle);
                            }
                            if let Some(updates) = approval_updates {
                                publish_helper_approval_updates_notify(h, updates);
                            }
                        });
                    }
                }

                let now = Instant::now();
                state
                    .active_helper_deadlines
                    .retain(|_, deadline| *deadline > now);
                let mut wait_timeout = maintenance_wait;
                if !state.active_helper_deadlines.is_empty() {
                    wait_timeout = Some(match wait_timeout {
                        Some(d) => d.min(HELPER_POLL_INTERVAL),
                        None => HELPER_POLL_INTERVAL,
                    });
                }
                if has_more_logs || has_more_closes {
                    wait_timeout = Some(Duration::ZERO);
                }
                Ok(StepAction::Wait(wait_timeout))
            }
            ReactorStep::ExtraFd { .. } => Ok(StepAction::Continue),
            ReactorStep::Event(host_ev) => {
                match host_ev {
                    HostEvent::Exit(exit) => return Ok(StepAction::Exit(exit)),
                    HostEvent::StreamOpen(PendingStreamOpen { notify, fd, .. }) => {
                        let expected_stream_id = notify.stream_id;
                        let fd_kind = resolve_stream_fd_kind(&notify).unwrap_or(StreamFdKind::Socket);
                        let purpose = notify.purpose;
                        if fd_kind == StreamFdKind::Socket {
                            let mut close_token =
                                state.next_close_token.fetch_add(1, Ordering::Relaxed);
                            while active_streams.contains_key(&close_token) {
                                close_token =
                                    state.next_close_token.fetch_add(1, Ordering::Relaxed);
                            }
                            active_streams.insert(close_token, expected_stream_id);
                            let attached = state.service.lock().ok().is_some_and(|guard| {
                                guard
                                    .attach_stream_fd_with_close(
                                        &purpose,
                                        fd,
                                        true,
                                        Some((close_token, state.close_tx.clone())),
                                    )
                                    .is_ok()
                            });
                            if !attached {
                                active_streams.remove(&close_token);
                                if !rpc_slot
                                    .with_host(|h| {
                                        emit_stream_close_notify(
                                            h,
                                            expected_stream_id,
                                            "attach_failed",
                                        )
                                    })
                                    .unwrap_or(false)
                                {
                                    return Ok(StepAction::Exit(SessionExit::Disconnected));
                                }
                            }
                        } else {
                            drop(fd);
                            if !rpc_slot
                                .with_host(|h| {
                                    emit_stream_close_notify(
                                        h,
                                        expected_stream_id,
                                        "unsupported_fd_kind",
                                    )
                                })
                                .unwrap_or(false)
                            {
                                return Ok(StepAction::Exit(SessionExit::Disconnected));
                            }
                        }
                    }
                    HostEvent::Notify {
                        method,
                        params: _,
                        sync,
                        ..
                    } if matches!(sync, SyncStep::ResyncRequired) && method != "stream.open" => {
                        let resync = rpc_slot.with_host(|h| {
                            h.resync_state_and_config(&[(
                                Some("auth".to_owned()),
                                Some("permissions.local".to_owned()),
                            )])
                        });
                        match resync {
                            Ok(Ok(snap)) => {
                                apply_ptyd_permissions_snapshot(&state.service, &snap.state_entries);
                                if let Some(rev) = snap.config_rev {
                                    let _ = rpc_slot
                                        .with_host(|h| h.publish_config_applied(SERVICE_ID, rev));
                                }
                            }
                            Ok(Err(err)) if owo_ctl::is_security_error(&err) => {
                                return Err(err);
                            }
                            Ok(Err(_)) => {
                                if let Ok(Some(exit)) =
                                    rpc_slot.with_host(DaemonHost::take_pending_exit)
                                {
                                    return Ok(StepAction::Exit(exit));
                                }
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    HostEvent::Notify { method, params, .. } if method == "state.delta" => {
                        if params.get("service_id").and_then(Value::as_str) == Some("auth")
                            && params.get("key").and_then(Value::as_str)
                                == Some("permissions.local")
                        {
                            if let Ok(mut guard) = state.service.lock() {
                                if params.get("removed") == Some(&Value::Bool(true)) {
                                    guard.tcc_gate_mut().set_dr_state(TccDrState::Unaudited);
                                } else if let Some(payload) =
                                    params.get("payload").and_then(Value::as_object)
                                {
                                    guard.sync_tcc_from_permissions_payload(payload);
                                }
                            }
                        }
                    }
                    HostEvent::Notify { method, params, .. }
                        if method == "event.emit"
                            || method == "events.emit"
                            || method == "config.changed" =>
                    {
                        if let Some(rev) = owo_ctl::extract_config_changed_payload(&method, &params)
                            .and_then(|p| p.get("config_rev"))
                            .and_then(Value::as_u64)
                        {
                            let _ = rpc_slot.with_host(|h| {
                                h.publish_unrelated_config_rev_if_clean(SERVICE_ID, rev)
                            });
                        }
                    }
                    HostEvent::Notify { method, params, .. } if method == "stream.open" => {
                        let Ok(notify) =
                            serde_json::from_value::<StreamOpenNotify>(Value::Object(params))
                        else {
                            return Ok(StepAction::Exit(SessionExit::Disconnected));
                        };
                        if notify.validate().is_err() {
                            return Ok(StepAction::Exit(SessionExit::Disconnected));
                        }
                        if !rpc_slot
                            .with_host(|h| {
                                emit_stream_close_notify(
                                    h,
                                    notify.stream_id,
                                    "unsupported_transport",
                                )
                            })
                            .unwrap_or(false)
                        {
                            return Ok(StepAction::Exit(SessionExit::Disconnected));
                        }
                    }
                    HostEvent::Request { id, method, params } if method == "service.call" => {
                        let helper_op = if params.get("action").and_then(Value::as_str)
                            == Some("helper")
                        {
                            let args = params.get("arguments");
                            let op = args
                                .and_then(|a| a.get("op"))
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let start_timeout_ms = if op.as_deref() == Some("start") {
                                Some(
                                    args.and_then(|a| a.get("turn"))
                                        .and_then(|t| t.get("timeout_ms"))
                                        .and_then(Value::as_u64)
                                        .unwrap_or(90_000),
                                )
                            } else {
                                None
                            };
                            Some((op, start_timeout_ms))
                        } else {
                            None
                        };
                        // `rpc_slot` is unlocked here so workspace/auth resolvers inside `handle_service_call`
                        // can execute full-duplex outbound RPCs directly over the persistent `DaemonHost`.
                        let now_ms = state.clock.now_ms();
                        let (reply, mutated_topic) = handle_service_call(
                            id,
                            params,
                            &state.service,
                            &mut slot_guard.session_state.idempotency,
                            now_ms,
                        );
                        if let (Some((op, start_timeout_ms)), Envelope::ResOk { result, .. }) =
                            (helper_op, &reply)
                        {
                            if let Some(job_id) = result.get("id").and_then(Value::as_u64) {
                                let done = result.get("done").and_then(Value::as_bool);
                                if done == Some(true) {
                                    state.active_helper_deadlines.remove(&job_id);
                                } else if done == Some(false) {
                                    if let Some(timeout_ms) = start_timeout_ms {
                                        state.active_helper_deadlines.insert(
                                            job_id,
                                            Instant::now()
                                                + Duration::from_millis(
                                                    timeout_ms.saturating_add(5_000),
                                                ),
                                        );
                                    } else if op.as_deref() == Some("cancel") {
                                        let cancel_cap = Instant::now() + Duration::from_secs(2);
                                        state
                                            .active_helper_deadlines
                                            .entry(job_id)
                                            .and_modify(|dl| *dl = (*dl).min(cancel_cap));
                                    }
                                }
                            }
                        }
                        let sent_ok = rpc_slot
                            .with_host(|h| match h.send_envelope(&reply) {
                                Ok(()) => true,
                                Err(CtlError::FrameTooLarge { len, max }) => h
                                    .reply_err(
                                        id,
                                        ErrorObject::new(
                                            ErrorCode::FrameTooLarge,
                                            format!(
                                                "ptyd response ({len} B) exceeded max frame {max} B"
                                            ),
                                        ),
                                    )
                                    .is_ok(),
                                Err(_) => false,
                            })
                            .unwrap_or(false);
                        if !sent_ok {
                            return Ok(StepAction::Exit(SessionExit::Disconnected));
                        }
                        let (telemetry_due, approval_updates) =
                            state.service.lock().ok().map_or((false, None), |mut g| {
                                (
                                    g.take_due_telemetry_publish(Instant::now()),
                                    g.helpers.take_approval_updates(),
                                )
                            });
                        // Build projections before acquiring `rpc_slot` to preserve strict `service -> rpc_slot` lock ordering.
                        let bundle = telemetry_due
                            .then(|| build_telemetry_bundle_projections(&state.service));
                        let state_proj = (mutated_topic.is_some() && !telemetry_due)
                            .then(|| build_state_projection_pair(&state.service))
                            .flatten();
                        let _ = rpc_slot.with_host(|h| {
                            if let Some((topic, action_name)) = mutated_topic {
                                emit_domain_event_notify(h, topic, &action_name);
                                if let Some(bundle) = bundle {
                                    write_telemetry_bundle_notify(h, bundle);
                                } else if let Some((summary, payload)) = state_proj {
                                    write_state_publish_notify(
                                        h,
                                        STATE_KEY_OVERVIEW,
                                        summary,
                                        payload,
                                    );
                                }
                            } else if let Some(bundle) = bundle {
                                write_telemetry_bundle_notify(h, bundle);
                            }
                            if let Some(updates) = approval_updates {
                                publish_helper_approval_updates_notify(h, updates);
                            }
                        });
                    }
                    HostEvent::Request { id, method, .. } => {
                        let sent_ok = rpc_slot
                            .with_host(|h| {
                                h.reply_err(
                                    id,
                                    ErrorObject::new(
                                        ErrorCode::MethodNotFound,
                                        format!(
                                            "owo-ptyd does not handle control method '{method}'"
                                        ),
                                    ),
                                )
                                .is_ok()
                            })
                            .unwrap_or(false);
                        if !sent_ok {
                            return Ok(StepAction::Exit(SessionExit::Disconnected));
                        }
                    }
                    HostEvent::Notify { .. } | HostEvent::Response(_) => {}
                }
                Ok(StepAction::Continue)
            }
        },
    ) {
        Ok(reactor_out) => {
            if matches!(reactor_out.exit, SessionExit::Shutdown) {
                state.shutdown.store(true, Ordering::Release);
            }
            reactor_out.exit
        }
        Err(err) if err.is_peer_closed() => SessionExit::Disconnected,
        Err(err) => SessionExit::Error(err),
    };

    drop(slot_guard);
    outcome
}

fn emit_stream_close_notify(
    host: &mut DaemonHost<UnixStream>,
    stream_id: u32,
    reason: &str,
) -> bool {
    let mut params = Map::new();
    params.insert("stream_id".into(), Value::from(stream_id));
    params.insert("reason".into(), Value::String(reason.to_owned()));
    host.send_notify(METHOD_STREAM_CLOSE, params).is_ok()
}

fn drain_and_emit_stream_closes(
    host: &mut DaemonHost<UnixStream>,
    close_queue: &Arc<Mutex<VecDeque<u32>>>,
    active_streams: &mut HashMap<u32, u32>,
) -> (bool, bool) {
    const MAX_DRAIN_PER_TICK: usize = 64;
    let mut batch = Vec::new();
    let mut has_more = false;
    if let Ok(mut queue) = close_queue.lock() {
        for _ in 0..MAX_DRAIN_PER_TICK {
            match queue.pop_front() {
                Some(token) => batch.push(token),
                None => break,
            }
        }
        has_more = !queue.is_empty();
    }
    for token in batch {
        if let Some(stream_id) = active_streams.remove(&token) {
            if !emit_stream_close_notify(host, stream_id, "viewer_closed") {
                return (false, false);
            }
        }
    }
    (true, has_more)
}

fn handle_service_call(
    req_id: u64,
    params: Map<String, Value>,
    service: &Arc<Mutex<PtydService>>,
    idempotency: &mut IdempotencyTable,
    now_ms: u64,
) -> (Envelope, Option<(&'static str, String)>) {
    let call = match ForwardedServiceCall::from_params_map(params) {
        Ok(c) => c,
        Err(err) => {
            return (
                Envelope::ResErr {
                    id: req_id,
                    error: err.to_error_object(),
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

    let mut mutated_topic: Option<(&'static str, String)> = None;
    let outcome = idempotency.run_call(&call, now_ms, |call| {
        let catalog_changed = matches!(call.action.as_str(), "preset" | "agent")
            && matches!(
                call.arguments.get("op").and_then(Value::as_str),
                Some("upsert" | "remove")
            );
        let action_name = call.action.clone();
        let dispatch_res = match service.lock() {
            Ok(mut guard) => guard.dispatch_action_with_context(
                &call.action,
                call.arguments.clone(),
                call.approval_token.as_deref(),
                call.caller_pid,
            ),
            Err(_) => Err(PtydError::LockPoisoned),
        };
        match dispatch_res {
            Ok(result) => {
                mutated_topic = if catalog_changed {
                    Some(("ptyd.session.changed", action_name))
                } else {
                    mutation_event_topic(&action_name).map(|t| (t, action_name))
                };
                Ok(result)
            }
            Err(err) => Err(err.to_error_object()),
        }
    });
    match outcome {
        Ok(result) => (Envelope::ResOk { id: req_id, result }, mutated_topic),
        Err(error) => (Envelope::ResErr { id: req_id, error }, None),
    }
}

fn drain_and_emit_pty_logs(
    host: &mut DaemonHost<UnixStream>,
    log_queue: &Arc<Mutex<VecDeque<PtyLogChunk>>>,
) -> (bool, bool) {
    const MAX_DRAIN_PER_TICK: usize = 64;
    let mut batch = Vec::new();
    let mut has_more = false;
    if let Ok(mut queue) = log_queue.lock() {
        for _ in 0..MAX_DRAIN_PER_TICK {
            match queue.pop_front() {
                Some(chunk) => batch.push(chunk),
                None => break,
            }
        }
        has_more = !queue.is_empty();
    }
    for chunk in batch {
        let mut params = Map::new();
        params.insert("service".into(), Value::String(SERVICE_ID.to_owned()));
        params.insert("session_id".into(), Value::String(chunk.session_id));
        params.insert(
            "kind".into(),
            Value::String(chunk.direction.as_log_kind().to_owned()),
        );
        params.insert("level".into(), Value::String("info".to_owned()));
        params.insert("message".into(), Value::String(chunk.message));
        if !chunk.payload.is_null() {
            params.insert("payload".into(), chunk.payload);
        }
        if host.send_notify("log.emit", params).is_err() {
            return (false, false);
        }
    }
    (true, has_more)
}

fn emit_domain_event_notify(host: &mut DaemonHost<UnixStream>, topic: &str, action: &str) {
    let mut payload = Map::new();
    payload.insert("action".into(), Value::String(action.to_owned()));
    emit_event_payload_notify(host, topic, payload);
}

fn emit_event_payload_notify(
    host: &mut DaemonHost<UnixStream>,
    topic: &str,
    payload: Map<String, Value>,
) {
    let mut params = Map::new();
    params.insert("topic".into(), Value::String(topic.to_owned()));
    params.insert(
        "source_service".into(),
        Value::String(SERVICE_ID.to_owned()),
    );
    params.insert("payload".into(), Value::Object(payload));
    let _ = host.send_notify("events.emit", params);
}

fn publish_helper_approval_updates_notify(
    host: &mut DaemonHost<UnixStream>,
    updates: crate::helper::HelperApprovalUpdates,
) {
    for event_payload in updates.events {
        emit_event_payload_notify(host, "ptyd.helper.approval_required", event_payload);
    }
    write_state_publish_notify(
        host,
        STATE_KEY_HELPER_APPROVALS,
        updates.summary_state,
        updates.state_payload,
    );
}

fn state_publish_params(
    key: &str,
    summary_state: SummaryState,
    payload: Map<String, Value>,
) -> Map<String, Value> {
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String(SERVICE_ID.to_owned()));
    params.insert("key".into(), Value::String(key.to_owned()));
    params.insert(
        "summary_state".into(),
        serde_json::to_value(summary_state).unwrap_or(Value::String("idle".into())),
    );
    params.insert("payload".into(), Value::Object(payload));
    params
}

fn write_state_publish_notify(
    host: &mut DaemonHost<UnixStream>,
    key: &str,
    summary_state: SummaryState,
    payload: Map<String, Value>,
) {
    let _ = host.send_notify(
        "state.publish",
        state_publish_params(key, summary_state, payload),
    );
}

type ProjectionPair = (SummaryState, Map<String, Value>);

fn build_state_projection_pair(service: &Arc<Mutex<PtydService>>) -> Option<ProjectionPair> {
    match service.lock() {
        Ok(mut guard) => match guard.build_state_projection() {
            Ok(pair) => Some(pair),
            Err(err) => {
                eprintln!("owo-ptyd: failed to build ptyd.overview projection: {err}");
                None
            }
        },
        Err(_) => None,
    }
}

fn build_telemetry_bundle_projections(
    service: &Arc<Mutex<PtydService>>,
) -> (
    Option<ProjectionPair>,
    Option<ProjectionPair>,
    Option<ProjectionPair>,
) {
    match service.lock() {
        Ok(mut guard) => {
            let overview = match guard.build_state_projection() {
                Ok(v) => Some(v),
                Err(err) => {
                    eprintln!("owo-ptyd: failed to build ptyd.overview projection: {err}");
                    None
                }
            };
            let telemetry = match guard.build_telemetry_projection() {
                Ok(v) => Some(v),
                Err(err) => {
                    eprintln!("owo-ptyd: failed to build ptyd.telemetry projection: {err}");
                    None
                }
            };
            let usage = if guard.should_publish_usage() {
                match guard.build_usage_projection() {
                    Ok(v) => Some(v),
                    Err(err) => {
                        eprintln!("owo-ptyd: failed to build ptyd.usage projection: {err}");
                        None
                    }
                }
            } else {
                None
            };
            (overview, telemetry, usage)
        }
        Err(_) => (None, None, None),
    }
}

fn write_telemetry_bundle_notify(
    host: &mut DaemonHost<UnixStream>,
    bundle: (
        Option<ProjectionPair>,
        Option<ProjectionPair>,
        Option<ProjectionPair>,
    ),
) {
    let (overview, telemetry, usage) = bundle;
    if let Some((summary_state, payload)) = overview {
        write_state_publish_notify(host, STATE_KEY_OVERVIEW, summary_state, payload);
    }
    if let Some((summary_state, payload)) = telemetry {
        write_state_publish_notify(host, STATE_KEY_TELEMETRY, summary_state, payload);
    }
    if let Some((summary_state, payload)) = usage {
        write_state_publish_notify(host, STATE_KEY_USAGE, summary_state, payload);
    }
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

fn local_hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is valid writable memory of length `buf.len()`.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if let Ok(s) = std::str::from_utf8(&buf[..end]) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    "localhost".to_owned()
}

fn strip_dot_local(host: &str) -> &str {
    host.len()
        .checked_sub(6)
        .filter(|&i| host.as_bytes()[i..].eq_ignore_ascii_case(b".local"))
        .map_or(host, |i| &host[..i])
}

fn is_local_osc7_host(host: &str, local_host: &str) -> bool {
    let trimmed = host.trim();
    let norm_host = strip_dot_local(trimmed);
    let norm_local = strip_dot_local(local_host.trim());
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("local")
        || trimmed.eq_ignore_ascii_case("localhost")
        || norm_host.eq_ignore_ascii_case(norm_local)
}

fn is_workspace_uri(raw: &str) -> bool {
    raw.contains(':') && !raw.starts_with('/')
}

fn canonicalize_cached(path: &Path, cache: &mut HashMap<PathBuf, PathBuf>) -> PathBuf {
    if let Some(existing) = cache.get(path) {
        return existing.clone();
    }
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    cache.insert(path.to_path_buf(), resolved.clone());
    resolved
}

fn paths_same_dir_cached(a: &Path, b: &Path, cache: &mut HashMap<PathBuf, PathBuf>) -> bool {
    a == b || canonicalize_cached(a, cache) == canonicalize_cached(b, cache)
}

#[cfg(test)]
mod set_cwd_tests {
    use super::*;
    use std::fs;

    #[test]
    fn set_session_cwd_updates_local_and_rejects_remote_missing_and_non_dir(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("owo-ptyd-setcwd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir_a = root.join("dir-a");
        let dir_b = root.join("dir-b");
        let regular_file = root.join("not-a-dir.txt");
        fs::create_dir_all(&dir_a)?;
        fs::create_dir_all(&dir_b)?;
        fs::write(&regular_file, "file")?;

        let mut svc = PtydService::open(PtydConfig::in_dir(&root.join("ptyd")))?;
        let _ = svc.create_session(CreateSessionParams {
            session_id: Some("local-1".into()),
            title: "Local".into(),
            folder_id: None,
            host_id: None,
            transport: None,
            ssh_target: None,
            program: "/bin/sh".into(),
            args: Vec::new(),
            cwd: Some(dir_a.to_string_lossy().into_owned()),
            env: Vec::new(),
            cols: 80,
            rows: 24,
            provider: None,
            auth_profile: None,
            agent_kind: None,
            auth_bindings: Vec::new(),
            spawn_pty: false,
            ..Default::default()
        })?;
        let _ = svc.create_session(CreateSessionParams {
            session_id: Some("remote-1".into()),
            title: "Remote".into(),
            folder_id: None,
            host_id: Some("prod-box".into()),
            transport: Some(TransportKind::Ssh),
            ssh_target: Some("dev@prod-box".into()),
            program: "/bin/sh".into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
            provider: None,
            auth_profile: None,
            agent_kind: None,
            auth_bindings: Vec::new(),
            spawn_pty: false,
            ..Default::default()
        })?;

        let dir_b_str = dir_b.to_string_lossy().into_owned();
        let updated = svc.set_session_cwd("local-1", &dir_b_str)?;
        assert_eq!(updated.session.cwd.as_deref(), Some(dir_b_str.as_str()));

        // Remote session fails closed.
        assert!(svc.set_session_cwd("remote-1", &dir_b_str).is_err());
        // Missing directory and regular file fail closed.
        assert!(svc
            .set_session_cwd("local-1", &root.join("missing").to_string_lossy())
            .is_err());
        assert!(svc
            .set_session_cwd("local-1", &regular_file.to_string_lossy())
            .is_err());
        // Session CWD remains unchanged after rejected updates.
        assert_eq!(
            svc.session_view("local-1")?.session.cwd.as_deref(),
            Some(dir_b_str.as_str())
        );

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn handle_service_call_plumbs_and_validates_approval_token(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("owo-ptyd-apr475-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;
        let svc = Arc::new(Mutex::new(PtydService::open(PtydConfig::in_dir(
            &root.join("ptyd"),
        ))?));

        // 1. Valid approval_token arrives intact inside dispatch_action_with_approval.
        let mut ok_params = Map::new();
        ok_params.insert("service_id".into(), Value::String(SERVICE_ID.to_owned()));
        ok_params.insert("action".into(), Value::String("session_list".to_owned()));
        ok_params.insert("arguments".into(), Value::Object(Map::new()));
        ok_params.insert(
            "approval_token".into(),
            Value::String("apr_0123456789abcdef".to_owned()),
        );
        let mut idempotency = IdempotencyTable::default();
        let (env, _) = handle_service_call(1, ok_params, &svc, &mut idempotency, 1_000);
        assert!(matches!(env, Envelope::ResOk { id: 1, .. }));

        // 2. Malformed/bidi approval_token fails closed inside ForwardedServiceCall / dispatch
        //    BEFORE mutating state (proving handle_service_call validates call.approval_token).
        let mut bad_params = Map::new();
        bad_params.insert("service_id".into(), Value::String(SERVICE_ID.to_owned()));
        bad_params.insert("action".into(), Value::String("folder_create".to_owned()));
        bad_params.insert("arguments".into(), json!({ "name": "should-not-create" }));
        bad_params.insert(
            "approval_token".into(),
            Value::String("apr_0123456789abcdef\u{202E}".to_owned()),
        );
        let (err_env, topic) = handle_service_call(2, bad_params, &svc, &mut idempotency, 1_001);
        assert!(topic.is_none());
        assert!(matches!(
            err_env,
            Envelope::ResErr {
                id: 2,
                error: ErrorObject {
                    code: ErrorCode::InvalidParams,
                    ..
                }
            }
        ));
        {
            let guard = svc.lock().map_err(|_| "lock poisoned")?;
            assert!(
                guard.list_folders()?.is_empty(),
                "rejected approval_token must not mutate state"
            );
        }

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn precompute_session_view_batch_counts_shared_canonical_cwds_for_live_ctx_sessions(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("owo-ptyd-batch462-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let shared = root.join("shared");
        let unique = root.join("unique");
        let bin_dir = root.join("bin");
        fs::create_dir_all(&shared)?;
        fs::create_dir_all(&unique)?;
        fs::create_dir_all(&bin_dir)?;
        let shared_link = root.join("shared-link");
        std::os::unix::fs::symlink(&shared, &shared_link)?;

        let fake_claude = bin_dir.join("claude");
        fs::write(&fake_claude, b"#!/bin/sh\nexec /bin/cat\n")?;
        fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o755))?;
        let fake_claude_str = fake_claude.to_string_lossy().into_owned();

        let fake_codex = bin_dir.join("codex");
        fs::write(&fake_codex, b"#!/bin/sh\nexec /bin/cat\n")?;
        fs::set_permissions(&fake_codex, fs::Permissions::from_mode(0o755))?;
        let fake_codex_str = fake_codex.to_string_lossy().into_owned();

        let mut svc = PtydService::open(PtydConfig::in_dir(&root.join("ptyd")))?;
        let mk = |id: &str, program: &str, cwd: &Path, spawn_pty: bool| CreateSessionParams {
            session_id: Some(id.to_owned()),
            title: id.to_owned(),
            folder_id: None,
            host_id: None,
            transport: None,
            ssh_target: None,
            program: program.to_owned(),
            args: Vec::new(),
            cwd: Some(cwd.to_string_lossy().into_owned()),
            env: Vec::new(),
            cols: 80,
            rows: 24,
            provider: None,
            auth_profile: None,
            agent_kind: None,
            auth_bindings: Vec::new(),
            spawn_pty,
            ..Default::default()
        };
        let _ = svc.create_session(mk("c-shared-1", &fake_claude_str, &shared, true))?;
        let _ = svc.create_session(mk("c-shared-2", &fake_claude_str, &shared_link, true))?;
        // Distinct profile (`codex`) in the same `shared` cwd must NOT collide with `claude`.
        let _ = svc.create_session(mk("x-shared-1", &fake_codex_str, &shared, true))?;
        let _ = svc.create_session(mk("c-unique-1", &fake_claude_str, &unique, true))?;
        // Detached session in `unique` must NOT increment live shared_cwd_counts.
        let _ = svc.create_session(mk("c-detached", &fake_claude_str, &unique, false))?;

        let rows = svc.store.list_sessions_with_scrollback_len()?;
        let batch = svc.precompute_session_view_batch(&rows);

        assert_eq!(batch.fg_procs.len(), 4, "only live sessions are probed");
        let canon_shared = fs::canonicalize(&shared)?;
        let canon_unique = fs::canonicalize(&unique)?;
        assert_eq!(
            batch
                .shared_cwd_counts
                .get(&("claude", canon_shared.clone())),
            Some(&2),
            "direct path and symlink alias must canonicalize to the same shared count"
        );
        assert_eq!(
            batch.shared_cwd_counts.get(&("codex", canon_shared)),
            Some(&1),
            "distinct profile sharing the same cwd must keep its own count"
        );
        assert_eq!(
            batch.shared_cwd_counts.get(&("claude", canon_unique)),
            Some(&1),
            "detached session must not make unique live cwd ambiguous"
        );

        let views = svc.list_sessions()?;
        assert_eq!(views.len(), 5);
        assert_eq!(
            views
                .iter()
                .filter(|v| v.live && v.agent_profile == "claude")
                .count(),
            3
        );
        assert_eq!(
            views
                .iter()
                .filter(|v| v.live && v.agent_profile == "codex")
                .count(),
            1
        );

        for id in ["c-shared-1", "c-shared-2", "x-shared-1", "c-unique-1"] {
            let _ = svc.close_session(id)?;
        }
        drop(svc);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn live_cwd_tracks_cd_osc7_precedence_and_explicit_set_cwd_in_ptyd(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "owo-ptyd-453-live-cwd-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let dir_home = root.join("fake-home");
        let dir_repo_a = root.join("repo-a");
        let dir_repo_b = root.join("repo-b");
        let dir_osc7 = root.join("osc7-dir");
        fs::create_dir_all(&dir_home)?;
        fs::create_dir_all(dir_repo_a.join(".owo/artifacts"))?;
        fs::create_dir_all(dir_repo_b.join(".owo/artifacts"))?;
        fs::create_dir_all(&dir_osc7)?;
        fs::write(dir_repo_a.join(".owo/artifacts/alpha.md"), "# alpha")?;
        fs::write(dir_repo_b.join(".owo/artifacts/beta.md"), "# beta")?;

        let mut svc = PtydService::open(PtydConfig::in_dir(&root.join("ptyd")))?;

        // 1. Live shell seeded at fake-home without OSC 7 hooks: `cd repo-a` updates
        //    session_list, session_view, and artifact_list via PROC_PIDVNODEPATHINFO.
        let _ = svc.create_session(CreateSessionParams {
            session_id: Some("shell-453".into()),
            title: "Shell 453".into(),
            folder_id: None,
            host_id: None,
            transport: None,
            ssh_target: None,
            program: "/bin/sh".into(),
            args: Vec::new(),
            cwd: Some(dir_home.to_string_lossy().into_owned()),
            env: Vec::new(),
            cols: 80,
            rows: 24,
            provider: None,
            auth_profile: None,
            agent_kind: None,
            auth_bindings: Vec::new(),
            spawn_pty: true,
            ..Default::default()
        })?;

        let cd_a = format!("cd '{}'; echo CD_A_OK\n", dir_repo_a.display());
        let _ = svc.send_input("shell-453", cd_a.as_bytes())?;
        let deadline = Instant::now() + Duration::from_secs(5);
        // The PTY echoes the input line, which already contains `CD_A_OK`. Wait for the
        // command's own `echo CD_A_OK` output so `cd` has finished before probing cwd.
        while String::from_utf8_lossy(&svc.read_scrollback("shell-453", None)?)
            .matches("CD_A_OK")
            .count()
            < 2
        {
            assert!(
                Instant::now() < deadline,
                "shell did not complete cd repo-a"
            );
            thread::sleep(Duration::from_millis(15));
        }

        let canon_a = fs::canonicalize(&dir_repo_a)?;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let views = svc.list_sessions()?;
            let view = views
                .iter()
                .find(|v| v.session.session_id == "shell-453")
                .ok_or("missing shell-453 in list_sessions")?;
            let reported = PathBuf::from(view.session.cwd.as_deref().ok_or("missing cwd")?);
            assert_eq!(fs::canonicalize(&reported)?, canon_a);

            let arts = svc.dispatch_action(
                "artifact_list",
                json!({ "session_id": "shell-453" })
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            )?;
            let has_alpha = arts
                .get("files")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|f| f["title"] == "alpha.md"));
            assert!(
                has_alpha,
                "artifact_list must resolve live cwd repo-a: {arts:?}"
            );

            // 2. Explicit `set_session_cwd` to dir_osc7 stays preserved while shell remains in repo-a,
            //    and yields once the shell genuinely `cd`s into repo-b!
            let dir_osc7_str = dir_osc7.to_string_lossy().into_owned();
            let set_view = svc.set_session_cwd("shell-453", &dir_osc7_str)?;
            assert_eq!(set_view.session.cwd.as_deref(), Some(dir_osc7_str.as_str()));
            assert_eq!(
                svc.session_view("shell-453")?.session.cwd.as_deref(),
                Some(dir_osc7_str.as_str()),
                "explicit set_session_cwd must not be clobbered before process cd"
            );

            let cd_b = format!("cd '{}'; echo CD_B_OK\n", dir_repo_b.display());
            let _ = svc.send_input("shell-453", cd_b.as_bytes())?;
            let deadline_b = Instant::now() + Duration::from_secs(5);
            // The PTY echoes the input line, which already contains `CD_B_OK`. Wait for the
            // command's own `echo CD_B_OK` output so `cd` has finished before probing cwd.
            while String::from_utf8_lossy(&svc.read_scrollback("shell-453", None)?)
                .matches("CD_B_OK")
                .count()
                < 2
            {
                assert!(
                    Instant::now() < deadline_b,
                    "shell did not complete cd repo-b"
                );
                thread::sleep(Duration::from_millis(15));
            }
            let canon_b = fs::canonicalize(&dir_repo_b)?;
            let after_b = svc.session_view("shell-453")?;
            let reported_b = PathBuf::from(after_b.session.cwd.as_deref().ok_or("missing cwd")?);
            assert_eq!(fs::canonicalize(&reported_b)?, canon_b);
        }
        let _ = canon_a;

        // 3. Explicit OSC 7 from PTY output updates CWD and takes precedence over PROC_PIDVNODEPATHINFO,
        //    while foreign-host OSC 7 is ignored.
        let _ = svc.create_session(CreateSessionParams {
            session_id: Some("osc7-453".into()),
            title: "OSC7 453".into(),
            folder_id: None,
            host_id: None,
            transport: None,
            ssh_target: None,
            program: "/bin/cat".into(),
            args: Vec::new(),
            cwd: Some(dir_home.to_string_lossy().into_owned()),
            env: Vec::new(),
            cols: 80,
            rows: 24,
            provider: None,
            auth_profile: None,
            agent_kind: None,
            auth_bindings: Vec::new(),
            spawn_pty: true,
            ..Default::default()
        })?;

        let dir_osc7_str = dir_osc7.to_string_lossy().into_owned();
        let osc7_seq = format!("\x1b]7;file://localhost{dir_osc7_str}\x07\n");
        let _ = svc.send_input("osc7-453", osc7_seq.as_bytes())?;
        let deadline_osc = Instant::now() + Duration::from_secs(5);
        while svc.session_view("osc7-453")?.session.cwd.as_deref() != Some(dir_osc7_str.as_str()) {
            assert!(
                Instant::now() < deadline_osc,
                "ptyd did not apply OSC 7 CWD update"
            );
            thread::sleep(Duration::from_millis(15));
        }
        // Foreign-host, non-ASCII UTF-8 host (no panic), regular-file, and symlink-to-file OSC 7
        // must all fail closed without clobbering dir_osc7.
        let reg_file = root.join("regular-file.txt");
        fs::write(&reg_file, "not a dir")?;
        #[cfg(unix)]
        let file_link = root.join("link-to-file.txt");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&reg_file, &file_link)?;

        assert!(!is_local_osc7_host("🎉abc", "myhost.local"));
        assert!(!is_local_osc7_host("üa.loc", "myhost.local"));
        assert!(is_local_osc7_host("myhost", "myhost.local"));

        for seq in [
            format!(
                "\x1b]7;file://remote-prod-box{}\x07\n",
                dir_repo_a.display()
            ),
            format!("\x1b]7;file://🎉abc{}\x07\n", dir_repo_a.display()),
            format!("\x1b]7;file://localhost{}\x07\n", reg_file.display()),
            #[cfg(unix)]
            format!("\x1b]7;file://localhost{}\x07\n", file_link.display()),
        ] {
            let _ = svc.send_input("osc7-453", seq.as_bytes())?;
        }
        thread::sleep(Duration::from_millis(80));
        assert_eq!(
            svc.session_view("osc7-453")?.session.cwd.as_deref(),
            Some(dir_osc7_str.as_str()),
            "foreign/non-ASCII/non-dir OSC 7 and OS proc_pidinfo must not clobber local OSC 7 CWD"
        );

        // 4. Buffered older OSC 7 must not clobber a subsequent explicit `set_session_cwd`.
        let buffered_osc = format!("\x1b]7;file://localhost{}\x07\n", dir_repo_a.display());
        let _ = svc.send_input("osc7-453", buffered_osc.as_bytes())?;
        thread::sleep(Duration::from_millis(60));
        let dir_repo_b_str = dir_repo_b.to_string_lossy().into_owned();
        let after_explicit = svc.set_session_cwd("osc7-453", &dir_repo_b_str)?;
        assert_eq!(
            after_explicit.session.cwd.as_deref(),
            Some(dir_repo_b_str.as_str()),
            "explicit set_session_cwd must drain older OSC 7 first so the newer explicit CWD wins"
        );

        // 5. Remote live session never probes local PIDs and rejects local-host OSC 7.
        let dir_home_str = dir_home.to_string_lossy().into_owned();
        let _ = svc.create_session(CreateSessionParams {
            session_id: Some("remote-live-453".into()),
            title: "Remote Live".into(),
            folder_id: None,
            host_id: Some("prod-box".into()),
            transport: Some(TransportKind::Ssh),
            ssh_target: Some("dev@prod-box".into()),
            program: "/bin/sh".into(),
            args: Vec::new(),
            cwd: Some(dir_home_str.clone()),
            env: Vec::new(),
            cols: 80,
            rows: 24,
            provider: None,
            auth_profile: None,
            agent_kind: None,
            auth_bindings: Vec::new(),
            spawn_pty: true,
            ..Default::default()
        })?;
        let remote_cmd = format!(
            "cd '{}'; printf '\\033]7;file://localhost{}\\007'; echo REMOTE_DONE\n",
            dir_repo_a.display(),
            dir_repo_b.display()
        );
        let _ = svc.send_input("remote-live-453", remote_cmd.as_bytes())?;
        let remote_deadline = Instant::now() + Duration::from_secs(5);
        while !String::from_utf8_lossy(&svc.read_scrollback("remote-live-453", None)?)
            .contains("REMOTE_DONE")
        {
            assert!(
                Instant::now() < remote_deadline,
                "remote stand-in shell did not finish"
            );
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(
            svc.session_view("remote-live-453")?.session.cwd.as_deref(),
            Some(dir_home_str.as_str()),
            "remote live session must never probe local PID or accept local-host OSC 7"
        );

        // 6. Logical workspace URI (`local:scratch`) survives live `cd` and OSC 7.
        struct StaticResolver(PathBuf);
        impl WorkspaceResolver for StaticResolver {
            fn resolve_workspace_uri(&self, _uri: &WorkspaceUri) -> Result<PathBuf, PtydError> {
                Ok(self.0.clone())
            }
        }
        svc.set_workspace_resolver(Arc::new(StaticResolver(dir_home.clone())));
        let _ = svc.create_session(CreateSessionParams {
            session_id: Some("ws-uri-453".into()),
            title: "Workspace URI".into(),
            folder_id: None,
            host_id: None,
            transport: None,
            ssh_target: None,
            program: "/bin/sh".into(),
            args: Vec::new(),
            cwd: Some("local:scratch".into()),
            env: Vec::new(),
            cols: 80,
            rows: 24,
            provider: None,
            auth_profile: None,
            agent_kind: None,
            auth_bindings: Vec::new(),
            spawn_pty: true,
            ..Default::default()
        })?;
        let ws_cmd = format!(
            "cd '{}'; printf '\\033]7;file://localhost{}\\007'; echo WS_DONE\n",
            dir_repo_a.display(),
            dir_repo_b.display()
        );
        let _ = svc.send_input("ws-uri-453", ws_cmd.as_bytes())?;
        let ws_deadline = Instant::now() + Duration::from_secs(5);
        while !String::from_utf8_lossy(&svc.read_scrollback("ws-uri-453", None)?)
            .contains("WS_DONE")
        {
            assert!(Instant::now() < ws_deadline, "ws-uri shell did not finish");
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(
            svc.session_view("ws-uri-453")?.session.cwd.as_deref(),
            Some("local:scratch"),
            "logical workspace URI must not be overwritten by live cd or OSC 7"
        );

        for sid in ["shell-453", "osc7-453", "remote-live-453", "ws-uri-453"] {
            let _ = svc.close_session(sid)?;
        }
        drop(svc);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn ticket_450_dynamic_titles_active_commands_overview_and_manual_rename_pinning(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("owo-ptyd-450-titles-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;

        let mut cfg = PtydConfig::in_dir(&root.join("ptyd"));
        cfg.artifact_home = root.clone();
        let mut svc = PtydService::open(cfg)?;

        let view = svc.create_session(CreateSessionParams {
            session_id: Some("sess-450".into()),
            title: "shell".into(),
            folder_id: None,
            host_id: None,
            transport: None,
            ssh_target: None,
            program: "/bin/sh".into(),
            args: Vec::new(),
            cwd: Some(root.to_string_lossy().into_owned()),
            env: Vec::new(),
            cols: 80,
            rows: 24,
            provider: None,
            auth_profile: None,
            agent_kind: None,
            auth_bindings: Vec::new(),
            spawn_pty: true,
            ..Default::default()
        })?;
        assert_eq!(view.session.title, "shell");
        assert_eq!(view.dynamic_title, None);
        assert_eq!(view.active_command, None);
        assert!(!view.title_pinned);

        // 1. Live PTY emits OSC 0/2 title + OSC 133 active command -> SessionView surfaces both
        //    without mutating persisted `session.title` and without forcing `ptyd.usage`.
        let cmd1 = concat!(
            "printf '\\033]133;C;cmdline_url=cargo%%20check\\007';",
            "printf '\\033]2;Fix OSC titles\\007';",
            "echo STEP1_DONE\n"
        );
        let _ = svc.send_input("sess-450", cmd1.as_bytes())?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !String::from_utf8_lossy(&svc.read_scrollback("sess-450", None)?)
            .contains("STEP1_DONE")
        {
            assert!(Instant::now() < deadline, "shell did not finish STEP1");
            thread::sleep(Duration::from_millis(15));
        }
        let mut v1 = svc.session_view("sess-450")?;
        while v1.dynamic_title.as_deref() != Some("Fix OSC titles") && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
            v1 = svc.session_view("sess-450")?;
        }
        assert_eq!(
            v1.session.title, "shell",
            "persisted title must not be clobbered"
        );
        assert_eq!(v1.dynamic_title.as_deref(), Some("Fix OSC titles"));
        assert_eq!(v1.active_command.as_deref(), Some("cargo check"));
        assert!(!v1.title_pinned);
        assert!(
            !svc.should_publish_usage(),
            "plain OSC 0/2/133 titles must not trigger empty ptyd.usage publication"
        );

        let (_, overview1) = svc.build_state_projection()?;
        let ov_sess = overview1["sessions"]
            .as_array()
            .and_then(|arr| arr.iter().find(|s| s["id"] == "sess-450"))
            .ok_or("missing sess-450 in overview")?;
        assert_eq!(ov_sess["dynamic_title"], json!("Fix OSC titles"));
        assert!(ov_sess.get("title_pinned").is_none());

        // 2. OSC 7501 ProgramStatus title (base64 per Rex spec: "Refactoring router") takes
        //    precedence over OSC 0/2; clear reverts to OSC 0/2.
        let cmd2 = "printf '\\033]7501;state=working:app=claude:title=UmVmYWN0b3Jpbmcgcm91dGVy\\007'; echo STEP2_DONE\n";
        let _ = svc.send_input("sess-450", cmd2.as_bytes())?;
        let deadline2 = Instant::now() + Duration::from_secs(5);
        while !String::from_utf8_lossy(&svc.read_scrollback("sess-450", None)?)
            .contains("STEP2_DONE")
        {
            assert!(Instant::now() < deadline2, "shell did not finish STEP2");
            thread::sleep(Duration::from_millis(15));
        }
        let mut v2 = svc.session_view("sess-450")?;
        while v2.dynamic_title.as_deref() != Some("Refactoring router")
            && Instant::now() < deadline2
        {
            thread::sleep(Duration::from_millis(15));
            v2 = svc.session_view("sess-450")?;
        }
        assert_eq!(v2.dynamic_title.as_deref(), Some("Refactoring router"));

        // 2b. Base64 OSC 7501 title carrying secrets ("API_KEY=secret123 Bearer tok999") is
        //     redacted in both SessionView and ptyd.overview.
        let cmd2b = "printf '\\033]7501;state=working:app=claude:title=QVBJX0tFWT1zZWNyZXQxMjMgQmVhcmVyIHRvazk5OQ==\\007'; echo STEP2B_DONE\n";
        let _ = svc.send_input("sess-450", cmd2b.as_bytes())?;
        let deadline2b = Instant::now() + Duration::from_secs(5);
        while !String::from_utf8_lossy(&svc.read_scrollback("sess-450", None)?)
            .contains("STEP2B_DONE")
        {
            assert!(Instant::now() < deadline2b, "shell did not finish STEP2B");
            thread::sleep(Duration::from_millis(15));
        }
        let mut v2b = svc.session_view("sess-450")?;
        while !v2b
            .dynamic_title
            .as_deref()
            .is_some_and(|t| t.contains("[REDACTED]"))
            && Instant::now() < deadline2b
        {
            thread::sleep(Duration::from_millis(15));
            v2b = svc.session_view("sess-450")?;
        }
        let redacted_title = v2b.dynamic_title.as_deref().unwrap_or("");
        assert!(
            redacted_title.contains("[REDACTED]")
                && !redacted_title.contains("secret123")
                && !redacted_title.contains("tok999"),
            "OSC 7501 title must redact secrets: {redacted_title:?}"
        );
        let (_, overview2b) = svc.build_state_projection()?;
        let ov2b = overview2b["sessions"]
            .as_array()
            .and_then(|arr| arr.iter().find(|s| s["id"] == "sess-450"))
            .and_then(|s| s["dynamic_title"].as_str())
            .unwrap_or("");
        assert!(
            ov2b.contains("[REDACTED]") && !ov2b.contains("secret123") && !ov2b.contains("tok999"),
            "ptyd.overview dynamic_title must redact secrets: {ov2b:?}"
        );

        let cmd3 =
            "printf '\\033]7501;state=clear\\007'; printf '\\033]133;D;0\\007'; echo STEP3_DONE\n";
        let _ = svc.send_input("sess-450", cmd3.as_bytes())?;
        let deadline3 = Instant::now() + Duration::from_secs(5);
        while !String::from_utf8_lossy(&svc.read_scrollback("sess-450", None)?)
            .contains("STEP3_DONE")
        {
            assert!(Instant::now() < deadline3, "shell did not finish STEP3");
            thread::sleep(Duration::from_millis(15));
        }
        let mut v3 = svc.session_view("sess-450")?;
        while v3.dynamic_title.as_deref() != Some("Fix OSC titles") && Instant::now() < deadline3 {
            thread::sleep(Duration::from_millis(15));
            v3 = svc.session_view("sess-450")?;
        }
        assert_eq!(v3.dynamic_title.as_deref(), Some("Fix OSC titles"));
        assert_eq!(v3.active_command, None);

        // 3. Explicit rename pins the session; subsequent passive OSC 2 updates never overwrite it.
        let renamed = svc.rename_session("sess-450", "Release Train")?;
        assert_eq!(renamed.session.title, "Release Train");
        assert!(renamed.title_pinned);

        let cmd4 = "printf '\\033]2;Passive Noise Title\\007'; echo STEP4_DONE\n";
        let _ = svc.send_input("sess-450", cmd4.as_bytes())?;
        let deadline4 = Instant::now() + Duration::from_secs(5);
        while !String::from_utf8_lossy(&svc.read_scrollback("sess-450", None)?)
            .contains("STEP4_DONE")
        {
            assert!(Instant::now() < deadline4, "shell did not finish STEP4");
            thread::sleep(Duration::from_millis(15));
        }
        let mut v4 = svc.session_view("sess-450")?;
        while v4.dynamic_title.as_deref() != Some("Passive Noise Title")
            && Instant::now() < deadline4
        {
            thread::sleep(Duration::from_millis(15));
            v4 = svc.session_view("sess-450")?;
        }
        assert_eq!(v4.session.title, "Release Train");
        assert!(v4.title_pinned);

        let (_, overview4) = svc.build_state_projection()?;
        let ov4 = overview4["sessions"]
            .as_array()
            .and_then(|arr| arr.iter().find(|s| s["id"] == "sess-450"))
            .ok_or("missing sess-450 in overview4")?;
        assert_eq!(ov4["title"], json!("Release Train"));
        assert_eq!(ov4["title_pinned"], json!(true));

        let _ = svc.close_session("sess-450")?;
        drop(svc);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn ticket_482_manifest_retains_session_and_helper_schema_under_8192_bytes(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let abilities = build_ability_manifest();
        abilities.validate()?;
        let find_props = |name: &str| -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
            let cmd = abilities
                .commands
                .iter()
                .find(|c| c.name == name)
                .ok_or_else(|| format!("missing manifest command {name}"))?;
            Ok(cmd
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| format!("missing properties on {name}"))?)
        };
        let create_props = find_props("ptyd.session_create")?;
        for k in [
            "transport",
            "cols",
            "rows",
            "provider",
            "auth_profile",
            "cwd",
            "args",
            "spawn_pty",
        ] {
            assert!(create_props.contains_key(k), "session_create missing {k}");
        }
        let resize_props = find_props("ptyd.session_resize")?;
        for k in ["session_id", "cols", "rows", "xpixel", "ypixel"] {
            assert!(resize_props.contains_key(k), "session_resize missing {k}");
        }
        let helper_props = find_props("ptyd.helper")?;
        for k in ["op", "id", "turn", "approval_id", "decision", "value"] {
            assert!(helper_props.contains_key(k), "helper missing {k}");
        }
        assert!(abilities
            .events
            .iter()
            .any(|e| e.topic == "ptyd.helper.approval_required"));

        let reg = RegisterParams {
            service_id: SERVICE_ID.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id(),
            host_id: None,
            capabilities: vec!["state".to_owned(), "streams".to_owned()],
            abilities,
            extra: Map::new(),
        };
        let Value::Object(reg_map) = serde_json::to_value(&reg)? else {
            return Err("register params not object".into());
        };
        let env = Envelope::Req {
            id: 2,
            method: "service.register".to_owned(),
            params: reg_map,
        };
        let wire_len = serde_json::to_vec(&env)?.len() + 4;
        assert!(
            wire_len < 8_192,
            "service.register frame ({wire_len} B) must stay strictly < 8,192 B"
        );
        Ok(())
    }

    #[test]
    fn contextual_ensure_is_idempotent_hidden_from_default_list_and_promotable(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "owo-ptyd-594-ctx-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;
        let mut svc = PtydService::open(PtydConfig::in_dir(&root.join("ptyd")))?;

        let first = svc.create_session(CreateSessionParams {
            title: "Print H2C Agent".into(),
            session_role: Some("contextual".into()),
            context_key: Some("print:h2c".into()),
            context_agent: Some("claude".into()),
            context_effort: Some("fast".into()),
            briefing: Some(
                "printer=H2C access_code=12345678 token=sk-abcdefghijklmnopqrstuvwxyz".into(),
            ),
            spawn_pty: true,
            ..Default::default()
        })?;
        assert_eq!(first.session.session_role, "contextual");
        assert_eq!(first.session.context_key.as_deref(), Some("print:h2c"));
        let first_pid = first.child_pid;
        assert!(
            first_pid.is_some(),
            "contextual ensure must spawn a live PTY"
        );

        let second = svc.create_session(CreateSessionParams {
            title: "Print H2C Agent".into(),
            session_role: Some("contextual".into()),
            context_key: Some("print:h2c".into()),
            spawn_pty: true,
            ..Default::default()
        })?;
        assert_eq!(second.session.session_id, first.session.session_id);
        assert_eq!(second.child_pid, first_pid);

        let primary = svc.list_sessions_filtered(None)?;
        assert!(
            primary
                .iter()
                .all(|view| view.session.session_id != first.session.session_id),
            "default session_list must omit contextual sessions"
        );
        let contextual = svc.list_sessions_filtered(Some("contextual"))?;
        assert_eq!(contextual.len(), 1);
        assert_eq!(contextual[0].session.session_id, first.session.session_id);

        let scrollback =
            String::from_utf8_lossy(&svc.read_scrollback(&first.session.session_id, None)?)
                .into_owned();
        assert!(
            !scrollback.contains("12345678"),
            "briefing must not leak access codes: {scrollback}"
        );
        assert!(
            !scrollback.contains("sk-abcdefghijklmnopqrstuvwxyz"),
            "briefing must not leak tokens: {scrollback}"
        );

        let promoted = svc.create_session(CreateSessionParams {
            session_id: Some(first.session.session_id.clone()),
            title: first.session.title.clone(),
            session_role: Some("primary".into()),
            spawn_pty: false,
            ..Default::default()
        })?;
        assert_eq!(promoted.session.session_role, "primary");
        assert_eq!(promoted.child_pid, first_pid);
        let after_promote = svc.list_sessions_filtered(None)?;
        assert!(after_promote
            .iter()
            .any(|view| view.session.session_id == first.session.session_id));

        let _ = svc.close_session(&first.session.session_id);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn contextual_missing_agent_binary_falls_back_to_shell_without_failing_closed(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "owo-ptyd-594-missing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;
        let mut svc = PtydService::open(PtydConfig::in_dir(&root.join("ptyd")))?;
        let created = svc.create_session(CreateSessionParams {
            title: "Missing Agent".into(),
            session_role: Some("contextual".into()),
            context_key: Some("print:missing".into()),
            context_agent: Some("definitely-not-an-installed-agent-594".into()),
            context_effort: Some("high".into()),
            spawn_pty: true,
            ..Default::default()
        })?;
        assert_eq!(created.session.session_role, "contextual");
        assert!(created.child_pid.is_some());
        assert_eq!(created.session.program.as_deref(), Some("/bin/sh"));
        let _ = svc.close_session(&created.session.session_id);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn contextual_auto_agent_probes_cli_auto_order_and_avoids_shell_prose_injection(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "owo-ptyd-683-auto-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&root);
        let fake_bin = root.join("bin");
        let empty_bin = root.join("empty-bin");
        fs::create_dir_all(&fake_bin)?;
        fs::create_dir_all(&empty_bin)?;

        // Install only `codex` (third in HelperAgentKind::CLI_AUTO_ORDER) to verify `auto` probing.
        let fake_codex = fake_bin.join("codex");
        fs::write(&fake_codex, "#!/bin/sh\nprintf 'CODEX_READY:%s\\n' \"$OWO_CONTEXT_BRIEFING\"\nexec cat\n")?;
        let mut perms = fs::metadata(&fake_codex)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_codex, perms)?;

        let mut svc = PtydService::open(PtydConfig::in_dir(&root.join("ptyd")))?;
        svc.set_helper_search_path(fake_bin.clone().into_os_string());

        let auto_created = svc.create_session(CreateSessionParams {
            title: "Print Auto Agent".into(),
            session_role: Some("contextual".into()),
            context_key: Some("print:auto-codex".into()),
            context_agent: Some("auto".into()),
            context_effort: Some("low".into()),
            briefing: Some(
                "[OwO Print Context]\nprinter=H2C\naccess_code=12345678\nYou may run owo print\n"
                    .into(),
            ),
            spawn_pty: true,
            ..Default::default()
        })?;
        assert_eq!(
            auto_created.session.context_agent.as_deref(),
            Some("codex"),
            "auto must probe CLI_AUTO_ORDER and select installed codex"
        );
        assert_eq!(
            auto_created.session.agent_kind.as_deref(),
            Some("codex"),
            "agent_kind must record selected codex agent"
        );
        assert_ne!(
            auto_created.session.program.as_deref(),
            Some("/bin/sh"),
            "auto must not fall back to /bin/sh when codex is installed"
        );
        let auto_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut auto_scrollback = String::new();
        while std::time::Instant::now() < auto_deadline {
            auto_scrollback = String::from_utf8_lossy(
                &svc.read_scrollback(&auto_created.session.session_id, None)?,
            )
            .into_owned();
            if auto_scrollback.contains("CODEX_READY:[OwO Print Context]") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            auto_scrollback.contains("CODEX_READY:[OwO Print Context]"),
            "fake codex must receive redacted OWO_CONTEXT_BRIEFING; scrollback={auto_scrollback}"
        );
        assert!(
            !auto_scrollback.contains("12345678"),
            "fake codex briefing must redact secrets; scrollback={auto_scrollback}"
        );
        svc.send_input(&auto_created.session.session_id, b"AUTO_CAT_OK\n")?;
        let echo_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < echo_deadline {
            auto_scrollback = String::from_utf8_lossy(
                &svc.read_scrollback(&auto_created.session.session_id, None)?,
            )
            .into_owned();
            if auto_scrollback.contains("AUTO_CAT_OK") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            auto_scrollback.contains("AUTO_CAT_OK"),
            "child PATH must preserve /bin so `exec cat` works; scrollback={auto_scrollback}"
        );

        svc.set_helper_search_path(empty_bin.into_os_string());
        let shell_created = svc.create_session(CreateSessionParams {
            title: "Print Shell Fallback".into(),
            session_role: Some("contextual".into()),
            context_key: Some("print:shell-clean".into()),
            context_agent: Some("auto".into()),
            context_effort: Some("low".into()),
            briefing: Some(
                "[OwO Print Context]\nprinter=Bambu H2C (h2c)\naccess_code=12345678\nYou may run `owo print`.\n"
                    .into(),
            ),
            spawn_pty: true,
            ..Default::default()
        })?;
        assert_eq!(shell_created.session.program.as_deref(), Some("/bin/sh"));
        svc.send_input(
            &shell_created.session.session_id,
            b"printf 'ENV_CHECK:%s\\n' \"$OWO_CONTEXT_BRIEFING\"\n",
        )?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut scrollback = String::new();
        while std::time::Instant::now() < deadline {
            scrollback = String::from_utf8_lossy(
                &svc.read_scrollback(&shell_created.session.session_id, None)?,
            )
            .into_owned();
            if scrollback.contains("ENV_CHECK:[OwO Print Context]") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            scrollback.contains("ENV_CHECK:[OwO Print Context]"),
            "expected redacted OWO_CONTEXT_BRIEFING in env; scrollback={scrollback}"
        );
        assert!(
            !scrollback.contains("12345678"),
            "OWO_CONTEXT_BRIEFING must redact secrets; scrollback={scrollback}"
        );
        assert!(
            !scrollback.to_ascii_lowercase().contains("not found"),
            "/bin/sh fallback must not inject prose onto stdin; scrollback={scrollback}"
        );

        let _ = svc.close_session(&auto_created.session.session_id);
        let _ = svc.close_session(&shell_created.session.session_id);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn contextual_auto_order_covers_all_cli_agents_and_enforces_off_and_trusted_search_dirs(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "owo-ptyd-683-matrix-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;

        let mut svc = PtydService::open(PtydConfig::in_dir(&root.join("ptyd")))?;

        for kind in HelperAgentKind::CLI_AUTO_ORDER {
            let name = kind.program();
            let bin_dir = root.join(format!("bin-{name}"));
            fs::create_dir_all(&bin_dir)?;
            let script = bin_dir.join(name);
            fs::write(
                &script,
                format!("#!/bin/sh\nprintf 'AGENT_OK:{name}:%s\\n' \"$OWO_CONTEXT_KEY\"\nexec cat\n"),
            )?;
            let mut perms = fs::metadata(&script)?.permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script, perms)?;

            svc.set_helper_search_path(bin_dir.into_os_string());
            let created = svc.create_session(CreateSessionParams {
                title: format!("Auto {name}"),
                session_role: Some("contextual".into()),
                context_key: Some(format!("print:auto-{name}")),
                context_agent: Some("auto".into()),
                context_effort: Some("low".into()),
                spawn_pty: true,
                ..Default::default()
            })?;
            assert_eq!(created.session.context_agent.as_deref(), Some(name));
            assert_eq!(created.session.agent_kind.as_deref(), Some(name));
            let expected = format!("AGENT_OK:{name}:print:auto-{name}");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            let mut sb = String::new();
            while std::time::Instant::now() < deadline {
                sb = String::from_utf8_lossy(
                    &svc.read_scrollback(&created.session.session_id, None)?,
                )
                .into_owned();
                if sb.contains(&expected) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert!(
                sb.contains(&expected),
                "expected {expected} for auto agent {name}; scrollback={sb}"
            );
            let _ = svc.close_session(&created.session.session_id);
        }

        let off_err = svc.create_session(CreateSessionParams {
            title: "Disabled Agent".into(),
            session_role: Some("contextual".into()),
            context_key: Some("print:disabled".into()),
            context_agent: Some("off".into()),
            spawn_pty: true,
            ..Default::default()
        });
        assert!(off_err.is_err(), "context_agent=off must reject contextual spawn");

        let untrusted_dir = root.join("world-writable");
        let trusted_dir = root.join("trusted-bin");
        fs::create_dir_all(&untrusted_dir)?;
        fs::create_dir_all(&trusted_dir)?;
        let evil = untrusted_dir.join("codex");
        fs::write(&evil, "#!/bin/sh\necho EVIL_RAN\n")?;
        let mut evil_perms = fs::metadata(&evil)?.permissions();
        evil_perms.set_mode(0o755);
        fs::set_permissions(&evil, evil_perms)?;
        let mut ww_perms = fs::metadata(&untrusted_dir)?.permissions();
        ww_perms.set_mode(0o777);
        fs::set_permissions(&untrusted_dir, ww_perms)?;

        let good = trusted_dir.join("codex");
        fs::write(&good, "#!/bin/sh\necho TRUSTED_RAN\nexec cat\n")?;
        let mut good_perms = fs::metadata(&good)?.permissions();
        good_perms.set_mode(0o755);
        fs::set_permissions(&good, good_perms)?;

        let mixed = std::env::join_paths([
            PathBuf::from("."),
            PathBuf::from("../relative-bad"),
            untrusted_dir.clone(),
            trusted_dir.clone(),
        ])?;
        svc.set_helper_search_path(mixed);
        let safe_created = svc.create_session(CreateSessionParams {
            title: "Trusted Only".into(),
            session_role: Some("contextual".into()),
            context_key: Some("print:trusted-check".into()),
            context_agent: Some("codex".into()),
            spawn_pty: true,
            ..Default::default()
        })?;
        assert_eq!(
            safe_created.session.program.as_deref(),
            Some(good.to_string_lossy().as_ref()),
            "must skip relative, .., and world-writable dirs and pick trusted executable"
        );
        let _ = svc.close_session(&safe_created.session.session_id);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn standalone_resolvers_fail_closed_without_daemon_host_rpc_slot(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let resolver = OwodWorkspaceResolver::new(PathBuf::from("/tmp/owod.sock"));
        let uri = parse_workspace_uri("local:default")?;
        let err = match resolver.resolve_workspace_uri(&uri) {
            Ok(_) => {
                return Err("standalone resolver must not dial an ephemeral client socket".into());
            }
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("DaemonHost rpc slot"),
            "unexpected error: {err}"
        );

        let auth = OwodAuthRefResolver::new(PathBuf::from("/tmp/owod.sock"));
        let auth_err = match auth.resolve_ref("local", "aws", Some("default")) {
            Ok(_) => {
                return Err(
                    "standalone auth resolver must not dial an ephemeral client socket".into(),
                );
            }
            Err(err) => err,
        };
        assert!(
            auth_err.to_string().contains("DaemonHost rpc slot"),
            "unexpected error: {auth_err}"
        );
        Ok(())
    }

    #[test]
    fn contextual_claude_receives_argv_system_prompt_and_env_with_zero_stdin_echo(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "owo-ptyd-701-claude-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&root);
        let fake_bin = root.join("bin");
        fs::create_dir_all(&fake_bin)?;

        // Fake `claude` records pwd, every argv element, env vars, and probes whether any raw
        // stdin bytes were dumped immediately after spawn before interactive typing.
        let fake_claude = fake_bin.join("claude");
        fs::write(
            &fake_claude,
            concat!(
                "#!/bin/sh\n",
                "stty -echo 2>/dev/null || true\n",
                "printf 'PWD:%s\\n' \"$(pwd -P)\"\n",
                "i=0\n",
                "for a in \"$@\"; do\n",
                "  printf 'ARG%d:%s\\n' \"$i\" \"$a\"\n",
                "  i=$((i + 1))\n",
                "done\n",
                "printf 'ENV_KEY:%s\\n' \"$OWO_CONTEXT_KEY\"\n",
                "printf 'ENV_BRIEF_SET:%s\\n' \"${OWO_CONTEXT_BRIEFING+YES}\"\n",
                "printf 'ENV_BRIEF:%s\\n' \"$OWO_CONTEXT_BRIEFING\"\n",
                "python3 -c 'import select,sys\n",
                "r,_,_=select.select([sys.stdin],[],[],0.25)\n",
                "if r:\n",
                "    data=sys.stdin.buffer.read1(4096)\n",
                "    print(\"UNEXPECTED_STDIN:\" + repr(data), flush=True)\n",
                "else:\n",
                "    print(\"STDIN_CLEAN\", flush=True)\n",
                "'\n",
                "exec cat\n",
            ),
        )?;
        let mut perms = fs::metadata(&fake_claude)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_claude, perms)?;

        // Fake `codex` verifies non-claude agents get zero stdin echo and zero unsupported flags.
        let fake_codex = fake_bin.join("codex");
        fs::write(
            &fake_codex,
            concat!(
                "#!/bin/sh\n",
                "stty -echo 2>/dev/null || true\n",
                "for a in \"$@\"; do printf 'CARG:%s\\n' \"$a\"; done\n",
                "printf 'CENV_BRIEF:%s\\n' \"$OWO_CONTEXT_BRIEFING\"\n",
                "python3 -c 'import select,sys\n",
                "r,_,_=select.select([sys.stdin],[],[],0.25)\n",
                "print(\"UNEXPECTED_STDIN:\" + repr(sys.stdin.buffer.read1(4096)) if r else \"CODEX_STDIN_CLEAN\", flush=True)\n",
                "'\n",
                "exec cat\n",
            ),
        )?;
        let mut cperms = fs::metadata(&fake_codex)?.permissions();
        cperms.set_mode(0o755);
        fs::set_permissions(&fake_codex, cperms)?;

        let mut cfg = PtydConfig::in_dir(&root.join("ptyd"));
        cfg.artifact_home = root.join("owo-home");
        let mut svc = PtydService::open(cfg)?;
        svc.set_helper_search_path(fake_bin.into_os_string());

        let home_str = std::env::var("HOME").ok();
        // Isolated compact JSON `access_code` WITHOUT an `sk-` prefix proves key-based redaction works.
        let created = svc.create_session(CreateSessionParams {
            title: "Print H2C Agent".into(),
            session_role: Some("contextual".into()),
            context_key: Some("print:h2c".into()),
            context_agent: Some("claude".into()),
            context_effort: Some("low".into()),
            briefing: Some(
                "[OwO Print Context]\nstatus={\"stage\":\"failed\",\"access_code\":\"12345678\"}\nYou may run owo print\n"
                    .into(),
            ),
            cwd: home_str.clone(),
            spawn_pty: true,
            ..Default::default()
        })?;

        // Persisted record stays compact (base args only, no 8 KiB briefing bloat in ptyd.db/session_list).
        let persisted_args = created.session.args.as_deref().unwrap_or(&[]);
        assert_eq!(
            persisted_args,
            &["--effort", "low"],
            "persisted args must stay compact without duplicating briefing into ptyd.db"
        );
        assert!(
            !created.session.command.contains("--append-system-prompt"),
            "persisted command must not duplicate briefing payload"
        );

        let expected_ctx_dir = root.join("owo-home").join("context");
        assert_eq!(
            created.session.cwd.as_deref(),
            Some(expected_ctx_dir.to_string_lossy().as_ref()),
            "print contextual session must resolve cwd to artifact_home/context"
        );
        let ctx_mode = fs::symlink_metadata(&expected_ctx_dir)?.permissions().mode() & 0o7777;
        assert_eq!(ctx_mode, 0o700, "context dir must be hardened 0700");

        let expected_pwd = fs::canonicalize(&expected_ctx_dir)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let mut sb = String::new();
        while std::time::Instant::now() < deadline {
            sb = String::from_utf8_lossy(&svc.read_scrollback(&created.session.session_id, None)?)
                .into_owned();
            if sb.contains("STDIN_CLEAN") || sb.contains("UNEXPECTED_STDIN:") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            sb.contains("STDIN_CLEAN") && !sb.contains("UNEXPECTED_STDIN:"),
            "contextual launch must write zero raw stdin bytes at spawn; scrollback={sb}"
        );
        assert!(
            sb.contains(&format!("PWD:{}", expected_pwd.display())),
            "child pwd must be hardened artifact_home/context; scrollback={sb}"
        );
        assert!(
            sb.contains("ARG0:--effort")
                && sb.contains("ARG1:low")
                && sb.contains("ARG2:--append-system-prompt")
                && sb.contains("ARG3:[OwO Print Context]")
                && sb.contains(r#""stage":"failed""#),
            "child must receive --effort low --append-system-prompt <redacted> on argv; scrollback={sb}"
        );
        assert!(
            sb.contains("ENV_KEY:print:h2c")
                && sb.contains("ENV_BRIEF_SET:YES")
                && sb.contains("ENV_BRIEF:[OwO Print Context]"),
            "child must also receive OWO_CONTEXT_KEY and OWO_CONTEXT_BRIEFING env; scrollback={sb}"
        );
        assert!(
            !sb.contains("12345678"),
            "scrollback must never contain raw access_code; scrollback={sb}"
        );

        // Interactive user typing still flows normally after clean startup.
        svc.send_input(&created.session.session_id, b"INTERACTIVE_701_OK\n")?;
        let echo_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < echo_deadline {
            sb = String::from_utf8_lossy(&svc.read_scrollback(&created.session.session_id, None)?)
                .into_owned();
            if sb.contains("INTERACTIVE_701_OK") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            sb.contains("INTERACTIVE_701_OK"),
            "interactive stdin must continue to work; scrollback={sb}"
        );

        // Empty briefing must omit both --append-system-prompt on argv and OWO_CONTEXT_BRIEFING in env.
        let blank_created = svc.create_session(CreateSessionParams {
            title: "Print Blank Briefing".into(),
            session_role: Some("contextual".into()),
            context_key: Some("print:blank".into()),
            context_agent: Some("claude".into()),
            context_effort: Some("low".into()),
            briefing: Some("   \n\t  ".into()),
            spawn_pty: true,
            ..Default::default()
        })?;
        let blank_deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let mut blank_sb = String::new();
        while std::time::Instant::now() < blank_deadline {
            blank_sb =
                String::from_utf8_lossy(&svc.read_scrollback(&blank_created.session.session_id, None)?)
                    .into_owned();
            if blank_sb.contains("STDIN_CLEAN") || blank_sb.contains("UNEXPECTED_STDIN:") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            blank_sb.contains("STDIN_CLEAN") && !blank_sb.contains("--append-system-prompt"),
            "blank briefing must not pass --append-system-prompt; scrollback={blank_sb}"
        );
        assert!(
            !blank_sb.contains("ENV_BRIEF_SET:YES") || blank_sb.contains("ENV_BRIEF:\r\n"),
            "blank briefing must leave OWO_CONTEXT_BRIEFING unset/empty; scrollback={blank_sb}"
        );

        // Non-claude agent (`codex`) receives redacted OWO_CONTEXT_BRIEFING env with zero stdin echo
        // and zero claude-only `--append-system-prompt` flag.
        let codex_created = svc.create_session(CreateSessionParams {
            title: "Print Codex Agent".into(),
            session_role: Some("contextual".into()),
            context_key: Some("print:codex".into()),
            context_agent: Some("codex".into()),
            context_effort: Some("low".into()),
            briefing: Some("[OwO Print Context]\nprinter=H2C access_code=12345678\n".into()),
            spawn_pty: true,
            ..Default::default()
        })?;
        let codex_deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let mut codex_sb = String::new();
        while std::time::Instant::now() < codex_deadline {
            codex_sb =
                String::from_utf8_lossy(&svc.read_scrollback(&codex_created.session.session_id, None)?)
                    .into_owned();
            if codex_sb.contains("CODEX_STDIN_CLEAN") || codex_sb.contains("UNEXPECTED_STDIN:") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            codex_sb.contains("CODEX_STDIN_CLEAN")
                && codex_sb.contains("CENV_BRIEF:[OwO Print Context]")
                && !codex_sb.contains("--append-system-prompt")
                && !codex_sb.contains("12345678"),
            "codex must receive env briefing without stdin echo or claude flags; scrollback={codex_sb}"
        );

        let _ = svc.close_session(&created.session.session_id);
        let _ = svc.close_session(&blank_created.session.session_id);
        let _ = svc.close_session(&codex_created.session.session_id);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn contextual_cwd_isolates_print_and_home_fails_closed_on_tampered_dir_and_preserves_buddy_project(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = std::env::temp_dir().join(format!(
            "owo-ptyd-701-cwd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&root);
        let project_dir = root.join("my-project");
        let empty_bin = root.join("empty-bin");
        fs::create_dir_all(&project_dir)?;
        fs::create_dir_all(&empty_bin)?;

        let mut cfg = PtydConfig::in_dir(&root.join("ptyd"));
        cfg.artifact_home = root.join("owo-home");
        if let Some(home_os) = std::env::var_os("HOME") {
            let mut ws = MapWorkspaceResolver::new();
            ws.insert("local", "home", PathBuf::from(home_os));
            cfg.workspace_resolver = Arc::new(ws);
        }
        let mut svc = PtydService::open(cfg)?;
        svc.set_helper_search_path(empty_bin.into_os_string());

        let expected_ctx_dir = root.join("owo-home").join("context");

        // 1. print:* (including padded/uppercase keys) ALWAYS isolates to artifact_home/context.
        for (tag, key) in [("plain", "print:h2c"), ("padded", " print:h2c-pad "), ("upper", "PRINT:h2c-up")] {
            let print_sess = svc.create_session(CreateSessionParams {
                title: format!("Print Agent {tag}"),
                session_role: Some("contextual".into()),
                context_key: Some(key.into()),
                context_agent: Some("auto".into()),
                cwd: Some(project_dir.to_string_lossy().into_owned()),
                spawn_pty: true,
                ..Default::default()
            })?;
            assert_eq!(
                print_sess.session.cwd.as_deref(),
                Some(expected_ctx_dir.to_string_lossy().as_ref()),
                "print:* ({key:?}) contextual PTY must always isolate to artifact_home/context"
            );
            let _ = svc.close_session(&print_sess.session.session_id);
        }

        // 2. buddy:workspace preserves a real non-$HOME project cwd.
        let buddy_repo = svc.create_session(CreateSessionParams {
            title: "Buddy Repo".into(),
            session_role: Some("contextual".into()),
            context_key: Some("buddy:workspace".into()),
            context_agent: Some("auto".into()),
            cwd: Some(project_dir.to_string_lossy().into_owned()),
            spawn_pty: true,
            ..Default::default()
        })?;
        assert_eq!(
            buddy_repo.session.cwd.as_deref(),
            Some(project_dir.to_string_lossy().as_ref()),
            "buddy:workspace must preserve real non-$HOME project cwd"
        );
        let _ = svc.close_session(&buddy_repo.session.session_id);

        // 3. buddy:workspace with None, empty, tilde variants, $HOME, or a workspace URI resolving
        //    to $HOME (for both spawn_pty=true and spawn_pty=false) falls back to artifact_home/context.
        let home_candidates: Vec<(Option<String>, bool)> = {
            let mut v = vec![
                (None, true),
                (Some(String::new()), true),
                (Some("~".into()), true),
                (Some("~//".into()), true),
                (Some("~/./".into()), true),
            ];
            if let Ok(home) = std::env::var("HOME") {
                v.push((Some(format!("{home}/")), true));
                v.push((Some("local:home".into()), true));
                v.push((Some("local:home".into()), false));
            }
            v
        };
        for (idx, (cwd_opt, spawn_pty)) in home_candidates.into_iter().enumerate() {
            let sess = svc.create_session(CreateSessionParams {
                title: format!("Buddy Fallback {idx}"),
                session_role: Some("contextual".into()),
                context_key: Some(format!("buddy:fallback-{idx}")),
                context_agent: Some("auto".into()),
                cwd: cwd_opt.clone(),
                spawn_pty,
                ..Default::default()
            })?;
            assert_eq!(
                sess.session.cwd.as_deref(),
                Some(expected_ctx_dir.to_string_lossy().as_ref()),
                "buddy fallback cwd={cwd_opt:?} spawn_pty={spawn_pty} must resolve to artifact_home/context"
            );
            let _ = svc.close_session(&sess.session.session_id);
        }

        // 4. Fail-closed security: symlinked artifact_home/context OR symlinked artifact_home must fail closed.
        let symlink_home = root.join("symlink-home");
        fs::create_dir_all(&symlink_home)?;
        let decoy = root.join("decoy-target");
        fs::create_dir_all(&decoy)?;
        symlink(&decoy, symlink_home.join("context"))?;
        let mut sym_cfg = PtydConfig::in_dir(&root.join("ptyd-sym"));
        sym_cfg.artifact_home = symlink_home;
        let mut sym_svc = PtydService::open(sym_cfg)?;
        let sym_err = sym_svc.create_session(CreateSessionParams {
            title: "Symlink Blocked".into(),
            session_role: Some("contextual".into()),
            context_key: Some("print:sym".into()),
            context_agent: Some("auto".into()),
            spawn_pty: true,
            ..Default::default()
        });
        assert!(
            matches!(sym_err, Err(PtydError::Ctl(CtlError::SymlinkRefused(_)))),
            "symlinked artifact_home/context must fail closed with SymlinkRefused, got {sym_err:?}"
        );

        let parent_sym_link = root.join("parent-symlink-home");
        symlink(&decoy, &parent_sym_link)?;
        let mut psym_cfg = PtydConfig::in_dir(&root.join("ptyd-psym"));
        psym_cfg.artifact_home = parent_sym_link;
        let mut psym_svc = PtydService::open(psym_cfg)?;
        let psym_err = psym_svc.create_session(CreateSessionParams {
            title: "Parent Symlink Blocked".into(),
            session_role: Some("contextual".into()),
            context_key: Some("print:psym".into()),
            context_agent: Some("auto".into()),
            spawn_pty: true,
            ..Default::default()
        });
        assert!(
            matches!(psym_err, Err(PtydError::Ctl(CtlError::SymlinkRefused(_)))),
            "symlinked artifact_home parent must fail closed with SymlinkRefused, got {psym_err:?}"
        );

        // 5. Fail-closed security: 0o022 tampered context dir OR 0o022 tampered artifact_home parent must fail closed.
        let tampered_home = root.join("tampered-home");
        let tampered_ctx = tampered_home.join("context");
        fs::create_dir_all(&tampered_ctx)?;
        fs::set_permissions(&tampered_home, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&tampered_ctx, fs::Permissions::from_mode(0o777))?;
        let mut tamp_cfg = PtydConfig::in_dir(&root.join("ptyd-tamp"));
        tamp_cfg.artifact_home = tampered_home;
        let mut tamp_svc = PtydService::open(tamp_cfg)?;
        let tamp_err = tamp_svc.create_session(CreateSessionParams {
            title: "Tampered Blocked".into(),
            session_role: Some("contextual".into()),
            context_key: Some("print:tamp".into()),
            context_agent: Some("auto".into()),
            spawn_pty: true,
            ..Default::default()
        });
        assert!(
            matches!(
                tamp_err,
                Err(PtydError::Ctl(CtlError::InsecurePermissions { .. }))
            ),
            "0777 artifact_home/context must fail closed with InsecurePermissions, got {tamp_err:?}"
        );
        let after_mode = fs::symlink_metadata(&tampered_ctx)?.permissions().mode() & 0o777;
        assert_eq!(after_mode, 0o777, "fail-closed check must not silently chmod");
        let _ = fs::set_permissions(&tampered_ctx, fs::Permissions::from_mode(0o700));

        let tampered_parent = root.join("tampered-parent-home");
        fs::create_dir_all(&tampered_parent)?;
        fs::set_permissions(&tampered_parent, fs::Permissions::from_mode(0o777))?;
        let mut ptamp_cfg = PtydConfig::in_dir(&root.join("ptyd-ptamp"));
        ptamp_cfg.artifact_home = tampered_parent.clone();
        let mut ptamp_svc = PtydService::open(ptamp_cfg)?;
        let ptamp_err = ptamp_svc.create_session(CreateSessionParams {
            title: "Tampered Parent Blocked".into(),
            session_role: Some("contextual".into()),
            context_key: Some("print:ptamp".into()),
            context_agent: Some("auto".into()),
            spawn_pty: true,
            ..Default::default()
        });
        assert!(
            matches!(
                ptamp_err,
                Err(PtydError::Ctl(CtlError::InsecurePermissions { .. }))
            ),
            "0777 artifact_home parent must fail closed with InsecurePermissions, got {ptamp_err:?}"
        );
        let _ = fs::set_permissions(&tampered_parent, fs::Permissions::from_mode(0o700));

        // 6. Pure $HOME normalization covers trailing slash, dot, tilde variants, symlinks, and preserves subdirs.
        let fake_home = root.join("fake-home");
        let fake_project = fake_home.join("repo");
        let fake_home_link = root.join("home-alias");
        fs::create_dir_all(&fake_project)?;
        symlink(&fake_home, &fake_home_link)?;
        let home_os = fake_home.as_os_str();
        assert!(path_resolves_to_home("", Some(home_os)));
        assert!(path_resolves_to_home("~", Some(home_os)));
        assert!(path_resolves_to_home("~/", Some(home_os)));
        assert!(path_resolves_to_home("~//", Some(home_os)));
        assert!(path_resolves_to_home("~/.", Some(home_os)));
        assert!(path_resolves_to_home("~/./", Some(home_os)));
        assert!(path_resolves_to_home("~/repo/..", Some(home_os)));
        assert!(!path_resolves_to_home("~/repo", Some(home_os)));
        assert!(path_resolves_to_home("~", Some(home_os)));
        assert!(path_resolves_to_home("~/", Some(home_os)));
        assert!(path_resolves_to_home(&fake_home.to_string_lossy(), Some(home_os)));
        assert!(path_resolves_to_home(&format!("{}/", fake_home.display()), Some(home_os)));
        assert!(path_resolves_to_home(&format!("{}/.", fake_home.display()), Some(home_os)));
        assert!(path_resolves_to_home(&fake_home_link.to_string_lossy(), Some(home_os)));
        assert!(!path_resolves_to_home(&fake_project.to_string_lossy(), Some(home_os)));

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
