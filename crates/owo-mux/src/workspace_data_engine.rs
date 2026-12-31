//! `Clock`-driven workspace telemetry, caches, panel projection, multi-root polling, and TCC
//! scope-gate engine (`#604`, `#684`, `#692`).
//!
//! Single owner of:
//! - Host metrics (`CpuSample`, `MemorySample`, `VolumesSample`) and `DaemonProcessSampler`
//! - Synchronous [`WorkspaceDataEngine::tick`] plus optional background [`LiveDataPoller`]
//!   preserving `#596`'s `0.0%` idle Condvar pause gate
//! - Left-rail session-root sync, cross-session ticket projection, per-session artifact isolation,
//!   and active vs. sibling TCC-card reconciliation via [`WorkspaceDataEngine::project_panel`]
//! - Multi-root remote `auth.workspace_status` / `workspace_refresh` scheduling, auto-prime,
//!   `Conflict` backoff, and lost-reply timeout recovery
//! - Fleet auth providers (`cli_auth_providers`, `authd_providers`, `authd_online`)
//! - `#586`/`#597` TCC scope gating (`TccDrState`, local vs. remote pauses, partial audit merge)

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use owo_ctl::agent_profile::ProviderQuotaReading;
use owo_ctl::{
    is_permission_denied_io_error, ArtifactRef, Clock, TccDrState, TccGateBlockReason,
    TccGateDecision, TccProtectedFolder, TccScopeGate, UptimeClock,
};
use serde_json::{Map, Value};

use crate::host_probe::{HostProbePort, LiveMacOsHostProbe};
use crate::left_rail::SessionStatus;
use crate::live_data::{
    artifact_entry_from_ref, extract_artifact_refs, extract_repo_from_github_url,
    format_tcc_paused_status, is_placeholder_cwd, map_auth_list_to_providers,
    map_service_health_to_daemons_with_sampler, merge_artifacts, merge_auth_providers,
    merge_permission_health_rows, parse_auth_permissions_local, parse_gh_issues_json,
    reconcile_daemon_versions, reconcile_mux_tcc_revocations, resolve_workspace_root_with_probe,
    sync_tcc_gate_from_permissions, validate_github_repo_slug,
    workspace_has_ticket_source_with_probe, workspace_name_from_cwd, ComponentHealthMeta,
    DaemonProcessSampler, IssuesRefresh, LiveDataPoller, LiveDataUpdate, LivePollInputs,
    LivePollSchedule, LivePollerInit, LiveWakeCallback, SessionPollTarget, SystemMetricsSnapshot,
    DEFAULT_ARTIFACTS_DIR, DEFAULT_MAX_ARTIFACTS, SYSTEM_METRICS_INTERVAL,
};
use crate::monitor_wire::{DaemonHealthRow, MuxTccProbeEntry, PermissionHealthRow};
use crate::right_panel::{ArtifactEntry, TicketEntry, TicketSessionRef};
pub use crate::right_panel::{
    ActiveTccCardUpdate, PanelProjectionScope, RightPanelTccCard, WorkspacePanelProjection,
};
use crate::session_ledger::{is_workspace_uri, lexical_paths_equal};
use crate::top_bar::AuthProviderSummary;

/// Empty-state hint shown when a non-PTY tab has no repo CWD and no open session owns a ticket source.
pub(crate) const EXTERNAL_APP_NO_REPO_TICKETS_MSG: &str = "Select a repo shell to view tickets.";

/// Empty-state hint shown when a folder has neither a git repository nor local tickets.
pub(crate) const NON_GIT_NO_TICKETS_MSG: &str =
    "No git repository or local tickets in this folder.";

/// Injectable single-directory TCC probe used by explicit `Unlock` flows (overridable in tests).
pub type TccFolderProbe = Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>;

/// Injectable process-CWD probe override (defaults to [`HostProbePort::probe_process_cwd`]).
pub type ProcessCwdProbe = Arc<dyn Fn(u32) -> Option<PathBuf> + Send + Sync>;

/// Maximum unique canonical workspace roots polled and aggregated across open sessions (`#684`).
pub(crate) const MAX_TICKET_ROOTS: usize = 16;

/// Read-only `auth.workspace_status` poll cadence per root across multi-root workspaces (`#684`).
pub(crate) const MULTI_ROOT_STATUS_INTERVAL: Duration = Duration::from_secs(30);

/// Cached workspace tickets scoped to a single canonical workspace root directory.
#[derive(Debug, Clone)]
pub struct CachedWorkspaceTickets {
    /// Raw tickets fetched for this root (session linkage is projected dynamically).
    pub tickets: Vec<TicketEntry>,
    /// Optional empty-state, stale, or failure notice reported for this root.
    pub empty_reason: Option<String>,
    /// Unix epoch milliseconds when this root's tickets were last fetched.
    pub updated_unix_ms: Option<u64>,
    /// Optional human-readable repo or workspace label derived for this root.
    pub scope_label: Option<String>,
    /// Whether the latest refresh for this root failed.
    pub failed: bool,
    /// Whether `owo-authd` currently reports an in-flight refresh for this root.
    pub refreshing: bool,
}

/// Lightweight open-session snapshot passed into [`WorkspaceDataEngine`] root sync, panel
/// projection, and multi-root remote polling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketSessionDescriptor {
    /// Stable left-rail session ID.
    pub session_id: String,
    /// Display title of the session from the left rail.
    pub title: String,
    /// Explicit session name used for fallback scope labels when non-empty.
    pub name: String,
    /// Compact 3-character uppercase monogram (`SHE`, `CLD`, `AGY`, etc.).
    pub monogram: String,
    /// Current session execution status driving the fold-down status pip color.
    pub status: SessionStatus,
    /// Raw working directory path (or workspace URI) owned by this session, if any.
    pub cwd: Option<PathBuf>,
    /// `true` for interactive PTY sessions; `false` for `ExternalApp`, `Print`, or surface tiles.
    pub accepts_pty_input: bool,
}

/// Aggregated workspace-wide tickets projected across all open sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AggregatedTicketsProjection {
    /// Deduplicated tickets with linked [`TicketSessionRef`]s in deterministic left-rail order.
    pub tickets: Vec<TicketEntry>,
    /// Most recent `updated_unix_ms` across contributing cached roots.
    pub updated_unix_ms: Option<u64>,
    /// Footer scope label: single repo short name when 1 repo, `"{n} repos"` when `> 1`.
    pub scope_label: Option<String>,
    /// Truthful empty-state, stale, or failure notice when relevant.
    pub empty_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum TicketSourceKey {
    GithubRepo(String),
    LocalRoot(PathBuf),
}

fn extract_github_repo_slug(ticket: &TicketEntry) -> Option<String> {
    ticket
        .url
        .as_deref()
        .and_then(extract_repo_from_github_url)
        .or_else(|| validate_github_repo_slug(&ticket.repo))
}

fn normalize_ticket_id_slug(id: &str) -> String {
    id.trim().trim_start_matches('#').to_ascii_lowercase()
}

fn is_no_ticket_source_notice(msg: &str) -> bool {
    msg == "No git repository or local tickets in this folder."
        || msg.starts_with("No local tickets or GitHub remote")
}

/// Resolves `raw_cwd` to its canonical workspace root strictly after passing `tcc_gate`
/// without requiring a lock on [`WorkspaceDataEngine`]. Fails closed on TCC pauses and `EPERM`.
pub(crate) fn resolve_allowed_workspace_root_with_probe(
    probe: &dyn HostProbePort,
    tcc_gate: &TccScopeGate,
    raw_cwd: &Path,
) -> Option<PathBuf> {
    if raw_cwd.as_os_str().is_empty()
        || is_placeholder_cwd(raw_cwd)
        || is_workspace_uri(raw_cwd)
    {
        return None;
    }
    if !tcc_gate.check_path(raw_cwd).is_allowed() {
        return None;
    }
    let canon = match probe.canonicalize(raw_cwd) {
        Ok(c) => c,
        Err(err) if is_permission_denied_io_error(&err) => return None,
        Err(_) => raw_cwd.to_path_buf(),
    };
    if !tcc_gate.check_path(&canon).is_allowed() {
        return None;
    }
    let root = resolve_workspace_root_with_probe(probe, &canon);
    if !tcc_gate.check_path(&root).is_allowed() {
        return None;
    }
    Some(root)
}

pub(crate) fn canonical_workspace_key(probe: &dyn HostProbePort, cwd: &Path) -> PathBuf {
    probe.canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

/// Evaluates whether a stale `auth.workspace_status` reply should trigger an automatic
/// `workspace_refresh` prime, performing all [`HostProbePort`] filesystem checks strictly
/// OUTSIDE `Mutex<MuxRuntime>`. Returns `Some(canonical_key)` when eligible.
#[must_use]
pub(crate) fn auto_prime_candidate_key(
    probe: &dyn HostProbePort,
    result: &Map<String, Value>,
    cwd: &Path,
) -> Option<PathBuf> {
    if result.get("refreshing") == Some(&Value::Bool(true))
        || result.get("failed") == Some(&Value::Bool(true))
        || result.get("stale") != Some(&Value::Bool(true))
    {
        return None;
    }
    if !workspace_has_ticket_source_with_probe(probe, cwd) {
        return None;
    }
    Some(canonical_workspace_key(probe, cwd))
}

/// Off-lock helper resolving whether a non-refresh `auth.workspace_status` reply should enqueue
/// an automatic `workspace_refresh` prime under `tcc_gate`. Short-circuits before any filesystem
/// probe when the reply is TCC-paused, refreshing, failed, or not stale.
#[must_use]
pub(crate) fn resolve_auto_prime_key_off_lock(
    probe: &dyn HostProbePort,
    tcc_gate: &TccScopeGate,
    result: &Map<String, Value>,
    cwd: &Path,
) -> Option<PathBuf> {
    if result.get("tcc_paused") == Some(&Value::Bool(true))
        || result.get("refreshing") == Some(&Value::Bool(true))
        || result.get("failed") == Some(&Value::Bool(true))
        || result.get("stale") != Some(&Value::Bool(true))
        || !tcc_gate.check_path(cwd).is_allowed()
    {
        return None;
    }
    let root = resolve_allowed_workspace_root_with_probe(probe, tcc_gate, cwd)?;
    auto_prime_candidate_key(probe, result, &root)
}

/// Single off-lock root resolution entry `(raw_cwd, Option<(canonical_root, has_ticket_source)>)`.
pub(crate) type ResolvedSessionCwd = (PathBuf, Option<(PathBuf, bool)>);

/// Off-lock helper resolving a batch of uncached session CWDs into [`ResolvedSessionCwd`]
/// pairs without holding `Mutex<MuxController>`.
#[must_use]
pub(crate) fn resolve_session_cwds_off_lock(
    probe: &dyn HostProbePort,
    tcc_gate: &TccScopeGate,
    cwds: &[PathBuf],
) -> Vec<ResolvedSessionCwd> {
    cwds.iter()
        .map(|raw| {
            let resolved = resolve_allowed_workspace_root_with_probe(probe, tcc_gate, raw)
                .map(|root| {
                    let has_source = workspace_has_ticket_source_with_probe(probe, &root);
                    (root, has_source)
                });
            (raw.clone(), resolved)
        })
        .collect()
}

/// Cached per-session artifacts merging owner `ptyd.artifact_list`, workspace files, live
/// `owod` `ArtifactRef` state/events, and any per-session owner error notice.
#[derive(Debug, Clone, Default)]
struct CachedSessionArtifacts {
    owner_files: Vec<ArtifactEntry>,
    workspace_files: Vec<ArtifactEntry>,
    live_state_artifacts: BTreeMap<String, Vec<(ArtifactRef, u64)>>,
    live_event_artifacts: Vec<(ArtifactRef, u64)>,
    list_error: Option<String>,
}

/// Shared left-rail and Right Panel snapshot context passed into [`WorkspaceDataEngine`]
/// projection and status-ingest entry points.
#[derive(Debug, Clone, Copy)]
pub struct PanelProjectionContext<'a> {
    /// Open left-rail sessions in display order.
    pub sessions: &'a [TicketSessionDescriptor],
    /// Currently active left-rail session ID.
    pub active_session_id: &'a str,
    /// Left-rail title revision mixed into the steady-state projection fingerprint.
    pub title_revision: u64,
    /// Existing `RightPanelState::tickets_empty_reason` preserved when steady-state cache has no
    /// newer empty notice.
    pub prev_tickets_empty_reason: Option<&'a str>,
    /// Whether the panel was previously showing any TCC pause card so clearing TCC never leaves
    /// a stale pause message behind in `tickets_empty_reason`.
    pub was_showing_tcc_card: bool,
}

impl<'a> PanelProjectionContext<'a> {
    /// Builds a clean context for `(sessions, active_session_id)` with default revision/notices.
    #[must_use]
    pub const fn new(sessions: &'a [TicketSessionDescriptor], active_session_id: &'a str) -> Self {
        Self {
            sessions,
            active_session_id,
            title_revision: 0,
            prev_tickets_empty_reason: None,
            was_showing_tcc_card: false,
        }
    }
}

/// Inputs for [`WorkspaceDataEngine::project_panel`].
#[derive(Debug, Clone)]
pub struct PanelProjectionRequest<'a> {
    /// Shared left-rail sessions and previous Right Panel notice context.
    pub ctx: PanelProjectionContext<'a>,
    /// Protected folders that transitioned `Paused -> Allowed` in the triggering TCC reconcile.
    pub newly_unlocked_folders: Option<&'a BTreeSet<TccProtectedFolder>>,
    /// Authoritatively reconcile `tcc_card` (`true` on scope/TCC changes; `false` preserves an
    /// already-staged active TCC/audit CTA card during steady-state ticket refreshes).
    pub reconcile_active_tcc: bool,
    /// Emit an explicit fallback empty notice when no cached notice exists yet.
    pub force_fallback_empty: bool,
    /// Clear `preview_artifact_idx` and per-session artifact list error (active session/CWD switch).
    pub reset_artifact_preview: bool,
}

impl<'a> PanelProjectionRequest<'a> {
    /// Builds a default authoritative panel projection request for `(sessions, active_session_id)`.
    #[must_use]
    pub const fn authoritative(
        sessions: &'a [TicketSessionDescriptor],
        active_session_id: &'a str,
    ) -> Self {
        Self {
            ctx: PanelProjectionContext::new(sessions, active_session_id),
            newly_unlocked_folders: None,
            reconcile_active_tcc: true,
            force_fallback_empty: true,
            reset_artifact_preview: false,
        }
    }

    /// Builds a steady-state panel projection request from `ctx`.
    #[must_use]
    pub const fn steady(ctx: PanelProjectionContext<'a>, reconcile_active_tcc: bool) -> Self {
        Self {
            ctx,
            newly_unlocked_folders: None,
            reconcile_active_tcc,
            force_fallback_empty: false,
            reset_artifact_preview: false,
        }
    }
}

/// Optional buddy-reaction summary emitted when a root's cached ticket set changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketChangeNotification {
    /// `true` when any ticket transitioned into `"done"` or `"closed"`.
    pub completed: bool,
    /// Representative ticket title for the buddy reaction banner.
    pub title: String,
}

/// Inputs for [`WorkspaceDataEngine::ingest_root_tickets`].
pub struct RootTicketsIngestInput<'a> {
    /// Representative session ID whose workspace reported the ticket update.
    pub target_sid: &'a str,
    /// Raw or canonical workspace path associated with the update.
    pub cwd: &'a Path,
    /// Parsed issue rows and empty/stale notice.
    pub refresh: IssuesRefresh,
    /// Unix epoch milliseconds when the snapshot was fetched.
    pub updated_unix_ms: u64,
    /// Whether the refresh failed.
    pub failed: bool,
    /// Whether a refresh is still running.
    pub refreshing: bool,
    /// Shared left-rail and Right Panel snapshot context.
    pub ctx: PanelProjectionContext<'a>,
}

/// Inputs for [`WorkspaceDataEngine::ingest_workspace_status`].
pub struct WorkspaceStatusIngestInput<'a> {
    /// Representative session ID associated with the `auth.workspace_*` RPC.
    pub sid: &'a str,
    /// Workspace path carried on the `auth.workspace_*` RPC.
    pub cwd: &'a Path,
    /// Parsed JSON payload on success, or `None` when `owo-authd` failed / was unavailable.
    pub result: Option<&'a Map<String, Value>>,
    /// Shared left-rail and Right Panel snapshot context.
    pub ctx: PanelProjectionContext<'a>,
}

/// Side-effect summary returned by [`WorkspaceDataEngine::ingest_workspace_status`],
/// [`WorkspaceDataEngine::on_remote_poll_reply`], and [`WorkspaceDataEngine::on_remote_poll_error`].
#[derive(Debug, Clone, Default)]
pub struct WorkspaceStatusIngestOutcome {
    /// `true` when the reply belonged to a live session and updated workspace state.
    pub accepted: bool,
    /// `true` when CLI auth providers were refreshed (caller should sync Top Bar).
    pub auth_providers_updated: bool,
    /// Parsed provider quota readings to forward to `BoringShell::set_provider_quota`.
    pub quotas: Vec<ProviderQuotaReading>,
    /// `true` when TCC pause state changed (caller should refresh Monitor/Health surfaces).
    pub tcc_state_changed: bool,
    /// Optional buddy-reaction completion/change summary.
    pub ticket_notification: Option<TicketChangeNotification>,
    /// Unified Right Panel projection ready to apply via `RightPanelState::apply_workspace_projection`.
    pub projection: Option<WorkspacePanelProjection>,
}

/// Cooldown between automatic `auth.workspace_refresh` primes per canonical repo root.
pub(crate) const WORKSPACE_AUTO_PRIME_COOLDOWN: Duration = Duration::from_secs(60);

/// Pure in-memory dispatch plan emitted by [`WorkspaceDataEngine::plan_remote_poll_step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspacePollAction {
    /// Representative left-rail session ID owning the target root.
    pub sid: String,
    /// Canonical workspace root path sent as `arguments.cwd`.
    pub cwd: String,
    /// `true` for `auth.workspace_refresh`, `false` for read-only `auth.workspace_status`.
    pub is_refresh: bool,
    /// `true` when initiated by explicit user `⌘R` / TCC unlock rather than background auto-prime.
    pub is_explicit: bool,
}

/// Inputs for [`WorkspaceDataEngine::plan_remote_poll_step`].
pub struct RemotePollStepInput<'a> {
    /// Open left-rail sessions in display order.
    pub sessions: &'a [TicketSessionDescriptor],
    /// Currently active left-rail session ID.
    pub active_session_id: &'a str,
    /// Optional urgent explicit refresh target already resolved off-lock (from `⌘R` or unlock).
    pub urgent_refresh: Option<(String, PathBuf)>,
    /// Optional TCC pause observed off-lock on an urgent explicit refresh target.
    pub urgent_tcc_pause: Option<(String, String, TccProtectedFolder, TccGateBlockReason)>,
    /// `true` when explicit `⌘R` fan-out should enqueue all sourced open roots.
    pub refresh_all_roots: bool,
    /// `true` when running in live workspace mode (`false` suppresses remote polling).
    pub is_live_workspace: bool,
    /// `true` when `owo-authd` is online.
    pub auth_online: bool,
    /// `true` while an `auth.workspace_*` RPC is already in flight.
    pub workspace_pending: bool,
}

/// Result returned by [`WorkspaceDataEngine::plan_remote_poll_step`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemotePollStepOutcome {
    /// Next serial `auth.workspace_status` / `workspace_refresh` RPC to dispatch, if any.
    /// When `action.is_refresh` is `true`, auto-prime cooldown is already recorded atomically.
    pub action: Option<WorkspacePollAction>,
    /// `true` when a newly observed TCC pause changed deduplication state and requires UI refresh.
    pub tcc_state_changed: bool,
}

/// Inputs for [`WorkspaceDataEngine::on_remote_poll_reply`].
pub struct RemotePollReplyInput<'a> {
    /// Representative session ID carried on the in-flight `PendingMuxReq::Workspace`.
    pub sid: &'a str,
    /// Workspace path carried on the in-flight `PendingMuxReq::Workspace`.
    pub cwd: &'a Path,
    /// Parsed `ResOk` payload returned by `owo-authd`.
    pub result: &'a Map<String, Value>,
    /// Optional canonical auto-prime key resolved off-lock via [`resolve_auto_prime_key_off_lock`].
    pub auto_prime_key: Option<&'a Path>,
    /// Shared left-rail and Right Panel snapshot context.
    pub ctx: PanelProjectionContext<'a>,
}

/// Inputs for [`WorkspaceDataEngine::on_remote_poll_error`].
pub struct RemotePollErrorInput<'a> {
    /// Representative session ID carried on the failed `PendingMuxReq::Workspace`.
    pub sid: &'a str,
    /// Workspace path carried on the failed `PendingMuxReq::Workspace`.
    pub cwd: &'a Path,
    /// `true` when the failed RPC was `auth.workspace_refresh`.
    pub is_refresh: bool,
    /// `true` when the failed RPC was an explicit user `⌘R` / unlock refresh.
    pub is_explicit: bool,
    /// `true` when `owo-authd` returned `ErrorCode::Conflict` (another refresh already in flight).
    pub is_conflict: bool,
    /// Shared left-rail and Right Panel snapshot context.
    pub ctx: PanelProjectionContext<'a>,
}

/// Remote `auth.workspace_status` / `workspace_refresh` multi-root serial poll & auto-prime state
/// owned internally by [`WorkspaceDataEngine`] (`#604`, `#684`, `#692`).
#[derive(Debug, Clone, Default)]
struct RemoteWorkspacePollState {
    last_poll_ms_by_root: HashMap<PathBuf, u64>,
    delay_by_root: HashMap<PathBuf, Duration>,
    refreshing_root: Option<PathBuf>,
    explicit_refresh_queue: VecDeque<(String, PathBuf)>,
    explicit_retry_after_ms: Option<u64>,
    auto_prime_queue: VecDeque<(String, PathBuf)>,
    auto_primed: HashMap<PathBuf, u64>,
    tcc_paused_key: Option<(String, String, TccProtectedFolder, TccGateBlockReason)>,
}

/// Inputs for [`RemoteWorkspacePollState::next_workspace_poll_action`].
struct WorkspacePollContext<'a> {
    eligible_roots: &'a [(String, PathBuf)],
    workspace_refresh: Option<(String, PathBuf)>,
    is_live_ws: bool,
    auth_online: bool,
    workspace_pending: bool,
    now_ms: u64,
}

impl RemoteWorkspacePollState {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn invalidate_for_refresh(&mut self) {
        self.auto_primed.clear();
        self.last_poll_ms_by_root.clear();
        self.delay_by_root.clear();
        self.refreshing_root = None;
    }

    fn clear_tcc_pause(&mut self) {
        self.tcc_paused_key = None;
        self.last_poll_ms_by_root.clear();
    }

    /// Clears only the paused-banner dedup key (e.g. when leaving a protected workspace).
    pub(crate) fn clear_tcc_pause_key(&mut self) {
        self.tcc_paused_key = None;
    }

    /// Records a remote TCC pause key, returning `true` when it changed (caller should emit UI).
    pub(crate) fn record_tcc_pause_if_changed(
        &mut self,
        sid: &str,
        cwd: &str,
        folder: TccProtectedFolder,
        reason: TccGateBlockReason,
    ) -> bool {
        let key = (sid.to_owned(), cwd.to_owned(), folder, reason);
        if self.tcc_paused_key.as_ref() != Some(&key) {
            self.tcc_paused_key = Some(key);
            return true;
        }
        false
    }

    /// Sets the deduplicated remote TCC pause key unconditionally.
    pub(crate) fn set_tcc_pause_key(
        &mut self,
        sid: &str,
        cwd: &str,
        folder: TccProtectedFolder,
        reason: TccGateBlockReason,
    ) {
        self.tcc_paused_key = Some((sid.to_owned(), cwd.to_owned(), folder, reason));
    }

    /// Enqueues explicit `⌘R` refreshes across eligible open roots in priority order (deduped).
    pub(crate) fn queue_explicit_refreshes(
        &mut self,
        targets: impl IntoIterator<Item = (String, PathBuf)>,
    ) {
        self.explicit_retry_after_ms = None;
        for (sid, root) in targets {
            self.auto_primed.remove(&root);
            if !self
                .explicit_refresh_queue
                .iter()
                .any(|(_, queued)| queued == &root)
            {
                self.explicit_refresh_queue.push_back((sid, root));
            }
        }
    }

    /// Re-queues an explicit refresh at the front of the queue after a transient dispatch failure.
    pub(crate) fn requeue_explicit_refresh(&mut self, sid: String, root: PathBuf) {
        self.auto_primed.remove(&root);
        self.explicit_refresh_queue
            .retain(|(_, queued)| queued != &root);
        self.explicit_refresh_queue.push_front((sid, root));
    }

    /// Rekeys session IDs stored inside queued poll targets and TCC pause deduplication state.
    pub(crate) fn rename_session(&mut self, old_id: &str, new_id: &str) {
        for (sid, _) in &mut self.explicit_refresh_queue {
            if sid == old_id {
                *sid = new_id.to_owned();
            }
        }
        for (sid, _) in &mut self.auto_prime_queue {
            if sid == old_id {
                *sid = new_id.to_owned();
            }
        }
        if let Some((ref mut sid, _, _, _)) = self.tcc_paused_key {
            if sid == old_id {
                *sid = new_id.to_owned();
            }
        }
    }

    /// Prunes poll metadata for roots no longer referenced by any live session.
    pub(crate) fn retain_live_roots(&mut self, live_roots: &HashSet<PathBuf>) {
        self.last_poll_ms_by_root
            .retain(|root, _| live_roots.contains(root));
        self.delay_by_root
            .retain(|root, _| live_roots.contains(root));
        self.explicit_refresh_queue
            .retain(|(_, root)| live_roots.contains(root));
        self.auto_prime_queue
            .retain(|(_, root)| live_roots.contains(root));
        if self
            .refreshing_root
            .as_ref()
            .is_some_and(|root| !live_roots.contains(root))
        {
            self.refreshing_root = None;
        }
    }

    fn root_delay_ms(&self, root: &Path) -> u64 {
        let dur = self
            .delay_by_root
            .get(root)
            .copied()
            .unwrap_or(MULTI_ROOT_STATUS_INTERVAL);
        u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)
    }

    /// Pure in-memory serial multi-root decision for the next `auth.workspace_status` /
    /// `workspace_refresh` RPC. Respects `owo-authd`'s single-active-refresh lock while
    /// allowing read-only `workspace_status` polls across sibling roots.
    pub(crate) fn next_workspace_poll_action(
        &mut self,
        ctx: WorkspacePollContext<'_>,
    ) -> Option<WorkspacePollAction> {
        if !ctx.is_live_ws {
            return None;
        }
        if let Some((sid, root)) = ctx.workspace_refresh {
            self.auto_primed.remove(&root);
            self.explicit_retry_after_ms = None;
            self.explicit_refresh_queue
                .retain(|(_, queued)| queued != &root);
            self.explicit_refresh_queue.push_front((sid, root));
        }
        if !ctx.auth_online || ctx.workspace_pending {
            return None;
        }

        let is_eligible = |root: &Path| ctx.eligible_roots.iter().any(|(_, r)| r == root);
        if self
            .refreshing_root
            .as_deref()
            .is_some_and(|r| !is_eligible(r))
        {
            self.refreshing_root = None;
        }

        let explicit_ready = self
            .explicit_retry_after_ms
            .is_none_or(|until| ctx.now_ms >= until);
        if self.refreshing_root.is_none() && explicit_ready {
            self.explicit_retry_after_ms = None;
            while let Some((sid, root)) = self.explicit_refresh_queue.pop_front() {
                if !is_eligible(&root) {
                    continue;
                }
                self.last_poll_ms_by_root.insert(root.clone(), ctx.now_ms);
                return Some(WorkspacePollAction {
                    sid,
                    cwd: root.to_string_lossy().into_owned(),
                    is_refresh: true,
                    is_explicit: true,
                });
            }

            let cooldown_ms =
                u64::try_from(WORKSPACE_AUTO_PRIME_COOLDOWN.as_millis()).unwrap_or(u64::MAX);
            while let Some((sid, root)) = self.auto_prime_queue.pop_front() {
                if !is_eligible(&root) {
                    continue;
                }
                let on_cooldown = self
                    .auto_primed
                    .get(&root)
                    .is_some_and(|last| ctx.now_ms.saturating_sub(*last) < cooldown_ms);
                if on_cooldown {
                    continue;
                }
                self.last_poll_ms_by_root.insert(root.clone(), ctx.now_ms);
                return Some(WorkspacePollAction {
                    sid,
                    cwd: root.to_string_lossy().into_owned(),
                    is_refresh: true,
                    is_explicit: false,
                });
            }
        }

        if let Some(ref active_refresh_root) = self.refreshing_root {
            if let Some((sid, root)) = ctx
                .eligible_roots
                .iter()
                .find(|(_, r)| r == active_refresh_root)
            {
                let delay_ms = self.root_delay_ms(root);
                let due = self
                    .last_poll_ms_by_root
                    .get(root)
                    .is_none_or(|t| ctx.now_ms.saturating_sub(*t) >= delay_ms);
                if due {
                    self.last_poll_ms_by_root.insert(root.clone(), ctx.now_ms);
                    return Some(WorkspacePollAction {
                        sid: sid.clone(),
                        cwd: root.to_string_lossy().into_owned(),
                        is_refresh: false,
                        is_explicit: false,
                    });
                }
            }
        }

        for (sid, root) in ctx.eligible_roots.iter().take(MAX_TICKET_ROOTS) {
            let delay_ms = self.root_delay_ms(root);
            let due = self
                .last_poll_ms_by_root
                .get(root)
                .is_none_or(|t| ctx.now_ms.saturating_sub(*t) >= delay_ms);
            if due {
                self.last_poll_ms_by_root.insert(root.clone(), ctx.now_ms);
                return Some(WorkspacePollAction {
                    sid: sid.clone(),
                    cwd: root.to_string_lossy().into_owned(),
                    is_refresh: false,
                    is_explicit: false,
                });
            }
        }
        None
    }

    /// Records a dispatched `workspace_refresh` canonical root in the bounded auto-prime cooldown map.
    pub(crate) fn record_auto_primed(&mut self, canonical_root: PathBuf, now_ms: u64) {
        let cooldown_ms =
            u64::try_from(WORKSPACE_AUTO_PRIME_COOLDOWN.as_millis()).unwrap_or(u64::MAX);
        if self.auto_primed.len() >= 64 {
            self.auto_primed
                .retain(|_, t| now_ms.saturating_sub(*t) < cooldown_ms);
        }
        self.auto_primed.insert(canonical_root, now_ms);
    }

    /// Removes a canonical root from `auto_primed` when dispatch fails or hits `Conflict`.
    pub(crate) fn rollback_auto_primed(&mut self, canonical_root: &Path) {
        self.auto_primed.remove(canonical_root);
    }

    /// Applies a `workspace_status`/`workspace_refresh` reply: updates per-root delay and
    /// `refreshing_root`, and queues `auto_prime` when `auto_prime_root` is outside cooldown.
    pub(crate) fn record_workspace_poll_result(
        &mut self,
        sid: &str,
        root: &Path,
        is_refreshing: bool,
        next_delay: Duration,
        auto_prime_root: Option<&Path>,
        now_ms: u64,
    ) {
        let root_buf = root.to_path_buf();
        self.delay_by_root.insert(root_buf.clone(), next_delay);
        if is_refreshing {
            self.refreshing_root = Some(root_buf.clone());
        } else if self.refreshing_root.as_deref() == Some(root) {
            self.refreshing_root = None;
        }
        if let Some(key) = auto_prime_root {
            let cooldown_ms =
                u64::try_from(WORKSPACE_AUTO_PRIME_COOLDOWN.as_millis()).unwrap_or(u64::MAX);
            let eligible = self
                .auto_primed
                .get(key)
                .is_none_or(|last| now_ms.saturating_sub(*last) >= cooldown_ms);
            if eligible
                && !self
                    .auto_prime_queue
                    .iter()
                    .any(|(_, queued)| queued == root)
            {
                self.auto_prime_queue
                    .push_back((sid.to_owned(), root_buf));
            }
        }
    }

    /// Handles `Conflict` on a refresh RPC: clears `root` from cooldown, backs off 500ms,
    /// and re-queues explicit `⌘R` refreshes behind the backoff window.
    pub(crate) fn record_workspace_poll_conflict(
        &mut self,
        sid: &str,
        root: &Path,
        is_explicit: bool,
        now_ms: u64,
    ) {
        self.auto_primed.remove(root);
        self.delay_by_root
            .insert(root.to_path_buf(), Duration::from_millis(500));
        if is_explicit {
            self.requeue_explicit_refresh(sid.to_owned(), root.to_path_buf());
            self.explicit_retry_after_ms = Some(now_ms.saturating_add(500));
        }
    }

    /// Handles an RPC timeout swept by `sweep_expired_pending_reqs`: unlocks `refreshing_root`
    /// and rolls back `auto_primed` so refreshes never wedge forever.
    pub(crate) fn record_workspace_poll_timeout(&mut self, root: &Path, is_refresh: bool) {
        if self.refreshing_root.as_deref() == Some(root) {
            self.refreshing_root = None;
        }
        if is_refresh {
            self.auto_primed.remove(root);
        }
        self.delay_by_root
            .insert(root.to_path_buf(), MULTI_ROOT_STATUS_INTERVAL);
    }

    /// Handles non-conflict workspace RPC errors: clears active refresh lock and resets cadence.
    pub(crate) fn record_workspace_poll_error(&mut self, root: &Path) {
        if self.refreshing_root.as_deref() == Some(root) {
            self.refreshing_root = None;
        }
        self.delay_by_root
            .insert(root.to_path_buf(), MULTI_ROOT_STATUS_INTERVAL);
    }
}

/// Single `Clock`-driven owner for workspace telemetry, left-rail session-root sync,
/// cross-session ticket & per-session artifact projection, active vs. sibling TCC reconciliation,
/// multi-root remote polling, auth providers, and background polling (`#604`, `#684`, `#692`).
pub struct WorkspaceDataEngine<P: HostProbePort = LiveMacOsHostProbe, C: Clock = UptimeClock> {
    probe: P,
    clock: C,
    daemon_sampler: DaemonProcessSampler,
    live_poller: Option<LiveDataPoller>,
    sync_schedule: LivePollSchedule,
    pending_updates: VecDeque<LiveDataUpdate>,
    force_next_tick: bool,
    paused: bool,
    artifacts_dir: String,
    cli_auth_providers: Vec<AuthProviderSummary>,
    authd_providers: Vec<AuthProviderSummary>,
    authd_online: bool,
    ptyd_online: bool,
    active_right_panel_session_id: String,
    active_right_panel_cwd: PathBuf,
    workspace_tickets_cache: HashMap<PathBuf, CachedWorkspaceTickets>,
    session_workspace_roots: HashMap<String, PathBuf>,
    session_raw_cwds: HashMap<String, PathBuf>,
    root_resolution_cache: HashMap<PathBuf, (u64, Option<(PathBuf, bool)>)>,
    root_has_ticket_source: HashMap<PathBuf, bool>,
    tcc_gate_epoch: u64,
    ticket_cache_revision: u64,
    ticket_workspaces: Vec<PathBuf>,
    session_artifacts_cache: HashMap<String, CachedSessionArtifacts>,
    component_health_meta: BTreeMap<String, ComponentHealthMeta>,
    permissions_by_service: BTreeMap<String, Vec<PermissionHealthRow>>,
    auth_permissions_local: Vec<PermissionHealthRow>,
    auth_permissions_local_received: bool,
    auto_perm_audit_fallback: bool,
    tcc_gate: TccScopeGate,
    local_tcc_paused_scopes: BTreeMap<TccProtectedFolder, TccGateBlockReason>,
    remote_tcc_paused_scopes: BTreeMap<TccProtectedFolder, TccGateBlockReason>,
    tcc_folder_probe_override: Option<TccFolderProbe>,
    mux_tcc_probe_override: Option<Vec<MuxTccProbeEntry>>,
    ptyd_session_targets: Vec<SessionPollTarget>,
    process_cwd_probe_override: Option<ProcessCwdProbe>,
    probed_set_cwds: HashMap<String, String>,
    pulled_artifact_paths: HashMap<String, PathBuf>,
    last_tickets_updated_label: Option<String>,
    unstable_mux_or_daemon_bundles: Vec<String>,
    last_projection_fp: u64,
    remote_poll: RemoteWorkspacePollState,
}

impl<P: HostProbePort, C: Clock> WorkspaceDataEngine<P, C> {
    /// Creates a fresh [`WorkspaceDataEngine`] bound to `probe` and `clock` with zero host I/O.
    #[must_use]
    pub fn new(probe: P, clock: C) -> Self {
        Self {
            probe,
            clock,
            daemon_sampler: DaemonProcessSampler::default(),
            live_poller: None,
            sync_schedule: LivePollSchedule::new(SYSTEM_METRICS_INTERVAL, true),
            pending_updates: VecDeque::new(),
            force_next_tick: false,
            paused: false,
            artifacts_dir: DEFAULT_ARTIFACTS_DIR.to_owned(),
            cli_auth_providers: Vec::new(),
            authd_providers: Vec::new(),
            authd_online: false,
            ptyd_online: false,
            active_right_panel_session_id: String::new(),
            active_right_panel_cwd: PathBuf::new(),
            workspace_tickets_cache: HashMap::new(),
            session_workspace_roots: HashMap::new(),
            session_raw_cwds: HashMap::new(),
            root_resolution_cache: HashMap::new(),
            root_has_ticket_source: HashMap::new(),
            tcc_gate_epoch: 1,
            ticket_cache_revision: 1,
            ticket_workspaces: Vec::new(),
            session_artifacts_cache: HashMap::new(),
            component_health_meta: BTreeMap::new(),
            permissions_by_service: BTreeMap::new(),
            auth_permissions_local: Vec::new(),
            auth_permissions_local_received: false,
            auto_perm_audit_fallback: true,
            tcc_gate: TccScopeGate::new(),
            local_tcc_paused_scopes: BTreeMap::new(),
            remote_tcc_paused_scopes: BTreeMap::new(),
            tcc_folder_probe_override: None,
            mux_tcc_probe_override: None,
            ptyd_session_targets: Vec::new(),
            process_cwd_probe_override: None,
            probed_set_cwds: HashMap::new(),
            pulled_artifact_paths: HashMap::new(),
            last_tickets_updated_label: None,
            unstable_mux_or_daemon_bundles: Vec::new(),
            last_projection_fp: 0,
            remote_poll: RemoteWorkspacePollState::default(),
        }
    }

    /// Returns a reference to the immutable [`HostProbePort`] bound at construction.
    #[must_use]
    pub fn probe(&self) -> &P {
        &self.probe
    }

    /// Returns a reference to the underlying [`Clock`].
    #[must_use]
    pub fn clock(&self) -> &C {
        &self.clock
    }

    fn bump_tcc_gate_epoch(&mut self) {
        self.tcc_gate_epoch = self.tcc_gate_epoch.wrapping_add(1);
        self.ticket_cache_revision = self.ticket_cache_revision.wrapping_add(1);
        self.root_resolution_cache.clear();
    }

    fn invalidate_root_resolution_cache(&mut self) {
        self.root_resolution_cache.clear();
        self.root_has_ticket_source.clear();
        self.ticket_cache_revision = self.ticket_cache_revision.wrapping_add(1);
    }

    fn cached_root_has_ticket_source(&self, root: &Path) -> bool {
        self.root_has_ticket_source
            .get(root)
            .copied()
            .unwrap_or(false)
    }

    /// Returns `(tcc_gate_epoch, uncached_cwds)` for any session CWD that is not yet cached at
    /// the current TCC epoch and passes [`TccScopeGate`], enabling callers to resolve roots
    /// strictly off-lock via [`resolve_session_cwds_off_lock`] before [`Self::commit_resolved_session_cwds`].
    #[must_use]
    pub(crate) fn collect_uncached_session_cwds<'a>(
        &self,
        cwds: impl IntoIterator<Item = &'a Path>,
    ) -> (u64, Vec<PathBuf>) {
        let mut seen = HashSet::new();
        let mut uncached = Vec::new();
        for raw in cwds {
            if raw.as_os_str().is_empty() || is_placeholder_cwd(raw) || is_workspace_uri(raw) {
                continue;
            }
            if !self.tcc_gate.check_path(raw).is_allowed() {
                continue;
            }
            let cached_current = self
                .root_resolution_cache
                .get(raw)
                .is_some_and(|(ep, _)| *ep == self.tcc_gate_epoch);
            if !cached_current && seen.insert(raw.to_path_buf()) {
                uncached.push(raw.to_path_buf());
            }
        }
        (self.tcc_gate_epoch, uncached)
    }

    /// Commits off-lock root resolution results into `root_resolution_cache` and
    /// `root_has_ticket_source` iff `epoch` still matches `self.tcc_gate_epoch` (CAS epoch guard).
    pub(crate) fn commit_resolved_session_cwds(
        &mut self,
        epoch: u64,
        resolved: Vec<ResolvedSessionCwd>,
    ) {
        if epoch != self.tcc_gate_epoch {
            return;
        }
        for (raw, entry) in resolved {
            if let Some((ref root, has_source)) = entry {
                self.root_has_ticket_source.insert(root.clone(), has_source);
            }
            self.root_resolution_cache.insert(raw, (epoch, entry));
        }
    }

    fn resolve_and_cache_root(&mut self, raw_cwd: &Path) -> Option<PathBuf> {
        if raw_cwd.as_os_str().is_empty()
            || is_placeholder_cwd(raw_cwd)
            || is_workspace_uri(raw_cwd)
        {
            return None;
        }
        if let Some((epoch, cached)) = self.root_resolution_cache.get(raw_cwd) {
            if *epoch == self.tcc_gate_epoch {
                return cached.as_ref().map(|(root, _)| root.clone());
            }
        }
        let resolved = self.resolve_allowed_workspace_root(raw_cwd).map(|root| {
            let has_source = workspace_has_ticket_source_with_probe(&self.probe, &root);
            self.root_has_ticket_source.insert(root.clone(), has_source);
            (root, has_source)
        });
        let ret = resolved.as_ref().map(|(root, _)| root.clone());
        self.root_resolution_cache
            .insert(raw_cwd.to_path_buf(), (self.tcc_gate_epoch, resolved));
        ret
    }

    /// Updates the active workspace `(session_id, cwd)`, refreshing its resolved root when
    /// TCC allows and notifying any running background poller.
    pub fn set_active_workspace(&mut self, session_id: impl Into<String>, cwd: PathBuf) {
        let sid = session_id.into();
        let same_session_cwd_changed =
            self.active_right_panel_session_id == sid && self.active_right_panel_cwd != cwd;
        let changed =
            self.active_right_panel_session_id != sid || self.active_right_panel_cwd != cwd;
        if same_session_cwd_changed {
            self.session_workspace_roots.remove(&sid);
            self.session_raw_cwds.remove(&sid);
        }
        if let Some(root) = self.resolve_and_cache_root(&cwd) {
            self.session_workspace_roots.insert(sid.clone(), root);
            self.session_raw_cwds.insert(sid.clone(), cwd.clone());
        }
        self.active_right_panel_session_id = sid.clone();
        self.active_right_panel_cwd = cwd.clone();
        if changed {
            self.ticket_cache_revision = self.ticket_cache_revision.wrapping_add(1);
            if let Some(ref poller) = self.live_poller {
                poller.set_active_workspace(sid, cwd);
            }
        }
    }

    /// Updates only the right-panel scope tracking fields without forwarding a non-PTY
    /// session's path as the poller's active artifact workspace.
    pub(crate) fn set_active_panel_scope_only(
        &mut self,
        session_id: impl Into<String>,
        cwd: PathBuf,
    ) {
        let sid = session_id.into();
        let changed =
            self.active_right_panel_session_id != sid || self.active_right_panel_cwd != cwd;
        if self.active_right_panel_session_id == sid && self.active_right_panel_cwd != cwd {
            self.session_workspace_roots.remove(&sid);
            self.session_raw_cwds.remove(&sid);
        }
        self.active_right_panel_session_id = sid;
        self.active_right_panel_cwd = cwd;
        if changed {
            self.ticket_cache_revision = self.ticket_cache_revision.wrapping_add(1);
        }
        if let Some(ref poller) = self.live_poller {
            poller.clear_active_workspace();
        }
    }

    /// Resolves `raw_cwd` to its canonical workspace root strictly after passing [`TccScopeGate`].
    /// Returns `None` for placeholder/URI paths, `EPERM`, or when `raw_cwd` (or its canonicalized
    /// target / enclosing git root) is blocked by TCC. Performs zero FS syscalls on TCC-blocked paths.
    #[must_use]
    pub fn resolve_allowed_workspace_root(&self, raw_cwd: &Path) -> Option<PathBuf> {
        resolve_allowed_workspace_root_with_probe(&self.probe, &self.tcc_gate, raw_cwd)
    }

    fn evict_blocked_workspace_path(&mut self, raw_cwd: &Path) {
        let affected_sids: Vec<String> = self
            .session_raw_cwds
            .iter()
            .filter(|(_, raw)| raw.as_path() == raw_cwd)
            .map(|(sid, _)| sid.clone())
            .chain(
                self.session_workspace_roots
                    .iter()
                    .filter(|(_, root)| root.as_path() == raw_cwd)
                    .map(|(sid, _)| sid.clone()),
            )
            .collect();
        for sid in affected_sids {
            self.session_workspace_roots.remove(&sid);
        }
        self.root_resolution_cache
            .insert(raw_cwd.to_path_buf(), (self.tcc_gate_epoch, None));
        self.retain_live_roots();
        self.ticket_cache_revision = self.ticket_cache_revision.wrapping_add(1);
    }

    fn bind_resolved_session_root(
        &mut self,
        target_sid: &str,
        raw_cwd: &Path,
        root: &Path,
    ) {
        if raw_cwd == Path::new(".") {
            return;
        }
        let has_source = self
            .root_has_ticket_source
            .get(root)
            .copied()
            .unwrap_or_else(|| workspace_has_ticket_source_with_probe(&self.probe, root));
        self.root_has_ticket_source
            .insert(root.to_path_buf(), has_source);
        let mut root_changed = false;
        if self.root_resolution_cache.get(raw_cwd).is_none_or(|(ep, val)| {
            *ep != self.tcc_gate_epoch
                || val.as_ref().map(|(r, hs)| (r.as_path(), *hs)) != Some((root, has_source))
        }) {
            self.root_resolution_cache.insert(
                raw_cwd.to_path_buf(),
                (self.tcc_gate_epoch, Some((root.to_path_buf(), has_source))),
            );
            root_changed = true;
        }
        let matching_sids: Vec<String> = self
            .session_raw_cwds
            .iter()
            .filter(|(_, raw)| raw.as_path() == raw_cwd)
            .map(|(sid, _)| sid.clone())
            .collect();
        for sid in matching_sids {
            if self
                .session_workspace_roots
                .get(&sid)
                .map(PathBuf::as_path)
                != Some(root)
            {
                self.session_workspace_roots
                    .insert(sid, root.to_path_buf());
                root_changed = true;
            }
        }
        if self.session_raw_cwds.contains_key(target_sid)
            && self
                .session_workspace_roots
                .get(target_sid)
                .map(PathBuf::as_path)
                != Some(root)
        {
            self.session_workspace_roots
                .insert(target_sid.to_owned(), root.to_path_buf());
            root_changed = true;
        }
        if root_changed {
            self.ticket_cache_revision = self.ticket_cache_revision.wrapping_add(1);
        }
    }

    /// Synchronizes `session_workspace_roots` against live `sessions`, prunes unreferenced
    /// and TCC-revoked ticket roots, updates offline poller `ticket_workspaces`, and returns
    /// unique TCC-allowed canonical roots in priority order (active session first, then left-rail
    /// order, capped at [`MAX_TICKET_ROOTS`]).
    pub fn sync_session_workspace_roots(
        &mut self,
        sessions: &[TicketSessionDescriptor],
        active_sid: &str,
    ) -> Vec<PathBuf> {
        let live_ids: HashSet<&str> = sessions.iter().map(|s| s.session_id.as_str()).collect();
        self.session_workspace_roots
            .retain(|sid, _| live_ids.contains(sid.as_str()));
        self.session_raw_cwds
            .retain(|sid, _| live_ids.contains(sid.as_str()));

        for sess in sessions {
            let Some(ref raw_cwd) = sess.cwd else {
                self.session_workspace_roots.remove(&sess.session_id);
                self.session_raw_cwds.remove(&sess.session_id);
                continue;
            };
            if is_placeholder_cwd(raw_cwd) || is_workspace_uri(raw_cwd) {
                self.session_workspace_roots.remove(&sess.session_id);
                self.session_raw_cwds.remove(&sess.session_id);
                continue;
            }
            if !self.tcc_gate.check_path(raw_cwd).is_allowed() {
                self.session_workspace_roots.remove(&sess.session_id);
                self.session_raw_cwds
                    .insert(sess.session_id.clone(), raw_cwd.clone());
                continue;
            }
            let raw_unchanged = self
                .session_raw_cwds
                .get(&sess.session_id)
                .is_some_and(|prev| prev == raw_cwd);
            if raw_unchanged {
                if let Some((epoch, cached)) = self.root_resolution_cache.get(raw_cwd) {
                    if *epoch == self.tcc_gate_epoch {
                        match cached {
                            Some((cached_root, _))
                                if self.tcc_gate.check_path(cached_root).is_allowed()
                                    && self
                                        .session_workspace_roots
                                        .get(&sess.session_id)
                                        .is_some_and(|r| r == cached_root) =>
                            {
                                continue;
                            }
                            None if !self
                                .session_workspace_roots
                                .contains_key(&sess.session_id) =>
                            {
                                continue;
                            }
                            _ => {}
                        }
                    }
                }
            }
            if let Some(root) = self.resolve_and_cache_root(raw_cwd) {
                self.session_workspace_roots
                    .insert(sess.session_id.clone(), root);
                self.session_raw_cwds
                    .insert(sess.session_id.clone(), raw_cwd.clone());
            } else {
                self.session_workspace_roots.remove(&sess.session_id);
                self.session_raw_cwds
                    .insert(sess.session_id.clone(), raw_cwd.clone());
            }
        }

        self.retain_live_roots();

        let mut ordered = Vec::new();
        let mut seen = HashSet::new();
        if let Some(active_root) = self.session_workspace_roots.get(active_sid) {
            if seen.insert(active_root.clone()) {
                ordered.push(active_root.clone());
            }
        }
        for sess in sessions {
            if ordered.len() >= MAX_TICKET_ROOTS {
                break;
            }
            if let Some(root) = self.session_workspace_roots.get(&sess.session_id) {
                if seen.insert(root.clone()) {
                    ordered.push(root.clone());
                }
            }
        }
        if self.ticket_workspaces != ordered {
            self.ticket_workspaces.clone_from(&ordered);
            self.ticket_cache_revision = self.ticket_cache_revision.wrapping_add(1);
            if let Some(ref poller) = self.live_poller {
                poller.set_ticket_workspaces(ordered.clone());
            }
        }
        ordered
    }

    /// Prunes unreferenced or TCC-revoked roots from `workspace_tickets_cache` and `remote_poll`.
    pub fn retain_live_roots(&mut self) {
        let mut live_roots: HashSet<PathBuf> =
            self.session_workspace_roots.values().cloned().collect();
        if self
            .session_raw_cwds
            .values()
            .any(|p| p.as_path() == Path::new("."))
        {
            live_roots.insert(PathBuf::from("."));
        }
        let prev_len = self.workspace_tickets_cache.len();
        self.workspace_tickets_cache
            .retain(|root, _| live_roots.contains(root));
        if self.workspace_tickets_cache.len() != prev_len {
            self.ticket_cache_revision = self.ticket_cache_revision.wrapping_add(1);
        }
        self.root_has_ticket_source
            .retain(|root, _| live_roots.contains(root));
        let live_raws: HashSet<&PathBuf> = self.session_raw_cwds.values().collect();
        self.root_resolution_cache
            .retain(|raw, (epoch, _)| *epoch == self.tcc_gate_epoch && live_raws.contains(raw));
        self.remote_poll.retain_live_roots(&live_roots);
    }

    /// Inserts or replaces cached tickets for canonical workspace `root`.
    pub fn upsert_workspace_tickets(&mut self, root: PathBuf, entry: CachedWorkspaceTickets) {
        if !entry.tickets.is_empty() {
            self.root_has_ticket_source.insert(root.clone(), true);
        }
        self.workspace_tickets_cache.insert(root, entry);
        self.ticket_cache_revision = self.ticket_cache_revision.wrapping_add(1);
    }

    fn set_workspace_tickets_status(
        &mut self,
        root: PathBuf,
        failed: bool,
        refreshing: bool,
        empty_reason: Option<String>,
    ) {
        let entry = self
            .workspace_tickets_cache
            .entry(root)
            .or_insert_with(|| CachedWorkspaceTickets {
                tickets: Vec::new(),
                empty_reason: None,
                updated_unix_ms: None,
                scope_label: None,
                failed,
                refreshing,
            });
        entry.failed = failed;
        entry.refreshing = refreshing;
        entry.empty_reason = empty_reason;
        self.ticket_cache_revision = self.ticket_cache_revision.wrapping_add(1);
    }

    /// Returns a read-only reference to the root-keyed ticket cache.
    #[must_use]
    pub fn workspace_tickets_cache(&self) -> &HashMap<PathBuf, CachedWorkspaceTickets> {
        &self.workspace_tickets_cache
    }

    /// Returns the resolved canonical workspace root for `session_id`, if allowed and resolved.
    #[must_use]
    pub fn session_workspace_root(&self, session_id: &str) -> Option<&Path> {
        self.session_workspace_roots
            .get(session_id)
            .map(PathBuf::as_path)
    }

    /// Pure projection building deduplicated workspace-wide tickets across all open `sessions`.
    ///
    /// - GitHub tickets (`repo.contains('/')` or `github.com/<owner>/<repo>` URL) deduplicate by
    ///   `(GithubRepo(repo_lower), id_slug)`, merging main checkouts, subdirectories, and git
    ///   worktrees into one entry with all participating sessions in deterministic left-rail order.
    /// - Local markdown tickets deduplicate by `(LocalRoot(root), id_slug)`.
    #[must_use]
    pub fn build_aggregated_tickets(
        &self,
        sessions: &[TicketSessionDescriptor],
        active_sid: &str,
    ) -> AggregatedTicketsProjection {
        let effective_root_for = |sid: &str| -> Option<&Path> {
            self.session_workspace_roots
                .get(sid)
                .map(PathBuf::as_path)
                .or_else(|| {
                    self.session_raw_cwds
                        .get(sid)
                        .filter(|raw| {
                            raw.as_path() == Path::new(".")
                                && self.workspace_tickets_cache.contains_key(*raw)
                        })
                        .map(PathBuf::as_path)
                })
        };

        let mut sessions_by_root: HashMap<&Path, Vec<usize>> = HashMap::new();
        for (idx, sess) in sessions.iter().enumerate() {
            if let Some(root) = effective_root_for(&sess.session_id) {
                sessions_by_root.entry(root).or_default().push(idx);
            }
        }

        let mut visit_roots: Vec<&Path> = Vec::new();
        let mut seen_roots: HashSet<&Path> = HashSet::new();
        if let Some(active_root) = effective_root_for(active_sid) {
            if seen_roots.insert(active_root) {
                visit_roots.push(active_root);
            }
        }
        for sess in sessions {
            if visit_roots.len() >= MAX_TICKET_ROOTS {
                break;
            }
            if let Some(root) = effective_root_for(&sess.session_id) {
                if seen_roots.insert(root) {
                    visit_roots.push(root);
                }
            }
        }

        struct MergedTicket {
            entry: TicketEntry,
            updated_unix_ms: u64,
            session_indices: BTreeSet<usize>,
        }

        let mut dedup_index: HashMap<(TicketSourceKey, String), usize> = HashMap::new();
        let mut merged: Vec<MergedTicket> = Vec::new();
        let mut latest_updated_ms: Option<u64> = None;
        let mut repo_labels: BTreeMap<String, String> = BTreeMap::new();
        let mut cached_root_labels: BTreeMap<String, String> = BTreeMap::new();
        let mut any_failed = false;
        let mut any_non_failed_with_tickets = false;
        let mut active_root_notice: Option<String> = None;
        let mut any_failed_notice: Option<String> = None;
        let mut any_stale_notice: Option<String> = None;
        let mut any_refreshing = false;
        let mut any_cached_empty = false;
        let mut any_source_root = sessions.iter().any(|sess| {
            sess.cwd.as_deref().is_some_and(|raw| {
                !is_placeholder_cwd(raw)
                    && !is_workspace_uri(raw)
                    && !self.tcc_gate.check_path(raw).is_allowed()
            })
        });

        let active_root_path = effective_root_for(active_sid);

        for root in &visit_roots {
            let root_has_source = self.cached_root_has_ticket_source(root);
            if root_has_source {
                any_source_root = true;
            }
            let Some(cached) = self.workspace_tickets_cache.get(*root) else {
                continue;
            };
            if let Some(ts) = cached.updated_unix_ms {
                latest_updated_ms = Some(latest_updated_ms.map_or(ts, |prev| prev.max(ts)));
            }
            if cached.refreshing {
                any_refreshing = true;
                any_source_root = true;
            }
            if cached.failed {
                any_failed = true;
                if any_failed_notice.is_none() {
                    any_failed_notice.clone_from(&cached.empty_reason);
                }
            }
            if !cached.tickets.is_empty() {
                any_source_root = true;
                if !cached.failed {
                    any_non_failed_with_tickets = true;
                }
                if cached.empty_reason.is_some() {
                    if active_root_path == Some(*root) {
                        active_root_notice.clone_from(&cached.empty_reason);
                    }
                    if any_stale_notice.is_none() {
                        any_stale_notice.clone_from(&cached.empty_reason);
                    }
                }
            } else if cached.updated_unix_ms.is_some()
                && cached
                    .empty_reason
                    .as_deref()
                    .is_none_or(|msg| !is_no_ticket_source_notice(msg))
            {
                any_cached_empty = true;
            }
            if !cached.tickets.is_empty() || root_has_source {
                if let Some(ref lbl) = cached.scope_label {
                    let trimmed = lbl.trim();
                    if !trimmed.is_empty() {
                        cached_root_labels
                            .entry(trimmed.to_ascii_lowercase())
                            .or_insert_with(|| trimmed.to_owned());
                    }
                }
            }

            let root_ts = cached.updated_unix_ms.unwrap_or(0);
            let root_sessions = sessions_by_root
                .get(*root)
                .map(Vec::as_slice)
                .unwrap_or(&[]);

            for raw in &cached.tickets {
                let id_slug = normalize_ticket_id_slug(&raw.id);
                let (source_key, stable_key, repo_key, repo_short) =
                    if let Some(gh_slug) = extract_github_repo_slug(raw) {
                        let lower = gh_slug.to_ascii_lowercase();
                        let short = gh_slug
                            .rsplit('/')
                            .next()
                            .unwrap_or(gh_slug.as_str())
                            .to_owned();
                        (
                            TicketSourceKey::GithubRepo(lower.clone()),
                            format!("{lower}#{id_slug}"),
                            format!("gh:{lower}"),
                            short,
                        )
                    } else {
                        let short = if !raw.repo.trim().is_empty() {
                            raw.repo.trim().to_owned()
                        } else {
                            workspace_name_from_cwd(root)
                        };
                        (
                            TicketSourceKey::LocalRoot((*root).to_path_buf()),
                            format!("{}#{id_slug}", root.display()),
                            format!("local:{}", root.display()),
                            short,
                        )
                    };
                repo_labels.entry(repo_key).or_insert(repo_short);

                let dedup_key = (source_key, id_slug);
                if let Some(&slot) = dedup_index.get(&dedup_key) {
                    let target = &mut merged[slot];
                    for &sidx in root_sessions {
                        target.session_indices.insert(sidx);
                    }
                    if root_ts > target.updated_unix_ms {
                        target.updated_unix_ms = root_ts;
                        target.entry.title.clone_from(&raw.title);
                        target.entry.status.clone_from(&raw.status);
                        target.entry.body.clone_from(&raw.body);
                        target.entry.labels.clone_from(&raw.labels);
                        if raw.url.is_some() {
                            target.entry.url.clone_from(&raw.url);
                        }
                    }
                } else {
                    let mut entry = raw.clone();
                    entry.stable_key = stable_key;
                    entry.sessions.clear();
                    let mut session_indices = BTreeSet::new();
                    for &sidx in root_sessions {
                        session_indices.insert(sidx);
                    }
                    let slot = merged.len();
                    dedup_index.insert(dedup_key, slot);
                    merged.push(MergedTicket {
                        entry,
                        updated_unix_ms: root_ts,
                        session_indices,
                    });
                }
            }
        }

        let tickets: Vec<TicketEntry> = merged
            .into_iter()
            .map(|mut item| {
                item.entry.sessions = item
                    .session_indices
                    .into_iter()
                    .filter_map(|sidx| sessions.get(sidx))
                    .map(|sess| TicketSessionRef {
                        session_id: sess.session_id.clone(),
                        title: sess.title.clone(),
                        monogram: sess.monogram.clone(),
                        status: sess.status,
                        is_active: sess.session_id == active_sid,
                    })
                    .collect();
                item.entry
            })
            .collect();

        let scope_label = match repo_labels.len() {
            0 => match cached_root_labels.len() {
                0 => None,
                1 => cached_root_labels.into_values().next(),
                n => Some(format!("{n} repos")),
            },
            1 => repo_labels.into_values().next(),
            n => Some(format!("{n} repos")),
        };

        let active_empty_notice = active_root_path
            .and_then(|r| self.workspace_tickets_cache.get(r))
            .and_then(|c| c.empty_reason.as_deref())
            .filter(|msg| !any_source_root || !is_no_ticket_source_notice(msg))
            .map(ToOwned::to_owned);

        let empty_reason = if !tickets.is_empty() {
            if let Some(notice) = active_root_notice {
                Some(notice)
            } else if any_failed && !any_non_failed_with_tickets {
                any_failed_notice.or(any_stale_notice)
            } else if visit_roots.len() <= 1 {
                any_stale_notice
            } else {
                None
            }
        } else if any_refreshing {
            Some("Refreshing issues…".to_owned())
        } else if let Some(notice) = active_empty_notice {
            Some(notice)
        } else if any_failed {
            any_failed_notice.or_else(|| {
                Some("Refresh failed. Check gh and retry with ⌘R.".to_owned())
            })
        } else if any_cached_empty {
            Some("No open issues".to_owned())
        } else {
            visit_roots
                .iter()
                .filter_map(|r| self.workspace_tickets_cache.get(*r))
                .filter_map(|c| c.empty_reason.as_deref())
                .find(|msg| !any_source_root || !is_no_ticket_source_notice(msg))
                .map(ToOwned::to_owned)
        };

        AggregatedTicketsProjection {
            tickets,
            updated_unix_ms: latest_updated_ms,
            scope_label,
            empty_reason,
        }
    }

    /// Updates the relative or absolute artifacts directory (`mux.artifacts_dir`).
    pub fn set_artifacts_dir(&mut self, dir: impl Into<String>) {
        let raw = dir.into();
        let trimmed = raw.trim();
        let normalized = if trimmed.is_empty() {
            DEFAULT_ARTIFACTS_DIR.to_owned()
        } else {
            trimmed.to_owned()
        };
        if self.artifacts_dir != normalized {
            self.artifacts_dir = normalized.clone();
            if let Some(ref poller) = self.live_poller {
                poller.set_artifacts_dir(normalized);
            }
        }
    }

    /// Returns the configured artifacts directory name (`mux.artifacts_dir`).
    #[must_use]
    pub fn artifacts_dir(&self) -> &str {
        &self.artifacts_dir
    }

    /// Replaces tracked PTY session targets for descendant agent telemetry polling.
    pub fn set_session_targets(&mut self, targets: Vec<SessionPollTarget>) {
        self.ptyd_session_targets = targets.clone();
        if let Some(ref poller) = self.live_poller {
            poller.set_session_targets(targets);
        }
    }

    /// Configures single-owner consolidation flags (`authd` owns tickets; `ptyd` owns artifacts).
    pub fn set_single_owner_online(&mut self, auth_online: bool, ptyd_online: bool) {
        self.authd_online = auth_online;
        self.ptyd_online = ptyd_online;
        if let Some(ref poller) = self.live_poller {
            poller.set_single_owner_online(auth_online, ptyd_online);
        }
    }

    /// Pauses or resumes both synchronous [`Self::tick`] polling and any background
    /// [`LiveDataPoller`] (`#596` `0.0%` idle CPU occlusion/screensaver gate).
    pub fn set_paused(&mut self, paused: bool) {
        let was_paused = self.paused;
        self.paused = paused;
        if was_paused && !paused {
            self.force_next_tick = true;
        }
        if let Some(ref poller) = self.live_poller {
            poller.set_paused(paused);
        }
    }

    /// Returns `true` when telemetry polling is paused for window occlusion/hide/screensaver.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Overrides `$HOME` on the engine's [`TccScopeGate`] (and background poller if running).
    pub fn set_tcc_home_override(&mut self, home: Option<PathBuf>) {
        self.tcc_gate.set_home_override(home.clone());
        self.bump_tcc_gate_epoch();
        if let Some(ref poller) = self.live_poller {
            poller.set_tcc_home_override(home);
        }
    }

    /// Updates tri-state DR status on the engine's [`TccScopeGate`] and background poller.
    pub fn set_tcc_dr_state(&mut self, dr_state: TccDrState) {
        self.tcc_gate.set_dr_state(dr_state);
        self.bump_tcc_gate_epoch();
        if let Some(ref poller) = self.live_poller {
            poller.set_tcc_dr_state(dr_state);
        }
    }

    /// Clears cached permission projections prior to ingesting a fresh `state.watch` snapshot.
    pub(crate) fn clear_permissions_for_resync(&mut self) {
        self.permissions_by_service.clear();
        self.auth_permissions_local.clear();
        self.auth_permissions_local_received = false;
    }

    /// Returns a read-only view of the engine's macOS TCC scope circuit breaker.
    #[must_use]
    pub fn tcc_gate(&self) -> &TccScopeGate {
        &self.tcc_gate
    }

    /// Checks and records TCC gating for `path` without performing any filesystem syscalls.
    pub fn gate_workspace_path(&mut self, path: &Path) -> TccGateDecision {
        let decision = self.tcc_gate.gate_path(path);
        if !decision.is_allowed() {
            self.bump_tcc_gate_epoch();
        }
        decision
    }

    /// Applies an `owod` `service.health` snapshot via [`DaemonProcessSampler`] + [`HostProbePort`]
    /// at `self.clock.now_ms()` (zero wall-clock `Instant`), reconciling component versions and
    /// `installed_commits`. Returns `(daemons, speak_online)`.
    pub fn apply_service_health(
        &mut self,
        health_map: &Map<String, Value>,
        owod_online: bool,
        installed_commits: &BTreeMap<String, String>,
    ) -> (Vec<DaemonHealthRow>, bool) {
        let now_ms = self.clock.now_ms();
        let (mut daemons, speak_online) = map_service_health_to_daemons_with_sampler(
            health_map,
            owod_online,
            Some((&mut self.daemon_sampler, &self.probe, now_ms)),
        );
        reconcile_daemon_versions(&mut daemons, &self.component_health_meta, installed_commits);
        let auth_online = daemons.iter().any(|d| d.name == "owo-authd" && d.online);
        let ptyd_online = daemons.iter().any(|d| d.name == "owo-ptyd" && d.online);
        self.set_single_owner_online(auth_online, ptyd_online);
        (daemons, speak_online)
    }

    /// Ingests raw rows from `auth:permissions.local` (`is_full_snapshot = true`) or a partial
    /// `auth.perm_audit` reply (`is_full_snapshot = false`) without running TCC reconciliation
    /// yet. Callers (such as `MuxRuntime`) then run [`Self::reconcile_tcc_permissions_and_pauses`]
    /// **once** so `newly_unlocked_folders` transitions (`#597`) are never swallowed.
    pub(crate) fn ingest_permissions_projection(
        &mut self,
        payload: &Map<String, Value>,
        is_full_snapshot: bool,
    ) {
        let parsed = parse_auth_permissions_local(payload);
        if is_full_snapshot {
            self.auth_permissions_local = parsed;
        } else {
            for row in parsed {
                if let Some(existing) = self
                    .auth_permissions_local
                    .iter_mut()
                    .find(|r| r.bundle_id == row.bundle_id && r.id == row.id)
                {
                    *existing = row;
                } else {
                    self.auth_permissions_local.push(row);
                }
            }
        }
        self.auth_permissions_local_received = true;
        self.remote_tcc_paused_scopes.clear();
    }

    /// Ingests an `auth:permissions.local` full snapshot (`is_full_snapshot = true`) or a partial
    /// `auth.perm_audit` reply (`is_full_snapshot = false`, preserving unrelated bundle rows per
    /// `#597`), reconciles [`TccScopeGate`] once against the active workspace, queues an immediate
    /// tick on any `Paused -> Allowed` unlock, and returns the merged [`PermissionHealthRow`] list.
    pub fn apply_permissions_projection(
        &mut self,
        payload: &Map<String, Value>,
        is_full_snapshot: bool,
    ) -> Vec<PermissionHealthRow> {
        self.ingest_permissions_projection(payload, is_full_snapshot);
        let active_cwd = (!self.active_right_panel_cwd.as_os_str().is_empty())
            .then_some(self.active_right_panel_cwd.clone());
        let (merged, newly_unlocked) =
            self.reconcile_tcc_permissions_and_pauses(active_cwd.as_deref());
        if !newly_unlocked.is_empty() {
            self.force_next_tick = true;
        }
        merged
    }

    /// Reconciles `TccScopeGate`, `local_tcc_paused_scopes`, and `remote_tcc_paused_scopes` against
    /// `auth_permissions_local` + `permissions_by_service` (`#597`). Returns `(merged_rows,
    /// newly_unlocked_folders)`.
    #[must_use = "caller must propagate newly_unlocked_folders to trigger immediate workspace refresh (#597)"]
    pub(crate) fn reconcile_tcc_permissions_and_pauses(
        &mut self,
        active_tickets_cwd: Option<&Path>,
    ) -> (Vec<PermissionHealthRow>, BTreeSet<TccProtectedFolder>) {
        let mut tracked_folders: BTreeSet<TccProtectedFolder> =
            self.local_tcc_paused_scopes.keys().copied().collect();
        if let Some(eff_cwd) = active_tickets_cwd {
            let active_folder = self.tcc_gate.classify_path(eff_cwd);
            if active_folder.is_protected() {
                tracked_folders.insert(active_folder);
            }
        }
        let locally_paused_before: BTreeSet<TccProtectedFolder> = tracked_folders
            .iter()
            .copied()
            .filter(|&folder| !self.tcc_gate.check_folder(folder).is_allowed())
            .collect();

        let service_rows: Vec<PermissionHealthRow> = self
            .permissions_by_service
            .values()
            .flat_map(|rows| rows.iter().cloned())
            .collect();
        let gate_before = (
            self.tcc_gate.dr_state(),
            [
                self.tcc_gate.check_folder(TccProtectedFolder::Desktop),
                self.tcc_gate.check_folder(TccProtectedFolder::Documents),
                self.tcc_gate.check_folder(TccProtectedFolder::Downloads),
            ],
        );
        let mut perms = merge_permission_health_rows(&self.auth_permissions_local, &service_rows);
        sync_tcc_gate_from_permissions(&mut self.tcc_gate, &perms);
        let gate_after = (
            self.tcc_gate.dr_state(),
            [
                self.tcc_gate.check_folder(TccProtectedFolder::Desktop),
                self.tcc_gate.check_folder(TccProtectedFolder::Documents),
                self.tcc_gate.check_folder(TccProtectedFolder::Downloads),
            ],
        );
        if gate_after != gate_before {
            self.bump_tcc_gate_epoch();
        }
        if let Some(ref poller) = self.live_poller {
            poller.sync_tcc_from_permissions(&perms);
        }

        let mut newly_unlocked_folders = BTreeSet::new();
        let mut next_paused = BTreeMap::new();
        for &folder in &tracked_folders {
            match self.tcc_gate.check_folder(folder) {
                TccGateDecision::Paused { reason, .. } => {
                    if self.local_tcc_paused_scopes.contains_key(&folder) {
                        next_paused.insert(folder, reason);
                    }
                }
                TccGateDecision::Allowed => {
                    if locally_paused_before.contains(&folder) {
                        newly_unlocked_folders.insert(folder);
                    } else if let Some(&remote_reason) = self.remote_tcc_paused_scopes.get(&folder)
                    {
                        next_paused.insert(folder, remote_reason);
                    }
                }
            }
        }
        self.local_tcc_paused_scopes = next_paused;
        for (&folder, &reason) in &self.local_tcc_paused_scopes {
            let Some(slug) = folder.permission_slug() else {
                continue;
            };
            if let Some(existing) = perms
                .iter_mut()
                .find(|r| r.bundle_id == "dev.owo.mux" && r.id == slug)
            {
                if existing.status != "granted"
                    || matches!(
                        reason,
                        TccGateBlockReason::DrUnaudited
                            | TccGateBlockReason::DrUnstable
                            | TccGateBlockReason::EpermLatched
                    )
                {
                    existing.latched = true;
                    if existing.status == "unknown" || existing.status == "granted" {
                        existing.status = "paused".to_owned();
                    }
                }
            } else {
                let label = folder
                    .display_name()
                    .map_or_else(|| slug.to_owned(), |n| format!("{n} Folder"));
                perms.push(PermissionHealthRow {
                    service_id: "mux".to_owned(),
                    bundle_id: "dev.owo.mux".to_owned(),
                    app_name: "OwO Mux".to_owned(),
                    id: slug.to_owned(),
                    label,
                    required: true,
                    status: "paused".to_owned(),
                    requires_restart: false,
                    dr_stable: self.tcc_gate.dr_state().as_option_bool(),
                    dr_fingerprint: None,
                    settings_url: Some(
                        "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders"
                            .to_owned(),
                    ),
                    is_bare_daemon: false,
                    latched: true,
                    from_service_permissions: false,
                    from_auth_registry: false,
                });
            }
        }
        self.unstable_mux_or_daemon_bundles = perms
            .iter()
            .filter(|row| {
                row.has_unstable_dr() && (row.bundle_id == "dev.owo.mux" || row.is_bare_daemon)
            })
            .map(|row| row.app_name.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        (perms, newly_unlocked_folders)
    }

    /// Explicitly unlocks a paused TCC folder scope (only when `dr_stable == true`),
    /// clearing remote poll TCC pause deduplication, propagating the reset to any running
    /// background poller, and queuing an immediate refresh.
    pub fn unlock_tcc_scope(&mut self, folder: TccProtectedFolder) -> bool {
        let unlocked = self.tcc_gate.unlock_scope(folder);
        if unlocked {
            self.local_tcc_paused_scopes.remove(&folder);
            self.remote_tcc_paused_scopes.remove(&folder);
            self.remote_poll.clear_tcc_pause();
            self.bump_tcc_gate_epoch();
            self.force_next_tick = true;
            if let Some(ref poller) = self.live_poller {
                let _ = poller.unlock_tcc_scope(folder);
            }
        }
        unlocked
    }

    /// Requests an immediate refresh on the next [`Self::tick`] and wakes any background poller.
    pub fn trigger_refresh(&mut self) {
        self.invalidate_root_resolution_cache();
        self.force_next_tick = true;
        if let Some(ref poller) = self.live_poller {
            poller.trigger_refresh();
        }
    }

    /// Runs one deterministic, synchronous `Clock`-driven poll tick against [`Self::probe`].
    ///
    /// Returns the number of newly enqueued [`LiveDataUpdate`] items (0 while paused). Updates
    /// per-session ticket/artifact caches and TCC pause state in place and buffers each update
    /// for [`Self::drain_updates`].
    pub fn tick(&mut self) -> usize {
        if self.paused {
            return 0;
        }
        let now_ms = self.clock.now_ms();
        let force = std::mem::take(&mut self.force_next_tick);
        let active_ws = if !self.active_right_panel_session_id.is_empty()
            && !self.active_right_panel_cwd.as_os_str().is_empty()
        {
            Some((
                self.active_right_panel_session_id.as_str(),
                self.active_right_panel_cwd.as_path(),
            ))
        } else {
            None
        };
        let inputs = LivePollInputs {
            session_targets: &self.ptyd_session_targets,
            active_workspace: active_ws,
            ticket_workspaces: &self.ticket_workspaces,
            artifacts_dir: &self.artifacts_dir,
            auth_owner_online: self.authd_online,
            ptyd_owner_online: self.ptyd_online,
        };
        let updates =
            self.sync_schedule
                .tick(&self.probe, now_ms, force, &inputs, &mut self.tcc_gate);
        let count = updates.len();
        for update in updates {
            self.ingest_update_into_caches(&update);
            self.pending_updates.push_back(update);
        }
        count
    }

    fn ingest_update_into_caches(&mut self, update: &LiveDataUpdate) {
        match update {
            LiveDataUpdate::SessionArtifacts {
                session_id, files, ..
            } => {
                self.session_artifacts_cache
                    .entry(session_id.clone())
                    .or_default()
                    .workspace_files = files.clone();
            }
            LiveDataUpdate::SessionGithubIssues {
                session_id,
                cwd,
                refresh,
                updated_unix_ms,
            } => {
                let empty_reason = if refresh.tickets.is_empty() {
                    Some(refresh.empty_message.clone())
                } else {
                    None
                };
                let Some(root) = self
                    .resolve_and_cache_root(cwd)
                    .or_else(|| (cwd.as_path() == Path::new(".")).then(|| cwd.clone()))
                else {
                    return;
                };
                self.session_workspace_roots
                    .insert(session_id.clone(), root.clone());
                self.session_raw_cwds
                    .insert(session_id.clone(), cwd.clone());
                self.upsert_workspace_tickets(
                    root,
                    CachedWorkspaceTickets {
                        tickets: refresh.tickets.clone(),
                        empty_reason,
                        updated_unix_ms: Some(*updated_unix_ms),
                        scope_label: None,
                        failed: false,
                        refreshing: false,
                    },
                );
            }
            LiveDataUpdate::GithubIssues {
                cwd,
                refresh,
                updated_unix_ms,
            } => {
                let empty_reason = if refresh.tickets.is_empty() {
                    Some(refresh.empty_message.clone())
                } else {
                    None
                };
                let Some(root) = self
                    .resolve_and_cache_root(cwd)
                    .or_else(|| (cwd.as_path() == Path::new(".")).then(|| cwd.clone()))
                else {
                    return;
                };
                self.upsert_workspace_tickets(
                    root,
                    CachedWorkspaceTickets {
                        tickets: refresh.tickets.clone(),
                        empty_reason,
                        updated_unix_ms: Some(*updated_unix_ms),
                        scope_label: None,
                        failed: false,
                        refreshing: false,
                    },
                );
            }
            LiveDataUpdate::TccScopePaused { folder, reason, .. } if folder.is_protected() => {
                self.local_tcc_paused_scopes.insert(*folder, *reason);
                self.bump_tcc_gate_epoch();
            }
            _ => {}
        }
    }

    /// Drains all buffered updates from both synchronous [`Self::tick`] calls and any running
    /// background [`LiveDataPoller`].
    #[must_use]
    pub fn drain_updates(&mut self) -> Vec<LiveDataUpdate> {
        let mut out: Vec<LiveDataUpdate> = self.pending_updates.drain(..).collect();
        if let Some(ref poller) = self.live_poller {
            out.extend(poller.drain_updates());
        }
        out
    }

    /// Samples local host CPU, RAM, and volume metrics once through [`Self::probe`], sharing
    /// `sync_schedule`'s CPU tick baseline so synchronous ticks and ad-hoc samples never drift.
    pub fn sample_local_metrics(&mut self) -> SystemMetricsSnapshot {
        self.sync_schedule.sample_metrics_now(&self.probe)
    }

    fn is_valid_workspace_cwd(&self, cwd: &Path) -> bool {
        if is_placeholder_cwd(cwd) || is_workspace_uri(cwd) {
            return false;
        }
        if !self.tcc_gate.check_path(cwd).is_allowed() {
            return true;
        }
        if let Some((epoch, cached)) = self.root_resolution_cache.get(cwd) {
            if *epoch == self.tcc_gate_epoch {
                return cached
                    .as_ref()
                    .is_some_and(|(root, has_source)| *has_source || self.cached_root_has_ticket_source(root));
            }
        }
        let Some(root) = self.resolve_allowed_workspace_root(cwd) else {
            return false;
        };
        self.root_has_ticket_source
            .get(&root)
            .copied()
            .unwrap_or_else(|| self.workspace_has_ticket_source(&root))
    }

    fn is_valid_workspace_cwd_mut(&mut self, cwd: &Path) -> bool {
        if is_placeholder_cwd(cwd) || is_workspace_uri(cwd) {
            return false;
        }
        if !self.tcc_gate.check_path(cwd).is_allowed() {
            return true;
        }
        let Some(root) = self.resolve_and_cache_root(cwd) else {
            return false;
        };
        self.cached_root_has_ticket_source(&root)
    }

    /// Zero-allocation active-session workspace CWD check for 120 Hz steady-state scope ticks.
    #[must_use]
    pub(crate) fn effective_tickets_cwd_for_session<'a>(
        &self,
        accepts_pty_input: bool,
        cwd: Option<&'a Path>,
    ) -> Option<&'a Path> {
        let cwd = cwd?;
        if !accepts_pty_input {
            return self.is_valid_workspace_cwd(cwd).then_some(cwd);
        }
        (!is_placeholder_cwd(cwd) && !is_workspace_uri(cwd)).then_some(cwd)
    }

    /// Cache-populating zero-allocation active-session workspace CWD check used on the 120 Hz
    /// `sync_active_session_scope` fast path so non-PTY sessions with plain CWDs hit
    /// `root_resolution_cache` with zero FS probes after a single cache fill.
    #[must_use]
    pub(crate) fn effective_tickets_cwd_for_session_cached<'a>(
        &mut self,
        accepts_pty_input: bool,
        cwd: Option<&'a Path>,
    ) -> Option<&'a Path> {
        let cwd = cwd?;
        if !accepts_pty_input {
            return self.is_valid_workspace_cwd_mut(cwd).then_some(cwd);
        }
        (!is_placeholder_cwd(cwd) && !is_workspace_uri(cwd)).then_some(cwd)
    }

    /// Resolves the active session's own workspace directory, returning `None` for non-PTY
    /// surfaces (`ExternalApp`, `Print`, `RegisteredSurface`) that do not own a valid repo CWD.
    #[must_use]
    pub fn effective_tickets_cwd(
        &self,
        sessions: &[TicketSessionDescriptor],
        active_sid: &str,
    ) -> Option<PathBuf> {
        let active = sessions.iter().find(|s| s.session_id == active_sid)?;
        self.effective_tickets_cwd_for_session(active.accepts_pty_input, active.cwd.as_deref())
            .map(Path::to_path_buf)
    }

    fn first_paused_open_session(
        &self,
        sessions: &[TicketSessionDescriptor],
        active_sid: &str,
    ) -> Option<(String, PathBuf, TccProtectedFolder, TccGateBlockReason)> {
        let check_one = |sess: &TicketSessionDescriptor| {
            let raw = sess.cwd.as_deref()?;
            if is_placeholder_cwd(raw) || is_workspace_uri(raw) {
                return None;
            }
            let (folder, reason) = self.effective_tcc_pause_for_path(raw)?;
            Some((sess.session_id.clone(), raw.to_path_buf(), folder, reason))
        };
        if let Some(active) = sessions.iter().find(|s| s.session_id == active_sid) {
            if let Some(found) = check_one(active) {
                return Some(found);
            }
        }
        sessions.iter().find_map(check_one)
    }

    fn any_open_session_has_ticket_source(
        &self,
        sessions: &[TicketSessionDescriptor],
        allowed_roots: &[PathBuf],
    ) -> bool {
        if self
            .workspace_tickets_cache
            .values()
            .any(|c| !c.tickets.is_empty() || c.refreshing)
        {
            return true;
        }
        if allowed_roots
            .iter()
            .any(|root| self.cached_root_has_ticket_source(root))
        {
            return true;
        }
        sessions.iter().any(|sess| {
            sess.cwd.as_deref().is_some_and(|raw| {
                !is_placeholder_cwd(raw)
                    && !is_workspace_uri(raw)
                    && !self.tcc_gate.check_path(raw).is_allowed()
            })
        })
    }

    fn derive_session_scope_label(
        &self,
        sessions: &[TicketSessionDescriptor],
        session_id: &str,
        cwd: &Path,
    ) -> Option<String> {
        let session_name = sessions
            .iter()
            .find(|s| s.session_id == session_id)
            .map(|s| s.name.trim())
            .filter(|s| !s.is_empty());
        if let Some(name) = session_name {
            return Some(name.to_owned());
        }
        if cwd != Path::new(".") {
            if let Some(root) = self.session_workspace_root(session_id) {
                return Some(workspace_name_from_cwd(root));
            }
            if let Some((epoch, cached)) = self.root_resolution_cache.get(cwd) {
                if *epoch == self.tcc_gate_epoch {
                    return Some(
                        cached
                            .as_ref()
                            .map_or_else(|| workspace_name_from_cwd(cwd), |(r, _)| workspace_name_from_cwd(r)),
                    );
                }
            }
            if let Some(root) = self.resolve_allowed_workspace_root(cwd) {
                return Some(workspace_name_from_cwd(&root));
            }
            return Some(workspace_name_from_cwd(cwd));
        }
        None
    }

    fn scope_label_for_tickets(
        &self,
        sessions: &[TicketSessionDescriptor],
        session_id: &str,
        cwd: &Path,
        tickets: &[TicketEntry],
    ) -> Option<String> {
        if let Some(repo) = tickets
            .iter()
            .map(|t| t.repo.trim())
            .find(|r| !r.is_empty())
        {
            let short = repo.rsplit('/').next().unwrap_or(repo).trim();
            if !short.is_empty() {
                return Some(short.to_owned());
            }
        }
        self.derive_session_scope_label(sessions, session_id, cwd)
    }

    fn make_tcc_card(
        &self,
        folder: TccProtectedFolder,
        reason: TccGateBlockReason,
    ) -> RightPanelTccCard {
        let unstable_bundles = if reason == TccGateBlockReason::DrUnstable {
            self.unstable_mux_or_daemon_bundles.clone()
        } else {
            Vec::new()
        };
        RightPanelTccCard {
            folder,
            reason,
            unstable_bundles,
        }
    }

    fn compute_projection_fingerprint<'a>(
        &self,
        active_sid: &str,
        title_revision: u64,
        sessions: impl IntoIterator<Item = (&'a str, SessionStatus, Option<&'a Path>)>,
    ) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325_u64;
        let mix_u64 = |state: &mut u64, v: u64| {
            *state ^= v;
            *state = state.wrapping_mul(0x0000_0100_0000_01b3);
        };
        let mix_bytes = |state: &mut u64, bs: &[u8]| {
            mix_u64(state, bs.len() as u64);
            for &b in bs {
                mix_u64(state, u64::from(b));
            }
        };
        mix_u64(&mut h, self.ticket_cache_revision);
        mix_bytes(&mut h, active_sid.as_bytes());
        mix_u64(&mut h, title_revision);
        let mut count = 0_u64;
        for (sid, status, cwd) in sessions {
            count = count.saturating_add(1);
            mix_bytes(&mut h, sid.as_bytes());
            mix_u64(&mut h, status as u64);
            if let Some(p) = cwd {
                mix_u64(&mut h, 1);
                mix_bytes(&mut h, p.as_os_str().as_encoded_bytes());
            } else {
                mix_u64(&mut h, 0);
            }
        }
        mix_u64(&mut h, count);
        h
    }

    /// Returns `true` when the workspace projection inputs differ from the last projected snapshot.
    #[must_use]
    pub(crate) fn is_projection_dirty<'a>(
        &self,
        active_sid: &str,
        title_revision: u64,
        sessions: impl IntoIterator<Item = (&'a str, SessionStatus, Option<&'a Path>)>,
    ) -> bool {
        self.compute_projection_fingerprint(active_sid, title_revision, sessions)
            != self.last_projection_fp
    }

    /// Single live production projection interface building a unified [`WorkspacePanelProjection`]
    /// combining cross-session tickets, strictly per-active-session artifacts, and active vs.
    /// sibling TCC-card reconciliation.
    ///
    /// Apply the returned projection atomically via `RightPanelState::apply_workspace_projection`.
    #[must_use]
    pub fn project_panel(&mut self, req: PanelProjectionRequest<'_>) -> WorkspacePanelProjection {
        let ctx = req.ctx;
        let allowed_roots = self.sync_session_workspace_roots(ctx.sessions, ctx.active_session_id);
        let active_cwd = self.effective_tickets_cwd(ctx.sessions, ctx.active_session_id);

        let proj = self.build_aggregated_tickets(ctx.sessions, ctx.active_session_id);
        let has_any_source = !proj.tickets.is_empty()
            || self.any_open_session_has_ticket_source(ctx.sessions, &allowed_roots);
        let active_accepts_pty = ctx
            .sessions
            .iter()
            .find(|s| s.session_id == ctx.active_session_id)
            .is_none_or(|s| s.accepts_pty_input);
        let active_is_non_pty_no_repo = !active_accepts_pty && active_cwd.is_none();

        if req.reset_artifact_preview {
            if let Some(cache) = self.session_artifacts_cache.get_mut(ctx.active_session_id) {
                cache.list_error = None;
            }
        }
        let artifacts = self.merged_artifacts_for_session(ctx.active_session_id);
        let cached_artifact_error = self
            .session_artifacts_cache
            .get(ctx.active_session_id)
            .and_then(|c| c.list_error.clone());

        let active_pause = active_cwd
            .as_deref()
            .and_then(|cwd| self.effective_tcc_pause_for_path(cwd));
        let sibling_pause = if active_pause.is_none() && proj.tickets.is_empty() {
            self.first_paused_open_session(ctx.sessions, ctx.active_session_id)
                .map(|(_, _, folder, reason)| (folder, reason))
        } else {
            None
        };

        let active_card = active_pause.map(|(f, r)| self.make_tcc_card(f, r));
        let sibling_tickets_tcc_card = sibling_pause.map(|(f, r)| self.make_tcc_card(f, r));
        let active_tcc_card = if req.reconcile_active_tcc || active_card.is_some() {
            ActiveTccCardUpdate::Replace(active_card)
        } else {
            ActiveTccCardUpdate::PreserveExisting
        };

        let unlock_refresh_target = req.newly_unlocked_folders.and_then(|unlocked| {
            if unlocked.is_empty() {
                return None;
            }
            if let Some(cwd) = active_cwd.as_deref().filter(|c| {
                let f = self.tcc_gate.classify_path(c);
                f.is_protected() && unlocked.contains(&f)
            }) {
                return Some((
                    ctx.active_session_id.to_owned(),
                    cwd.to_string_lossy().into_owned(),
                ));
            }
            ctx.sessions.iter().find_map(|s| {
                let c = s.cwd.as_deref()?;
                let f = self.tcc_gate.classify_path(c);
                (f.is_protected() && unlocked.contains(&f))
                    .then(|| (s.session_id.clone(), c.to_string_lossy().into_owned()))
            })
        });
        let any_unlocked = unlock_refresh_target.is_some();

        let effective_tickets_pause = active_pause.or(sibling_pause);
        let tickets_empty_reason = if !proj.tickets.is_empty() {
            proj.empty_reason
        } else if let Some((folder, reason)) = effective_tickets_pause {
            Some(format_tcc_paused_status(folder, reason))
        } else if any_unlocked {
            Some("Refreshing issues…".to_owned())
        } else if ctx.sessions.is_empty() {
            Some("No open issues".to_owned())
        } else if let Some(reason) = proj.empty_reason {
            if !has_any_source && active_is_non_pty_no_repo {
                Some(EXTERNAL_APP_NO_REPO_TICKETS_MSG.to_owned())
            } else {
                Some(reason)
            }
        } else if !has_any_source && active_is_non_pty_no_repo {
            Some(EXTERNAL_APP_NO_REPO_TICKETS_MSG.to_owned())
        } else if req.force_fallback_empty || ctx.was_showing_tcc_card {
            Some(if self.has_live_poller() && has_any_source {
                "Refreshing issues…".to_owned()
            } else {
                "No open issues".to_owned()
            })
        } else {
            ctx.prev_tickets_empty_reason.map(str::to_owned)
        };

        let artifact_list_error = if let Some((folder, reason)) = active_pause {
            if artifacts.is_empty() {
                Some(format_tcc_paused_status(folder, reason))
            } else {
                cached_artifact_error
            }
        } else {
            cached_artifact_error
        };

        let scope_label = proj.scope_label.or_else(|| {
            active_cwd
                .as_deref()
                .and_then(|cwd| self.derive_session_scope_label(ctx.sessions, ctx.active_session_id, cwd))
        });

        self.last_projection_fp = self.compute_projection_fingerprint(
            ctx.active_session_id,
            ctx.title_revision,
            ctx.sessions
                .iter()
                .map(|s| (s.session_id.as_str(), s.status, s.cwd.as_deref())),
        );

        WorkspacePanelProjection {
            tickets: proj.tickets,
            tickets_empty_reason,
            tickets_updated_unix_ms: proj.updated_unix_ms,
            scope_label,
            artifacts,
            reset_artifact_preview: req.reset_artifact_preview,
            artifact_list_error,
            active_tcc_card,
            sibling_tickets_tcc_card,
            unlock_refresh_target,
        }
    }

    /// Ingests a root-scoped ticket refresh (from local offline polling or `owo-authd`), handling
    /// EPERM eviction/rebind, root cache upsert, buddy change detection, and unified panel projection.
    #[must_use]
    pub fn ingest_root_tickets(
        &mut self,
        input: RootTicketsIngestInput<'_>,
    ) -> (WorkspacePanelProjection, Option<TicketChangeNotification>) {
        self.ingest_root_tickets_inner(input, false)
    }

    fn ingest_root_tickets_inner(
        &mut self,
        input: RootTicketsIngestInput<'_>,
        reconcile_active_tcc: bool,
    ) -> (WorkspacePanelProjection, Option<TicketChangeNotification>) {
        let ctx = input.ctx;
        let _ = self.sync_session_workspace_roots(ctx.sessions, ctx.active_session_id);
        let Some(root) = self
            .resolve_allowed_workspace_root(input.cwd)
            .or_else(|| (input.cwd == Path::new(".")).then(|| input.cwd.to_path_buf()))
        else {
            self.evict_blocked_workspace_path(input.cwd);
            let proj = self.project_panel(PanelProjectionRequest::steady(ctx, reconcile_active_tcc));
            return (proj, None);
        };
        self.bind_resolved_session_root(input.target_sid, input.cwd, &root);
        let prev_tickets = self
            .workspace_tickets_cache
            .get(&root)
            .map(|c| c.tickets.clone());
        let scope_label = self.scope_label_for_tickets(
            ctx.sessions,
            input.target_sid,
            &root,
            &input.refresh.tickets,
        );
        let cached = CachedWorkspaceTickets {
            tickets: input.refresh.tickets,
            empty_reason: (!input.refresh.empty_message.is_empty())
                .then_some(input.refresh.empty_message),
            updated_unix_ms: Some(input.updated_unix_ms),
            scope_label,
            failed: input.failed,
            refreshing: input.refreshing,
        };
        let next_tickets = cached.tickets.clone();
        self.upsert_workspace_tickets(root, cached);

        let notification = prev_tickets.and_then(|prev| {
            let newly_done = next_tickets.iter().find(|next| {
                matches!(next.status.as_str(), "done" | "closed")
                    && prev
                        .iter()
                        .find(|p| p.id == next.id)
                        .is_some_and(|p| !matches!(p.status.as_str(), "done" | "closed"))
            });
            if let Some(done_ticket) = newly_done {
                Some(TicketChangeNotification {
                    completed: true,
                    title: done_ticket.title.clone(),
                })
            } else if prev != next_tickets {
                Some(TicketChangeNotification {
                    completed: false,
                    title: next_tickets
                        .first()
                        .map_or_else(|| "tickets updated".to_owned(), |t| t.title.clone()),
                })
            } else {
                None
            }
        });

        let proj = self.project_panel(PanelProjectionRequest::steady(ctx, reconcile_active_tcc));
        (proj, notification)
    }

    /// Ingests an `auth.workspace_status` / `auth.workspace_refresh` payload (or `None` on RPC
    /// unavailability) into the root-keyed ticket cache, CLI auth providers, quotas, and remote
    /// TCC pause state, returning a unified [`WorkspacePanelProjection`].
    #[must_use]
    pub fn ingest_workspace_status(
        &mut self,
        input: WorkspaceStatusIngestInput<'_>,
    ) -> WorkspaceStatusIngestOutcome {
        let mut outcome = WorkspaceStatusIngestOutcome::default();
        let ctx = input.ctx;
        let _ = self.sync_session_workspace_roots(ctx.sessions, ctx.active_session_id);
        let reply_path = input.cwd;
        let resolved_reply_root = self.resolve_allowed_workspace_root(reply_path);

        let belongs_to_live_session = ctx.sessions.iter().any(|sess| {
            if sess
                .cwd
                .as_deref()
                .is_some_and(|raw| lexical_paths_equal(raw, reply_path))
            {
                return true;
            }
            if let Some(ref reply_root) = resolved_reply_root {
                if self
                    .session_workspace_root(&sess.session_id)
                    .is_some_and(|live_root| live_root == reply_root.as_path())
                {
                    return true;
                }
            }
            false
        });
        if !belongs_to_live_session {
            return outcome;
        }
        outcome.accepted = true;

        let Some(data) = input.result else {
            let Some(cache_root) = resolved_reply_root
                .or_else(|| (reply_path == Path::new(".")).then(|| reply_path.to_path_buf()))
            else {
                return outcome;
            };
            self.set_workspace_tickets_status(
                cache_root,
                true,
                false,
                Some("OwO Auth unavailable. Retry with ⌘R.".to_owned()),
            );
            outcome.projection = Some(self.project_panel(PanelProjectionRequest::steady(ctx, false)));
            return outcome;
        };

        let now_unix_ms = self.probe.unix_now_ms();
        self.cli_auth_providers = map_auth_list_to_providers(data, now_unix_ms);
        outcome.auth_providers_updated = true;

        if let Some(items) = data.get("quotas").and_then(Value::as_array) {
            for value in items {
                match serde_json::from_value::<ProviderQuotaReading>(value.clone()) {
                    Ok(reading) => outcome.quotas.push(reading),
                    Err(err) => eprintln!("Invalid owner quota: {err}"),
                }
            }
        }

        if data.get("tcc_paused") == Some(&Value::Bool(true)) {
            let (_, _, tcc_changed) = self.record_tcc_paused_reply(reply_path, data);
            outcome.tcc_state_changed = tcc_changed;
            outcome.projection =
                Some(self.project_panel(PanelProjectionRequest::steady(ctx, tcc_changed)));
            return outcome;
        }

        let cleared_remote_tcc = self.clear_remote_tcc_pause_for_path(reply_path);
        outcome.tcc_state_changed = cleared_remote_tcc;

        let Some(cache_root) = resolved_reply_root
            .or_else(|| (reply_path == Path::new(".")).then(|| reply_path.to_path_buf()))
        else {
            self.evict_blocked_workspace_path(reply_path);
            outcome.projection =
                Some(self.project_panel(PanelProjectionRequest::steady(ctx, cleared_remote_tcc)));
            return outcome;
        };

        self.bind_resolved_session_root(input.sid, reply_path, &cache_root);
        let missing_ticket_source = !self
            .root_has_ticket_source
            .get(&cache_root)
            .copied()
            .unwrap_or_else(|| self.workspace_has_ticket_source(&cache_root));
        let failed = data.get("failed") == Some(&Value::Bool(true));
        let refreshing = data.get("refreshing") == Some(&Value::Bool(true));
        let Some(updated) = data.get("updated_unix_ms").and_then(Value::as_u64) else {
            let message = if refreshing {
                "Refreshing issues…"
            } else if failed {
                "Refresh failed. Check gh and retry with ⌘R."
            } else if missing_ticket_source {
                NON_GIT_NO_TICKETS_MSG
            } else {
                "Press ⌘R to refresh issues."
            };
            self.set_workspace_tickets_status(
                cache_root,
                failed,
                refreshing,
                Some(message.to_owned()),
            );
            outcome.projection =
                Some(self.project_panel(PanelProjectionRequest::steady(ctx, cleared_remote_tcc)));
            return outcome;
        };

        if let Some(rows) = data.get("tickets") {
            match parse_gh_issues_json(&rows.to_string(), None) {
                Ok(tickets) => {
                    let empty_message = if failed {
                        "Refresh failed. Showing cached issues."
                    } else if tickets.is_empty() && missing_ticket_source {
                        NON_GIT_NO_TICKETS_MSG
                    } else if data.get("stale") == Some(&Value::Bool(true)) {
                        "Cached issues. Refresh with ⌘R."
                    } else if tickets.is_empty() {
                        "No open issues"
                    } else {
                        ""
                    };
                    let (proj, note) = self.ingest_root_tickets_inner(
                        RootTicketsIngestInput {
                            target_sid: input.sid,
                            cwd: &cache_root,
                            refresh: IssuesRefresh {
                                tickets,
                                empty_message: empty_message.to_owned(),
                            },
                            updated_unix_ms: updated,
                            failed,
                            refreshing,
                            ctx,
                        },
                        cleared_remote_tcc,
                    );
                    outcome.projection = Some(proj);
                    outcome.ticket_notification = note;
                }
                Err(err) => {
                    eprintln!("Invalid ticket snapshot: {err}");
                    if cleared_remote_tcc {
                        outcome.projection =
                            Some(self.project_panel(PanelProjectionRequest::steady(ctx, true)));
                    }
                }
            }
        } else if cleared_remote_tcc {
            outcome.projection = Some(self.project_panel(PanelProjectionRequest::steady(ctx, true)));
        }

        outcome
    }

    /// Plans the urgent `(session_id, cwd)` target for an explicit `⌘R` refresh after invalidating
    /// root-resolution caches. Returns `None` when no open session has a TCC-paused folder, active
    /// repo CWD, or cached ticket source.
    #[must_use]
    pub(crate) fn plan_explicit_refresh(
        &mut self,
        sessions: &[TicketSessionDescriptor],
        active_sid: &str,
    ) -> Option<(String, String)> {
        self.invalidate_root_resolution_cache();
        let allowed_roots = self.sync_session_workspace_roots(sessions, active_sid);
        if let Some((paused_sid, paused_cwd, _, _)) =
            self.first_paused_open_session(sessions, active_sid)
        {
            return Some((paused_sid, paused_cwd.to_string_lossy().into_owned()));
        }
        if let Some(eff_cwd) = self.effective_tickets_cwd(sessions, active_sid) {
            return Some((active_sid.to_owned(), eff_cwd.to_string_lossy().into_owned()));
        }
        allowed_roots
            .iter()
            .find(|r| self.cached_root_has_ticket_source(r))
            .map(|first_root| {
                let rep_sid = sessions
                    .iter()
                    .find(|s| {
                        self.session_workspace_root(&s.session_id)
                            .is_some_and(|r| r == first_root.as_path())
                    })
                    .map_or_else(|| active_sid.to_owned(), |s| s.session_id.clone());
                (rep_sid, first_root.to_string_lossy().into_owned())
            })
    }

    fn eligible_ticket_poll_roots_for(
        &mut self,
        sessions: &[TicketSessionDescriptor],
        active_sid: &str,
    ) -> Vec<(String, PathBuf)> {
        let allowed_roots = self.sync_session_workspace_roots(sessions, active_sid);
        let mut out = Vec::with_capacity(allowed_roots.len());
        for root in allowed_roots.into_iter().take(MAX_TICKET_ROOTS) {
            let rep_sid = if self
                .session_workspace_root(active_sid)
                .is_some_and(|r| r == root.as_path())
            {
                active_sid.to_owned()
            } else {
                sessions
                    .iter()
                    .find(|s| {
                        self.session_workspace_root(&s.session_id)
                            .is_some_and(|r| r == root.as_path())
                    })
                    .map_or_else(|| active_sid.to_owned(), |s| s.session_id.clone())
            };
            out.push((rep_sid, root));
        }
        out
    }

    /// Resets per-connection remote workspace poll timers and deduplication keys.
    pub(crate) fn reset_remote_poll(&mut self) {
        self.remote_poll.reset();
    }

    /// Clears auto-prime cooldowns and forces immediate remote status polls on the next tick.
    pub(crate) fn invalidate_remote_poll(&mut self) {
        self.remote_poll.invalidate_for_refresh();
    }

    /// Records a remote TCC pause deduplication key after an explicit unlock probe latches `EPERM`.
    pub(crate) fn record_remote_tcc_pause_key(
        &mut self,
        sid: &str,
        cwd: &str,
        folder: TccProtectedFolder,
        reason: TccGateBlockReason,
    ) {
        self.remote_poll.set_tcc_pause_key(sid, cwd, folder, reason);
    }

    /// Executes one atomic multi-root remote poll scheduling step driven by [`Self::clock`]:
    /// syncs eligible session roots, handles explicit `⌘R` fan-out, records newly observed TCC
    /// pauses, selects the next serial RPC action, and records auto-prime cooldown atomically.
    #[must_use]
    pub fn plan_remote_poll_step(
        &mut self,
        input: RemotePollStepInput<'_>,
    ) -> RemotePollStepOutcome {
        let mut outcome = RemotePollStepOutcome::default();
        if !input.is_live_workspace {
            return outcome;
        }
        let mut eligible_roots =
            self.eligible_ticket_poll_roots_for(input.sessions, input.active_session_id);
        if let Some((ref ref_sid, ref resolved_root)) = input.urgent_refresh {
            if !eligible_roots.iter().any(|(_, r)| r == resolved_root) {
                eligible_roots.insert(0, (ref_sid.clone(), resolved_root.clone()));
            }
        }
        if let Some((ref_sid, ref_cwd, folder, reason)) = input.urgent_tcc_pause.as_ref() {
            if self
                .remote_poll
                .record_tcc_pause_if_changed(ref_sid, ref_cwd, *folder, *reason)
            {
                let _ = self.record_tcc_scope_paused(Path::new(ref_cwd), *folder, *reason, false);
                outcome.tcc_state_changed = true;
            }
        }
        if input.refresh_all_roots && !eligible_roots.is_empty() {
            let sourced: Vec<(String, PathBuf)> = eligible_roots
                .iter()
                .filter(|(_, root)| self.cached_root_has_ticket_source(root))
                .cloned()
                .collect();
            let refresh_targets = if sourced.is_empty() {
                eligible_roots.iter().take(1).cloned().collect()
            } else {
                sourced
            };
            self.remote_poll.queue_explicit_refreshes(refresh_targets);
        }
        if let Some((paused_sid, paused_path, folder, reason)) =
            self.first_paused_open_session(input.sessions, input.active_session_id)
        {
            let paused_cwd = paused_path.to_string_lossy().into_owned();
            if self
                .remote_poll
                .record_tcc_pause_if_changed(&paused_sid, &paused_cwd, folder, reason)
            {
                let _ = self.record_tcc_scope_paused(&paused_path, folder, reason, false);
                outcome.tcc_state_changed = true;
            }
        } else if input.urgent_tcc_pause.is_none() {
            self.remote_poll.clear_tcc_pause_key();
        }

        if !eligible_roots.is_empty() || input.urgent_refresh.is_some() {
            let now_ms = self.clock.now_ms();
            let action = self.remote_poll.next_workspace_poll_action(WorkspacePollContext {
                eligible_roots: &eligible_roots,
                workspace_refresh: input.urgent_refresh,
                is_live_ws: input.is_live_workspace,
                auth_online: input.auth_online,
                workspace_pending: input.workspace_pending,
                now_ms,
            });
            if let Some(ref plan) = action {
                if plan.is_refresh {
                    self.remote_poll
                        .record_auto_primed(PathBuf::from(&plan.cwd), now_ms);
                }
            }
            outcome.action = action;
        }
        outcome
    }

    /// Rolls back auto-prime cooldown and re-queues explicit `⌘R` refreshes when socket dispatch
    /// fails before the request leaves `owo-mux`.
    pub(crate) fn on_remote_poll_dispatch_failed(
        &mut self,
        sid: String,
        cwd: PathBuf,
        is_refresh: bool,
        is_explicit: bool,
    ) {
        if is_refresh {
            self.remote_poll.rollback_auto_primed(&cwd);
        }
        if is_explicit {
            self.remote_poll.requeue_explicit_refresh(sid, cwd);
        }
    }

    /// Records a `ResOk` reply for `auth.workspace_status` / `workspace_refresh`, advancing
    /// per-root cadence and auto-prime queues before ingesting the payload into caches & projection.
    #[must_use]
    pub fn on_remote_poll_reply(
        &mut self,
        input: RemotePollReplyInput<'_>,
    ) -> WorkspaceStatusIngestOutcome {
        let is_refreshing = input.result.get("refreshing") == Some(&Value::Bool(true));
        let next_delay = if is_refreshing {
            Duration::from_millis(250)
        } else {
            MULTI_ROOT_STATUS_INTERVAL
        };
        let now_ms = self.clock.now_ms();
        self.remote_poll.record_workspace_poll_result(
            input.sid,
            input.cwd,
            is_refreshing,
            next_delay,
            input.auto_prime_key,
            now_ms,
        );
        self.ingest_workspace_status(WorkspaceStatusIngestInput {
            sid: input.sid,
            cwd: input.cwd,
            result: Some(input.result),
            ctx: input.ctx,
        })
    }

    /// Handles a `ResErr` reply for `auth.workspace_status` / `workspace_refresh`:
    /// `Conflict` on refresh backs off 500ms and preserves cached state without error banners;
    /// other errors reset root cadence and mark the root unavailable while preserving cached tickets.
    #[must_use]
    pub fn on_remote_poll_error(
        &mut self,
        input: RemotePollErrorInput<'_>,
    ) -> WorkspaceStatusIngestOutcome {
        if input.is_refresh && input.is_conflict {
            let now_ms = self.clock.now_ms();
            self.remote_poll.record_workspace_poll_conflict(
                input.sid,
                input.cwd,
                input.is_explicit,
                now_ms,
            );
            return WorkspaceStatusIngestOutcome::default();
        }
        self.remote_poll.record_workspace_poll_error(input.cwd);
        self.ingest_workspace_status(WorkspaceStatusIngestInput {
            sid: input.sid,
            cwd: input.cwd,
            result: None,
            ctx: input.ctx,
        })
    }

    /// Handles a lost-reply timeout swept for `PendingMuxReq::Workspace`: clears `refreshing_root`,
    /// rolls back `auto_primed` on refresh, and resets root cadence while preserving cached snapshots.
    pub fn on_remote_poll_timeout(&mut self, root: &Path, is_refresh: bool) {
        self.remote_poll
            .record_workspace_poll_timeout(root, is_refresh);
    }

    /// Records a local (`is_remote == false`) or peer-daemon (`is_remote == true`) TCC folder
    /// pause on the gate and pause maps.
    ///
    /// Returns `true` strictly when the gate decision or recorded pause reason actually changed
    /// (idempotent on repeated identical pauses, avoiding redundant `root_resolution_cache` wipes).
    pub(crate) fn record_tcc_scope_paused(
        &mut self,
        cwd: &Path,
        folder: TccProtectedFolder,
        reason: TccGateBlockReason,
        is_remote: bool,
    ) -> bool {
        if !folder.is_protected() {
            return false;
        }
        let gate_before = self.tcc_gate.check_folder(folder);
        if reason == TccGateBlockReason::EpermLatched {
            self.tcc_gate.latch_eperm(folder);
        } else {
            let _ = self.tcc_gate.gate_path(cwd);
        }
        let gate_changed = self.tcc_gate.check_folder(folder) != gate_before;
        let remote_changed =
            is_remote && self.remote_tcc_paused_scopes.insert(folder, reason) != Some(reason);
        let local_changed = self.local_tcc_paused_scopes.insert(folder, reason) != Some(reason);
        let changed = gate_changed || remote_changed || local_changed;
        if changed {
            self.bump_tcc_gate_epoch();
        }
        changed
    }

    fn record_tcc_paused_reply(
        &mut self,
        cwd: &Path,
        payload: &Map<String, Value>,
    ) -> (TccProtectedFolder, TccGateBlockReason, bool) {
        let folder = payload
            .get("tcc_folder")
            .and_then(Value::as_str)
            .and_then(TccProtectedFolder::from_permission_slug)
            .unwrap_or_else(|| self.tcc_gate.classify_path(cwd));
        let reason = TccGateBlockReason::parse(payload.get("tcc_reason").and_then(Value::as_str));
        let changed = self.record_tcc_scope_paused(cwd, folder, reason, true);
        (folder, reason, changed)
    }

    fn clear_remote_tcc_pause_for_path(&mut self, cwd: &Path) -> bool {
        let folder = self.tcc_gate.classify_path(cwd);
        if folder.is_protected() && self.remote_tcc_paused_scopes.remove(&folder).is_some() {
            if self.tcc_gate.check_folder(folder).is_allowed() {
                self.local_tcc_paused_scopes.remove(&folder);
            }
            self.bump_tcc_gate_epoch();
            return true;
        }
        false
    }

    /// Records a successful explicit folder read probe on the local [`TccScopeGate`].
    pub(crate) fn observe_tcc_probe_success(&mut self, path: &Path) {
        self.tcc_gate.observe_success(path);
        self.bump_tcc_gate_epoch();
    }

    /// Clears `auth:permissions.local` rows and remote TCC pause overlays when the state key is removed.
    pub(crate) fn clear_auth_permissions_local(&mut self) {
        self.auth_permissions_local.clear();
        self.auth_permissions_local_received = false;
        self.remote_tcc_paused_scopes.clear();
        self.bump_tcc_gate_epoch();
    }

    /// Replaces workspace-scanned artifact files for `session_id`.
    pub(crate) fn set_session_workspace_files(
        &mut self,
        session_id: impl Into<String>,
        files: Vec<ArtifactEntry>,
    ) {
        self.session_artifacts_cache
            .entry(session_id.into())
            .or_default()
            .workspace_files = files;
    }

    /// Applies an `Ok` `ptyd.artifact_list` reply (`owner_files` + optional `tcc_paused`),
    /// clearing any prior owner list error and returning `true` only when remote TCC pause state
    /// actually changed.
    pub(crate) fn apply_owner_artifacts(
        &mut self,
        session_id: &str,
        cwd: &Path,
        files: Vec<ArtifactEntry>,
        payload: &Map<String, Value>,
    ) -> bool {
        let is_tcc_paused = payload.get("tcc_paused") == Some(&Value::Bool(true));
        let entry = self
            .session_artifacts_cache
            .entry(session_id.to_owned())
            .or_default();
        entry.owner_files = files;
        entry.list_error = None;
        if is_tcc_paused {
            self.record_tcc_paused_reply(cwd, payload).2
        } else {
            self.clear_remote_tcc_pause_for_path(cwd)
        }
    }

    /// Records or clears an owner `ptyd.artifact_list` error message for `session_id`.
    pub(crate) fn set_session_artifact_error(&mut self, session_id: &str, err: Option<String>) {
        self.session_artifacts_cache
            .entry(session_id.to_owned())
            .or_default()
            .list_error = err;
    }

    /// Applies an `owod` `state.delta` artifact table entry (`removed` or JSON payload), returning
    /// `true` when `active_sid`'s merged artifacts may have changed.
    pub(crate) fn apply_state_artifacts_delta(
        &mut self,
        state_key: String,
        active_sid: &str,
        removed: bool,
        payload: Option<&Map<String, Value>>,
    ) -> bool {
        let explicit_sid = payload
            .and_then(|obj| obj.get("session_id").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if removed {
            if let Some(ref target_sid) = explicit_sid {
                if let Some(entry) = self.session_artifacts_cache.get_mut(target_sid) {
                    entry.live_state_artifacts.remove(&state_key);
                }
            } else {
                for entry in self.session_artifacts_cache.values_mut() {
                    entry.live_state_artifacts.remove(&state_key);
                }
            }
            return explicit_sid.as_deref().is_none_or(|s| s == active_sid);
        }
        let Some(obj) = payload else {
            return false;
        };
        let target_sid = explicit_sid.unwrap_or_else(|| active_sid.to_owned());
        let refs = extract_artifact_refs(obj);
        if refs.is_empty() {
            if let Some(entry) = self.session_artifacts_cache.get_mut(&target_sid) {
                entry.live_state_artifacts.remove(&state_key);
            }
        } else {
            let ts = self.probe.unix_now_ms();
            self.session_artifacts_cache
                .entry(target_sid.clone())
                .or_default()
                .live_state_artifacts
                .insert(state_key, refs.into_iter().map(|r| (r, ts)).collect());
        }
        target_sid == active_sid
    }

    /// Ingests live `owod` event artifact references for `target_sid`, deduplicating by
    /// `artifact_id` / `path` and bounding to [`DEFAULT_MAX_ARTIFACTS`].
    pub(crate) fn ingest_event_artifacts(
        &mut self,
        target_sid: &str,
        refs: Vec<ArtifactRef>,
    ) {
        let ts = self.probe.unix_now_ms();
        let cache = self
            .session_artifacts_cache
            .entry(target_sid.to_owned())
            .or_default();
        for art in refs {
            cache.live_event_artifacts.retain(|(existing, _)| {
                existing.artifact_id != art.artifact_id && existing.path != art.path
            });
            cache.live_event_artifacts.insert(0, (art, ts));
        }
        cache.live_event_artifacts.truncate(DEFAULT_MAX_ARTIFACTS);
    }

    /// Records the local cached path for a pulled remote `ptyd` artifact ID.
    pub(crate) fn record_pulled_artifact_path(&mut self, artifact_id: String, local_path: PathBuf) {
        self.pulled_artifact_paths.insert(artifact_id, local_path);
    }

    fn merged_artifacts_for_session(&self, session_id: &str) -> Vec<ArtifactEntry> {
        let Some(cached) = self.session_artifacts_cache.get(session_id) else {
            return Vec::new();
        };
        let now_ms = self.probe.unix_now_ms();
        let mut live_refs: Vec<(u64, ArtifactRef)> = cached
            .live_event_artifacts
            .iter()
            .map(|(art, ts)| (*ts, art.clone()))
            .chain(
                cached
                    .live_state_artifacts
                    .values()
                    .flat_map(|items| items.iter().map(|(art, ts)| (*ts, art.clone()))),
            )
            .collect();
        live_refs.sort_by_key(|a| std::cmp::Reverse(a.0));
        let live_entries: Vec<ArtifactEntry> = live_refs
            .iter()
            .filter_map(|(ts, art)| {
                let mut entry = artifact_entry_from_ref(art, Some(*ts), now_ms)?;
                if let Some(pulled) = self.pulled_artifact_paths.get(&art.artifact_id) {
                    entry.path = Some(pulled.clone());
                    entry.remote_ref = None;
                }
                Some(entry)
            })
            .collect();
        let mut dir_files =
            Vec::with_capacity(cached.owner_files.len() + cached.workspace_files.len());
        dir_files.extend(cached.owner_files.iter().cloned());
        dir_files.extend(cached.workspace_files.iter().cloned());
        merge_artifacts(&dir_files, &live_entries, DEFAULT_MAX_ARTIFACTS)
    }

    fn effective_tcc_pause_for_path(
        &self,
        cwd: &Path,
    ) -> Option<(TccProtectedFolder, TccGateBlockReason)> {
        let folder = self.tcc_gate.classify_path(cwd);
        if !folder.is_protected() {
            return None;
        }
        match self.tcc_gate.check_folder(folder) {
            TccGateDecision::Paused { folder, reason } => Some((folder, reason)),
            TccGateDecision::Allowed => self
                .remote_tcc_paused_scopes
                .get(&folder)
                .copied()
                .map(|reason| (folder, reason)),
        }
    }

    fn workspace_has_ticket_source(&self, cwd: &Path) -> bool {
        workspace_has_ticket_source_with_probe(&self.probe, cwd)
    }

    /// Probes a local process's live CWD (honoring any test override, else [`Self::probe`]).
    #[must_use]
    pub(crate) fn probe_process_cwd(&self, pid: u32) -> Option<PathBuf> {
        if let Some(ref override_fn) = self.process_cwd_probe_override {
            return override_fn(pid);
        }
        self.probe.probe_process_cwd(pid)
    }

    pub(crate) fn set_process_cwd_probe_override(&mut self, probe: ProcessCwdProbe) {
        self.process_cwd_probe_override = Some(probe);
    }

    pub(crate) fn set_tcc_folder_probe_override(&mut self, probe: TccFolderProbe) {
        self.tcc_folder_probe_override = Some(probe);
    }

    pub(crate) fn set_mux_tcc_probe_override(&mut self, entries: Vec<MuxTccProbeEntry>) {
        self.mux_tcc_probe_override = Some(entries);
    }

    /// Returns the Mux TCC entries to self-report via `auth.perm_report`, reconciling revocations
    /// against `auth_permissions_local`.
    #[must_use]
    pub(crate) fn mux_tcc_report_entries(&self) -> Vec<MuxTccProbeEntry> {
        if let Some(ref entries) = self.mux_tcc_probe_override {
            return entries.clone();
        }
        reconcile_mux_tcc_revocations(
            self.probe.probe_mux_tcc_permissions(),
            &self.auth_permissions_local,
        )
    }

    /// Returns merged CLI + `owo-authd` auth providers without duplicates.
    #[must_use]
    pub(crate) fn merged_auth_providers(&self) -> Vec<AuthProviderSummary> {
        merge_auth_providers(&self.cli_auth_providers, &self.authd_providers)
    }

    /// Returns `true` once `auth_permissions_local` has an audited `dev.owo.mux` DR verdict (`#597`).
    #[must_use]
    pub(crate) fn has_audited_mux_dr(&self) -> bool {
        crate::monitor_wire::MonitorSnapshot::has_audited_mux_dr_rows(&self.auth_permissions_local)
    }

    /// Renames all per-session workspace/cache/target entries from `old_id` to `new_id`.
    pub(crate) fn rename_session(&mut self, old_id: &str, new_id: &str) {
        if let Some(cwd) = self.probed_set_cwds.remove(old_id) {
            self.probed_set_cwds.insert(new_id.to_owned(), cwd);
        }
        if let Some(root) = self.session_workspace_roots.remove(old_id) {
            self.session_workspace_roots.insert(new_id.to_owned(), root);
        }
        if let Some(raw) = self.session_raw_cwds.remove(old_id) {
            self.session_raw_cwds.insert(new_id.to_owned(), raw);
        }
        if let Some(artifacts) = self.session_artifacts_cache.remove(old_id) {
            self.session_artifacts_cache
                .insert(new_id.to_owned(), artifacts);
        }
        for target in &mut self.ptyd_session_targets {
            if target.session_id == old_id {
                target.session_id = new_id.to_owned();
            }
        }
        if self.active_right_panel_session_id == old_id {
            self.active_right_panel_session_id = new_id.to_owned();
        }
        self.remote_poll.rename_session(old_id, new_id);
        self.ticket_cache_revision = self.ticket_cache_revision.wrapping_add(1);
    }

    /// Retains only caches belonging to currently live sessions.
    pub(crate) fn retain_live_sessions(&mut self, live_ids: &HashSet<&str>) {
        if !live_ids.is_empty() {
            self.session_workspace_roots
                .retain(|sid, _| live_ids.contains(sid.as_str()));
            self.session_raw_cwds
                .retain(|sid, _| live_ids.contains(sid.as_str()));
            self.session_artifacts_cache
                .retain(|sid, _| live_ids.contains(sid.as_str()));
            self.retain_live_roots();
        }
    }

    /// Starts the background [`LiveDataPoller`] if not yet running, wiring `probe`, `clock`,
    /// current workspace, artifacts dir, TCC state, session targets, wake callback, and pause
    /// state atomically BEFORE spawning the worker thread (zero startup race when paused).
    pub(crate) fn ensure_live_poller_started(
        &mut self,
        probe: Arc<dyn HostProbePort>,
        clock: Arc<dyn Clock + Send + Sync>,
        active_sid: String,
        cwd: PathBuf,
        wake_callback: Option<LiveWakeCallback>,
        paused: bool,
    ) {
        if self.live_poller.is_some() {
            return;
        }
        let mut init_gate = self.tcc_gate.clone();
        if !self.auth_permissions_local.is_empty() {
            sync_tcc_gate_from_permissions(&mut init_gate, &self.auth_permissions_local);
        }
        let poller = LiveDataPoller::spawn_with_init(
            probe,
            clock,
            LivePollerInit {
                tcc_gate: init_gate,
                poll_workspace: true,
                metrics_interval: SYSTEM_METRICS_INTERVAL,
                paused,
                single_owner_online: (self.authd_online, self.ptyd_online),
                active_workspace: Some((active_sid, cwd)),
                ticket_workspaces: self.ticket_workspaces.clone(),
                artifacts_dir: self.artifacts_dir.clone(),
                session_targets: self.ptyd_session_targets.clone(),
                wake_callback,
            },
        );
        self.paused = paused;
        self.live_poller = Some(poller);
    }

    /// Replaces any running background [`LiveDataPoller`] with a pre-configured `probe`/`clock` instance.
    pub(crate) fn replace_live_poller(&mut self, poller: LiveDataPoller, paused: bool) {
        self.paused = paused;
        self.live_poller = Some(poller);
    }

    pub(crate) fn has_live_poller(&self) -> bool {
        self.live_poller.is_some()
    }

    pub(crate) fn set_live_poller_wake_callback(&self, wake: Option<LiveWakeCallback>) {
        if let Some(ref poller) = self.live_poller {
            poller.set_wake_callback(wake);
        }
    }

    // =========================================================================
    // Crate-internal accessors used by `MuxRuntime` & `ConnectedSessionState`
    // =========================================================================

    pub(crate) fn active_panel_session_id(&self) -> &str {
        &self.active_right_panel_session_id
    }

    pub(crate) fn active_panel_cwd(&self) -> &Path {
        &self.active_right_panel_cwd
    }

    pub(crate) fn last_tickets_updated_label(&self) -> Option<&str> {
        self.last_tickets_updated_label.as_deref()
    }

    pub(crate) fn set_last_tickets_updated_label(&mut self, label: Option<String>) {
        self.last_tickets_updated_label = label;
    }

    pub(crate) fn cli_auth_providers_mut(&mut self) -> &mut Vec<AuthProviderSummary> {
        &mut self.cli_auth_providers
    }

    pub(crate) fn authd_providers_mut(&mut self) -> &mut Vec<AuthProviderSummary> {
        &mut self.authd_providers
    }

    pub(crate) fn authd_online(&self) -> bool {
        self.authd_online
    }

    pub(crate) fn set_authd_online(&mut self, online: bool) {
        self.authd_online = online;
        if let Some(ref poller) = self.live_poller {
            poller.set_single_owner_online(self.authd_online, self.ptyd_online);
        }
    }

    pub(crate) fn component_health_meta(&self) -> &BTreeMap<String, ComponentHealthMeta> {
        &self.component_health_meta
    }

    pub(crate) fn component_health_meta_mut(
        &mut self,
    ) -> &mut BTreeMap<String, ComponentHealthMeta> {
        &mut self.component_health_meta
    }

    pub(crate) fn permissions_by_service_mut(
        &mut self,
    ) -> &mut BTreeMap<String, Vec<PermissionHealthRow>> {
        &mut self.permissions_by_service
    }

    pub(crate) fn auth_permissions_local_received(&self) -> bool {
        self.auth_permissions_local_received
    }

    pub(crate) fn auto_perm_audit_fallback(&self) -> bool {
        self.auto_perm_audit_fallback
    }

    pub(crate) fn set_auto_perm_audit_fallback(&mut self, enabled: bool) {
        self.auto_perm_audit_fallback = enabled;
    }

    pub(crate) fn ptyd_session_targets(&self) -> &[SessionPollTarget] {
        &self.ptyd_session_targets
    }

    pub(crate) fn probed_set_cwds_mut(&mut self) -> &mut HashMap<String, String> {
        &mut self.probed_set_cwds
    }
}

impl<C: Clock> WorkspaceDataEngine<Arc<dyn HostProbePort>, C> {
    /// Builds a [`TccFolderProbe`] closure backed either by the test override or [`Self::probe`].
    #[must_use]
    pub(crate) fn tcc_folder_probe_handle(&self) -> TccFolderProbe {
        if let Some(ref override_fn) = self.tcc_folder_probe_override {
            return Arc::clone(override_fn);
        }
        let probe = Arc::clone(&self.probe);
        Arc::new(move |path: &Path| probe.probe_tcc_folder(path))
    }
}

#[cfg(test)]
impl<P: HostProbePort, C: Clock> WorkspaceDataEngine<P, C> {
    pub(crate) fn tcc_gate_mut(&mut self) -> &mut TccScopeGate {
        self.bump_tcc_gate_epoch();
        &mut self.tcc_gate
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use serde_json::json;

    use super::*;
    use crate::clock::ManualClock;
    use crate::host_probe::{FakeHostProbe, HostCliOutput, HostPidRusage, HostProbeError};
    use crate::live_data::{BinaryIdentity, BinaryWatch, MemorySample};

    #[test]
    fn workspace_data_engine_runs_deterministic_schedule_tcc_pause_and_unlock_with_zero_os_access(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let probe = FakeHostProbe::new();
        let fake_home = PathBuf::from("/sim/home");
        let docs_repo = fake_home.join("Documents/proj-alpha");
        let other_repo = PathBuf::from("/sim/work/proj-beta");

        probe.set_env("HOME", &fake_home);
        probe.set_unix_now_ms(1_750_000_000_000);
        probe.set_cpu_topology(2, 2);
        probe.push_cpu_ticks(vec![
            [100, 0, 100, 0],
            [100, 0, 100, 0],
            [50, 0, 150, 0],
            [50, 0, 150, 0],
        ]);
        probe.push_cpu_ticks(vec![
            [180, 0, 120, 0],
            [180, 0, 120, 0],
            [70, 0, 230, 0],
            [70, 0, 230, 0],
        ]);
        probe.set_memory(Some(MemorySample {
            used_pct: 52,
            active_gb: 8.0,
            wired_gb: 2.0,
            cached_gb: 2.0,
            total_gb: 24.0,
        }));
        probe.set_volume_usage("/", 200.0, 500.0, 40);

        probe.add_file(
            docs_repo.join("artifacts/design.md"),
            "# Alpha",
            1_749_999_990,
        );
        probe.add_file(
            docs_repo.join("docs/agents/issue-tracker.md"),
            "- [ ] #101 Alpha ticket\n",
            1_749_999_990,
        );
        probe.add_file(
            other_repo.join("artifacts/beta.md"),
            "# Beta",
            1_749_999_990,
        );
        probe.add_file(
            other_repo.join("docs/agents/issue-tracker.md"),
            "- [ ] #202 Beta ticket\n",
            1_749_999_990,
        );

        let clock = ManualClock::new(10_000);
        let mut engine = WorkspaceDataEngine::new(probe.clone(), clock.clone());
        engine.set_tcc_home_override(Some(fake_home));
        engine.set_active_workspace("sess-beta", other_repo.clone());
        let beta_only = vec![TicketSessionDescriptor {
            session_id: "sess-beta".into(),
            title: "proj-beta".into(),
            name: String::new(),
            monogram: "SHE".into(),
            status: SessionStatus::Running,
            cwd: Some(other_repo.clone()),
            accepts_pty_input: true,
        }];
        let _ = engine.sync_session_workspace_roots(&beta_only, "sess-beta");

        // Initial tick at t=10_000 fires metrics + artifacts + tickets immediately.
        assert!(engine.tick() >= 3);
        let updates0 = engine.drain_updates();
        assert!(updates0.iter().any(|u| matches!(
            u,
            LiveDataUpdate::SystemMetrics {
                cpu: Some(_),
                memory: Some(_),
                volumes: Some(_)
            }
        )));
        let snap_beta =
            engine.project_panel(PanelProjectionRequest::authoritative(&beta_only, "sess-beta"));
        assert_eq!(snap_beta.artifacts.len(), 1);
        assert_eq!(snap_beta.artifacts[0].title, "beta.md");
        assert_eq!(snap_beta.tickets.len(), 1);
        assert_eq!(snap_beta.tickets[0].id, "#202");

        // Exact interval boundary: +1_499ms fires ZERO metrics polls; +1ms fires exact delta CPU%.
        let cpu_calls_after_t0 = probe.counts().cpu_ticks;
        clock.advance_ms(1_499);
        assert_eq!(engine.tick(), 0);
        assert_eq!(probe.counts().cpu_ticks, cpu_calls_after_t0);

        clock.advance_ms(1);
        assert_eq!(engine.tick(), 1);
        assert_eq!(probe.counts().cpu_ticks, cpu_calls_after_t0 + 1);
        let updates1 = engine.drain_updates();
        match &updates1[0] {
            LiveDataUpdate::SystemMetrics { cpu: Some(c), .. } => {
                // E-cores 0..2: +80 busy / +100 total = 80%; P-cores 2..4: +20 busy / +100 total = 20%.
                assert_eq!(c.e_core_pct, Some(80));
                assert_eq!(c.p_core_pct, Some(20));
                assert_eq!(c.overall_pct, 50);
            }
            other => return Err(format!("expected SystemMetrics delta, got {other:?}").into()),
        }

        // Switch active workspace to TCC-protected Documents folder -> DrUnaudited pauses with ZERO FS probes.
        let rdir_before_docs = probe.counts().read_dir;
        let alpha_only = vec![TicketSessionDescriptor {
            session_id: "sess-alpha".into(),
            title: "proj-alpha".into(),
            name: String::new(),
            monogram: "SHE".into(),
            status: SessionStatus::Running,
            cwd: Some(docs_repo.clone()),
            accepts_pty_input: true,
        }];
        engine.set_active_workspace("sess-alpha", docs_repo.clone());
        assert!(engine.tick() >= 1);
        let snap_alpha_paused = engine.project_panel(PanelProjectionRequest::authoritative(
            &alpha_only,
            "sess-alpha",
        ));
        assert_eq!(
            snap_alpha_paused.active_tcc_card,
            ActiveTccCardUpdate::Replace(Some(RightPanelTccCard {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::DrUnaudited,
                unstable_bundles: Vec::new(),
            }))
        );
        assert!(
            snap_alpha_paused.tickets.is_empty(),
            "must not leak sess-beta tickets"
        );
        assert!(
            snap_alpha_paused.artifacts.is_empty(),
            "must not leak sess-beta artifacts"
        );
        assert_eq!(probe.counts().read_dir, rdir_before_docs);

        // Grant stable DR + documents_folder, then inject EPERM -> EpermLatched halts further probes.
        probe.set_path_error(&docs_repo, Some(io::ErrorKind::PermissionDenied));
        let perms = json!({
            "items": [
                { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "granted", "dr_stable": true },
                { "bundle_id": "dev.owo.mux", "id": "documents_folder", "status": "granted", "dr_stable": true }
            ]
        });
        let _ = engine.apply_permissions_projection(perms.as_object().ok_or("obj")?, true);
        let _ = engine.drain_updates();
        engine.trigger_refresh();
        let _ = engine.tick();
        let latched_updates = engine.drain_updates();
        assert!(latched_updates.iter().any(|u| matches!(
            u,
            LiveDataUpdate::TccScopePaused {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::EpermLatched,
                ..
            }
        )));
        let canon_after_latch = probe.counts().canonicalize;
        let docs_probes_after_latch = probe.path_probe_count(&docs_repo);
        let cli_after_latch = probe.counts().cli;

        // Advancing clock across multiple artifact/ticket intervals MUST NOT re-probe latched folder.
        for _ in 0..4 {
            clock.advance_ms(10_000);
            let _ = engine.tick();
            let _ = engine.drain_updates();
        }
        assert_eq!(probe.counts().canonicalize, canon_after_latch);
        assert_eq!(probe.path_probe_count(&docs_repo), docs_probes_after_latch);
        assert_eq!(probe.counts().cli, cli_after_latch);

        // Clear OS EPERM and apply unlock -> resumes cleanly and loads alpha artifacts & tickets.
        probe.set_path_error(&docs_repo, None);
        assert!(engine.unlock_tcc_scope(TccProtectedFolder::Documents));
        let _ = engine.tick();
        let _ = engine.drain_updates();
        let snap_alpha_live = engine.project_panel(PanelProjectionRequest::authoritative(
            &alpha_only,
            "sess-alpha",
        ));
        assert_eq!(
            snap_alpha_live.active_tcc_card,
            ActiveTccCardUpdate::Replace(None)
        );
        assert_eq!(snap_alpha_live.artifacts.len(), 1);
        assert_eq!(snap_alpha_live.artifacts[0].title, "design.md");
        assert_eq!(snap_alpha_live.tickets.len(), 1);
        assert_eq!(snap_alpha_live.tickets[0].id, "#101");

        // #596 pause gate: while paused, arbitrary clock advances trigger 0 ticks / 0 probe calls.
        let cpu_before_pause = probe.counts().cpu_ticks;
        engine.set_paused(true);
        assert!(engine.is_paused());
        clock.advance_ms(60_000);
        assert_eq!(engine.tick(), 0);
        assert_eq!(probe.counts().cpu_ticks, cpu_before_pause);

        // Resume triggers immediate refresh on next tick.
        engine.set_paused(false);
        assert!(engine.tick() >= 1);
        assert_eq!(probe.counts().cpu_ticks, cpu_before_pause + 1);
        Ok(())
    }

    #[test]
    fn daemon_sampler_binary_watch_and_github_cli_work_deterministically_through_fake_probe(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let probe = FakeHostProbe::new();
        let clock = ManualClock::new(20_000);

        // 1. DaemonProcessSampler delta CPU% strictly driven by ManualClock.
        probe.push_pid_rusage(
            4242,
            HostPidRusage {
                total_ticks: 1_000_000,
                phys_footprint_bytes: 64 * 1024 * 1024,
                timebase: (1, 1),
            },
        );
        probe.push_pid_rusage(
            4242,
            HostPidRusage {
                total_ticks: 26_000_000, // +25ms CPU over 100ms wall => 25.0%
                phys_footprint_bytes: 70 * 1024 * 1024,
                timebase: (1, 1),
            },
        );
        let mut engine = WorkspaceDataEngine::new(probe.clone(), clock.clone());
        let health = json!({
            "hub_pid": 4242,
            "services": []
        });
        let (rows0, _) =
            engine.apply_service_health(health.as_object().ok_or("obj")?, true, &BTreeMap::new());
        let owod0 = rows0
            .iter()
            .find(|r| r.service_id == "owod")
            .ok_or("owod")?;
        assert_eq!(owod0.mem_mb, 64);
        assert_eq!(owod0.cpu_pct, 0.0);

        clock.advance_ms(100);
        let (rows1, _) =
            engine.apply_service_health(health.as_object().ok_or("obj")?, true, &BTreeMap::new());
        let owod1 = rows1
            .iter()
            .find(|r| r.service_id == "owod")
            .ok_or("owod")?;
        assert_eq!(owod1.mem_mb, 70);
        assert!((owod1.cpu_pct - 25.0).abs() < 0.5, "got {}", owod1.cpu_pct);

        // 2. BinaryWatch<FakeHostProbe> detects atomic replacement with zero disk I/O.
        let bin = PathBuf::from("/sim/bin/owo-mux");
        probe.set_executable_identity(
            &bin,
            BinaryIdentity {
                dev: 1,
                ino: 10,
                mtime_secs: 1000,
                mtime_nanos: 0,
            },
        );
        let watch = BinaryWatch::capture_with_probe(probe.clone(), Some(bin.clone()), None);
        assert_eq!(watch.updated_binary_path(), None);
        assert_eq!(watch.force_reload_target(), Some(bin.clone()));
        probe.set_executable_identity(
            &bin,
            BinaryIdentity {
                dev: 1,
                ino: 11,
                mtime_secs: 1005,
                mtime_nanos: 0,
            },
        );
        assert_eq!(watch.updated_binary_path(), Some(bin));

        // 3. GitHub CLI tickets via FakeHostProbe with zero subprocess spawning.
        let gh_repo = PathBuf::from("/sim/gh-repo");
        probe.add_dir(&gh_repo);
        probe.set_cli_response(
            "git",
            &["-C", "/sim/gh-repo", "remote", "get-url", "origin"],
            Ok(HostCliOutput {
                success: true,
                stdout: "git@github.com:OwO-Workshop/owo-core.git\n".to_owned(),
                stderr: String::new(),
            }),
        );
        probe.set_cli_program_default(
            "gh",
            Ok(HostCliOutput {
                success: true,
                stdout: r#"[{"number":604,"title":"Deepen workspace telemetry","state":"OPEN","labels":[{"name":"runbook:03-implement"}]}]"#.to_owned(),
                stderr: String::new(),
            }),
        );
        engine.set_active_workspace("sess-gh", gh_repo.clone());
        let _ = engine.tick();
        let gh_sessions = vec![TicketSessionDescriptor {
            session_id: "sess-gh".into(),
            title: "gh-repo".into(),
            name: String::new(),
            monogram: "SHE".into(),
            status: SessionStatus::Running,
            cwd: Some(gh_repo),
            accepts_pty_input: true,
        }];
        let snap =
            engine.project_panel(PanelProjectionRequest::authoritative(&gh_sessions, "sess-gh"));
        assert_eq!(snap.tickets.len(), 1);
        assert_eq!(snap.tickets[0].id, "#604");
        assert_eq!(snap.tickets[0].status, "in_progress");

        // 4. Strict unseeded probe fails closed without touching the host.
        let strict = FakeHostProbe::strict_unseeded();
        assert_eq!(
            strict.run_readonly_cli("git", &["remote", "get-url", "origin"]),
            Err(HostProbeError::Unseeded("run_readonly_cli"))
        );
        Ok(())
    }

    #[test]
    fn paused_poller_startup_and_same_session_cwd_invalidation_and_single_reconcile(
    ) -> Result<(), Box<dyn std::error::Error>> {
        // 1. Spawning LiveDataPoller already paused executes ZERO probes on startup (#596).
        let probe = FakeHostProbe::new();
        let clock = ManualClock::new(10_000);
        let mut engine = WorkspaceDataEngine::new(
            Arc::new(probe.clone()) as Arc<dyn HostProbePort>,
            clock.clone(),
        );
        engine.ensure_live_poller_started(
            Arc::new(probe.clone()),
            Arc::new(clock.clone()),
            "local-1".to_owned(),
            PathBuf::from("/sim/work"),
            None,
            true,
        );
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(
            probe.counts().cpu_ticks,
            0,
            "poller started in paused state must execute zero host probes before resume"
        );

        // 2. Switching CWD for the same session invalidates stale tickets in project_panel.
        let dir_a = PathBuf::from("/sim/work/a");
        let dir_b = PathBuf::from("/sim/work/b");
        probe.add_file(
            dir_a.join("docs/agents/issue-tracker.md"),
            "- [ ] #11 Dir A\n",
            1_700_000_000,
        );
        probe.add_dir(&dir_b);
        let mut sync_engine = WorkspaceDataEngine::new(probe.clone(), ManualClock::new(10_000));
        sync_engine.set_active_workspace("local-1", dir_a.clone());
        let _ = sync_engine.tick();
        let sess_a = vec![TicketSessionDescriptor {
            session_id: "local-1".into(),
            title: "a".into(),
            name: String::new(),
            monogram: "SHE".into(),
            status: SessionStatus::Running,
            cwd: Some(dir_a),
            accepts_pty_input: true,
        }];
        assert_eq!(
            sync_engine
                .project_panel(PanelProjectionRequest::authoritative(&sess_a, "local-1"))
                .tickets
                .len(),
            1
        );
        sync_engine.set_active_workspace("local-1", dir_b.clone());
        let sess_b = vec![TicketSessionDescriptor {
            session_id: "local-1".into(),
            title: "b".into(),
            name: String::new(),
            monogram: "SHE".into(),
            status: SessionStatus::Running,
            cwd: Some(dir_b.clone()),
            accepts_pty_input: true,
        }];
        let snap_b =
            sync_engine.project_panel(PanelProjectionRequest::authoritative(&sess_b, "local-1"));
        assert_eq!(sync_engine.active_panel_cwd(), dir_b.as_path());
        assert!(
            snap_b.tickets.is_empty(),
            "stale dir_a tickets must not leak after same-session CWD change"
        );

        // 3. Ingest + single reconcile preserves newly_unlocked_folders (#597).
        let fake_home = PathBuf::from("/sim/home");
        let docs_repo = fake_home.join("Documents/repo");
        sync_engine.set_tcc_home_override(Some(fake_home));
        sync_engine.set_active_workspace("local-1", docs_repo.clone());
        let granted = json!({
            "items": [
                { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "granted", "dr_stable": true },
                { "bundle_id": "dev.owo.mux", "id": "documents_folder", "status": "granted", "dr_stable": true }
            ]
        });
        sync_engine.ingest_permissions_projection(granted.as_object().ok_or("obj")?, true);
        let (_rows, newly_unlocked) =
            sync_engine.reconcile_tcc_permissions_and_pauses(Some(docs_repo.as_path()));
        assert!(
            newly_unlocked.contains(&TccProtectedFolder::Documents),
            "single reconcile after ingest must report Documents in newly_unlocked_folders"
        );
        Ok(())
    }

    #[test]
    fn workspace_data_engine_prod_has_zero_os_io_unsafe_or_wall_clock(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let src = include_str!("workspace_data_engine.rs");
        let (prod_raw, _) = src
            .split_once("\n#[cfg(test)]\n")
            .ok_or("workspace_data_engine.rs missing #[cfg(test)] boundary")?;
        let prod = strip_rust_comments_and_strings(prod_raw);
        let prod_compact = collapse_whitespace(&prod);
        let forbidden_instant = concat!("Instant", "::now");
        let forbidden_sys_time = concat!("SystemTime", "::now");
        let forbidden_fs = concat!("std::", "fs");
        let forbidden_cmd = concat!("Command", "::new");
        let forbidden_proc_cmd = concat!("std::process::", "Command");
        let forbidden_allow = concat!("#[", "allow(");
        let forbidden_inner_allow = concat!("#![", "allow(");
        assert!(
            !prod_compact.contains(forbidden_instant)
                && !prod_compact.contains("std::time::Instant"),
            "workspace_data_engine.rs production code must route time through Clock"
        );
        assert!(
            !prod_compact.contains(forbidden_sys_time)
                && !prod_compact.contains("std::time::SystemTime"),
            "workspace_data_engine.rs production code must not read wall-clock SystemTime"
        );
        assert!(
            !prod_compact.contains(forbidden_fs),
            "workspace_data_engine.rs production code must route filesystem reads through HostProbePort"
        );
        assert!(
            !prod_compact.contains(forbidden_cmd) && !prod_compact.contains(forbidden_proc_cmd),
            "workspace_data_engine.rs production code must route CLI probes through HostProbePort"
        );
        assert!(
            !has_rust_keyword(&prod, "unsafe"),
            "workspace_data_engine.rs production code must contain zero unsafe blocks"
        );
        assert!(
            !prod_compact.contains(forbidden_allow)
                && !prod_compact.contains(forbidden_inner_allow)
                && !prod_compact.contains("allow("),
            "workspace_data_engine.rs production code must contain zero #[allow(...)] / #![allow(...)] suppressions"
        );
        Ok(())
    }

    #[test]
    fn root_cache_dedup_worktrees_local_collision_tcc_isolation_and_serial_multi_root_polling(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::left_rail::SessionStatus;

        let probe = FakeHostProbe::new();
        let fake_home = PathBuf::from("/sim/home");
        let docs_repo = fake_home.join("Documents/secret-repo");
        let repo_a_main = PathBuf::from("/sim/work/repo-a");
        let repo_a_sub = repo_a_main.join("crates/mux");
        let repo_a_wt = PathBuf::from("/sim/work/repo-a-wt");
        let local_b = PathBuf::from("/sim/work/local-b");
        let local_c = PathBuf::from("/sim/work/local-c");

        probe.set_env("HOME", &fake_home);
        probe.add_dir(docs_repo.join(".git"));
        probe.add_dir(repo_a_main.join(".git"));
        probe.add_dir(&repo_a_sub);
        probe.add_file(repo_a_wt.join(".git"), "gitdir: /sim/work/repo-a/.git/worktrees/wt\n", 100);
        probe.add_file(
            local_b.join("docs/agents/issue-tracker.md"),
            "- [ ] #1 Local B task\n",
            100,
        );
        probe.add_file(
            local_c.join("docs/agents/issue-tracker.md"),
            "- [ ] #1 Local C task\n",
            100,
        );

        let clock = ManualClock::new(100_000);
        let mut engine = WorkspaceDataEngine::new(probe.clone(), clock);
        engine.set_tcc_home_override(Some(fake_home));

        let sessions = vec![
            TicketSessionDescriptor {
                session_id: "s-docs".into(),
                title: "docs-paused".into(),
                name: String::new(),
                monogram: "SHE".into(),
                status: SessionStatus::Idle,
                cwd: Some(docs_repo.clone()),
                accepts_pty_input: true,
            },
            TicketSessionDescriptor {
                session_id: "s-a-main".into(),
                title: "core-main".into(),
                name: String::new(),
                monogram: "CLD".into(),
                status: SessionStatus::Running,
                cwd: Some(repo_a_main.clone()),
                accepts_pty_input: true,
            },
            TicketSessionDescriptor {
                session_id: "s-a-sub".into(),
                title: "core-sub".into(),
                name: String::new(),
                monogram: "AGY".into(),
                status: SessionStatus::Thinking,
                cwd: Some(repo_a_sub.clone()),
                accepts_pty_input: true,
            },
            TicketSessionDescriptor {
                session_id: "s-a-wt".into(),
                title: "core-wt".into(),
                name: String::new(),
                monogram: "SHE".into(),
                status: SessionStatus::NeedsAttention,
                cwd: Some(repo_a_wt.clone()),
                accepts_pty_input: true,
            },
            TicketSessionDescriptor {
                session_id: "s-local-b".into(),
                title: "local-b".into(),
                name: String::new(),
                monogram: "SHE".into(),
                status: SessionStatus::Idle,
                cwd: Some(local_b.clone()),
                accepts_pty_input: true,
            },
            TicketSessionDescriptor {
                session_id: "s-local-c".into(),
                title: "local-c".into(),
                name: String::new(),
                monogram: "SHE".into(),
                status: SessionStatus::Idle,
                cwd: Some(local_c.clone()),
                accepts_pty_input: true,
            },
            TicketSessionDescriptor {
                session_id: "osrs:main".into(),
                title: "OSRS".into(),
                name: String::new(),
                monogram: "OSR".into(),
                status: SessionStatus::Running,
                cwd: None,
                accepts_pty_input: false,
            },
        ];

        let docs_probes_before = probe.path_probe_count(&docs_repo);
        let allowed_roots = engine.sync_session_workspace_roots(&sessions, "s-a-wt");
        assert_eq!(
            probe.path_probe_count(&docs_repo),
            docs_probes_before,
            "TCC-paused Documents path must suffer zero canonicalize/.git probes"
        );
        assert_eq!(
            allowed_roots,
            vec![
                repo_a_wt.clone(),
                repo_a_main.clone(),
                local_b.clone(),
                local_c.clone()
            ]
        );

        engine.upsert_workspace_tickets(
            repo_a_main.clone(),
            CachedWorkspaceTickets {
                tickets: vec![TicketEntry {
                    id: "#684".into(),
                    title: "Cross-session tickets".into(),
                    status: "in_progress".into(),
                    repo: "OwO-Workshop/owo-core".into(),
                    body: "Main body".into(),
                    labels: Vec::new(),
                    url: Some("https://github.com/OwO-Workshop/owo-core/issues/684".into()),
                    ..TicketEntry::default()
                }],
                empty_reason: None,
                updated_unix_ms: Some(1_000),
                scope_label: Some("owo-core".into()),
                failed: false,
                refreshing: false,
            },
        );
        engine.upsert_workspace_tickets(
            repo_a_wt.clone(),
            CachedWorkspaceTickets {
                tickets: vec![TicketEntry {
                    id: "#684".into(),
                    title: "Cross-session tickets (fresh)".into(),
                    status: "in_progress".into(),
                    repo: "owo-workshop/owo-core".into(),
                    body: "Worktree fresher body".into(),
                    labels: Vec::new(),
                    url: Some("https://github.com/OwO-Workshop/owo-core/issues/684".into()),
                    ..TicketEntry::default()
                }],
                empty_reason: None,
                updated_unix_ms: Some(2_000),
                scope_label: Some("owo-core".into()),
                failed: false,
                refreshing: false,
            },
        );
        engine.upsert_workspace_tickets(
            local_b.clone(),
            CachedWorkspaceTickets {
                tickets: vec![TicketEntry {
                    id: "#1".into(),
                    title: "Local B task".into(),
                    status: "open".into(),
                    repo: "local-b".into(),
                    body: "B".into(),
                    labels: Vec::new(),
                    url: None,
                    ..TicketEntry::default()
                }],
                empty_reason: None,
                updated_unix_ms: Some(1_500),
                scope_label: Some("local-b".into()),
                failed: false,
                refreshing: false,
            },
        );
        engine.upsert_workspace_tickets(
            local_c.clone(),
            CachedWorkspaceTickets {
                tickets: vec![TicketEntry {
                    id: "#1".into(),
                    title: "Local C task".into(),
                    status: "open".into(),
                    repo: "local-c".into(),
                    body: "C".into(),
                    labels: Vec::new(),
                    url: None,
                    ..TicketEntry::default()
                }],
                empty_reason: None,
                updated_unix_ms: Some(1_600),
                scope_label: Some("local-c".into()),
                failed: false,
                refreshing: false,
            },
        );

        let proj = engine.build_aggregated_tickets(&sessions, "osrs:main");
        assert_eq!(proj.tickets.len(), 3);
        assert_eq!(proj.updated_unix_ms, Some(2_000));
        assert_eq!(proj.scope_label.as_deref(), Some("3 repos"));
        let gh = proj
            .tickets
            .iter()
            .find(|t| t.stable_key == "owo-workshop/owo-core#684")
            .ok_or("missing deduped github ticket")?;
        assert_eq!(gh.title, "Cross-session tickets (fresh)");
        let gh_sids: Vec<&str> = gh.sessions.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(gh_sids, vec!["s-a-main", "s-a-sub", "s-a-wt"]);
        assert!(gh.sessions.iter().all(|s| !s.is_active));

        let local_keys: Vec<&str> = proj
            .tickets
            .iter()
            .filter(|t| t.id == "#1")
            .map(|t| t.stable_key.as_str())
            .collect();
        assert_eq!(local_keys.len(), 2);
        assert_ne!(local_keys[0], local_keys[1]);

        let shrunk: Vec<TicketSessionDescriptor> = sessions
            .into_iter()
            .filter(|s| s.session_id != "s-local-b" && s.session_id != "s-local-c")
            .collect();
        let _ = engine.sync_session_workspace_roots(&shrunk, "s-a-wt");
        let proj2 = engine.build_aggregated_tickets(&shrunk, "s-a-wt");
        assert_eq!(proj2.tickets.len(), 1);
        assert_eq!(proj2.scope_label.as_deref(), Some("owo-core"));
        assert!(proj2.tickets[0]
            .sessions
            .iter()
            .any(|s| s.session_id == "s-a-wt" && s.is_active));

        let mut poll = RemoteWorkspacePollState::default();
        let eligible = vec![
            ("s-a-wt".to_owned(), repo_a_wt.clone()),
            ("s-a-main".to_owned(), repo_a_main.clone()),
        ];
        let a1 = poll
            .next_workspace_poll_action(WorkspacePollContext {
                eligible_roots: &eligible,
                workspace_refresh: None,
                is_live_ws: true,
                auth_online: true,
                workspace_pending: false,
                now_ms: 1_000,
            })
            .ok_or("expected status poll for root 0")?;
        assert!(!a1.is_refresh);
        assert_eq!(a1.cwd, repo_a_wt.to_string_lossy());
        poll.record_workspace_poll_result(
            &a1.sid,
            &repo_a_wt,
            false,
            MULTI_ROOT_STATUS_INTERVAL,
            Some(&repo_a_wt),
            1_050,
        );

        let a2 = poll
            .next_workspace_poll_action(WorkspacePollContext {
                eligible_roots: &eligible,
                workspace_refresh: None,
                is_live_ws: true,
                auth_online: true,
                workspace_pending: false,
                now_ms: 1_100,
            })
            .ok_or("expected auto-prime refresh for root 0")?;
        assert!(a2.is_refresh);
        assert_eq!(a2.cwd, repo_a_wt.to_string_lossy());
        poll.record_auto_primed(repo_a_wt.clone(), 1_100);
        poll.record_workspace_poll_result(
            &a2.sid,
            &repo_a_wt,
            true,
            Duration::from_millis(250),
            None,
            1_120,
        );

        let a3 = poll
            .next_workspace_poll_action(WorkspacePollContext {
                eligible_roots: &eligible,
                workspace_refresh: None,
                is_live_ws: true,
                auth_online: true,
                workspace_pending: false,
                now_ms: 1_150,
            })
            .ok_or("expected read-only status poll for root 1")?;
        assert!(!a3.is_refresh);
        assert_eq!(a3.cwd, repo_a_main.to_string_lossy());
        poll.record_workspace_poll_result(
            &a3.sid,
            &repo_a_main,
            false,
            MULTI_ROOT_STATUS_INTERVAL,
            Some(&repo_a_main),
            1_180,
        );

        assert!(
            poll.next_workspace_poll_action(WorkspacePollContext {
                eligible_roots: &eligible,
                workspace_refresh: None,
                is_live_ws: true,
                auth_online: true,
                workspace_pending: false,
                now_ms: 1_200,
            })
            .is_none(),
            "must not dispatch second workspace_refresh while root 0 is refreshing"
        );

        let a4 = poll
            .next_workspace_poll_action(WorkspacePollContext {
                eligible_roots: &eligible,
                workspace_refresh: None,
                is_live_ws: true,
                auth_online: true,
                workspace_pending: false,
                now_ms: 1_400,
            })
            .ok_or("expected status poll for refreshing root 0")?;
        assert!(!a4.is_refresh);
        assert_eq!(a4.cwd, repo_a_wt.to_string_lossy());
        poll.record_workspace_poll_result(
            &a4.sid,
            &repo_a_wt,
            false,
            MULTI_ROOT_STATUS_INTERVAL,
            None,
            1_420,
        );

        let a5 = poll
            .next_workspace_poll_action(WorkspacePollContext {
                eligible_roots: &eligible,
                workspace_refresh: None,
                is_live_ws: true,
                auth_online: true,
                workspace_pending: false,
                now_ms: 1_450,
            })
            .ok_or("expected root 1 auto-prime refresh once root 0 completed")?;
        assert!(a5.is_refresh);
        assert_eq!(a5.cwd, repo_a_main.to_string_lossy());
        Ok(())
    }

    #[test]
    fn ticket_684_step4_tcc_symlink_revocation_dedup_slug_and_remote_poll_invariants(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let probe = FakeHostProbe::new();
        let fake_home = PathBuf::from("/sim/home");
        let docs_secret = fake_home.join("Documents/secret");
        let symlink_docs = PathBuf::from("/tmp/link-docs");
        let symlink_eperm = PathBuf::from("/tmp/link-eperm");
        let git_repo = PathBuf::from("/sim/work/repo-a");
        let plain_dir = PathBuf::from("/sim/work/plain");

        probe.set_env("HOME", &fake_home);
        probe.add_dir(docs_secret.join(".git"));
        probe.add_symlink(&symlink_docs, &docs_secret);
        probe.add_dir(&symlink_eperm);
        probe.set_path_error(&symlink_eperm, Some(io::ErrorKind::PermissionDenied));
        probe.add_dir(git_repo.join(".git"));
        probe.add_dir(&plain_dir);

        let clock = ManualClock::new(10_000);
        let mut engine = WorkspaceDataEngine::new(probe.clone(), clock);
        engine.set_tcc_home_override(Some(fake_home.clone()));

        let sessions = vec![
            TicketSessionDescriptor {
                session_id: "s-sym-docs".into(),
                title: "sym-docs".into(),
                name: String::new(),
                monogram: "SHE".into(),
                status: SessionStatus::Idle,
                cwd: Some(symlink_docs.clone()),
                accepts_pty_input: true,
            },
            TicketSessionDescriptor {
                session_id: "s-sym-eperm".into(),
                title: "sym-eperm".into(),
                name: String::new(),
                monogram: "SHE".into(),
                status: SessionStatus::Idle,
                cwd: Some(symlink_eperm.clone()),
                accepts_pty_input: true,
            },
            TicketSessionDescriptor {
                session_id: "s-git".into(),
                title: "repo-a".into(),
                name: String::new(),
                monogram: "CLD".into(),
                status: SessionStatus::Running,
                cwd: Some(git_repo.clone()),
                accepts_pty_input: true,
            },
            TicketSessionDescriptor {
                session_id: "s-plain".into(),
                title: "plain".into(),
                name: String::new(),
                monogram: "SHE".into(),
                status: SessionStatus::Idle,
                cwd: Some(plain_dir.clone()),
                accepts_pty_input: true,
            },
        ];

        let allowed = engine.sync_session_workspace_roots(&sessions, "s-git");
        assert_eq!(allowed, vec![git_repo.clone(), plain_dir.clone()]);
        assert_eq!(
            probe.path_probe_count(&docs_secret.join(".git")),
            0,
            "symlink to TCC-blocked Documents must never probe .git"
        );
        let sym_docs_probes_after_first = probe.path_probe_count(&symlink_docs);
        let sym_eperm_probes_after_first = probe.path_probe_count(&symlink_eperm);
        for _ in 0..5 {
            let _ = engine.sync_session_workspace_roots(&sessions, "s-git");
        }
        assert_eq!(
            probe.path_probe_count(&symlink_docs),
            sym_docs_probes_after_first,
            "steady-state ticks must not re-canonicalize negative-cached TCC symlink"
        );
        assert_eq!(
            probe.path_probe_count(&symlink_eperm),
            sym_eperm_probes_after_first,
            "steady-state ticks must not re-canonicalize EPERM path"
        );

        engine.set_tcc_dr_state(TccDrState::Stable);
        assert!(engine.unlock_tcc_scope(TccProtectedFolder::Documents));
        let allowed2 = engine.sync_session_workspace_roots(&sessions, "s-git");
        assert!(allowed2.contains(&docs_secret));
        engine.upsert_workspace_tickets(
            docs_secret.clone(),
            CachedWorkspaceTickets {
                tickets: vec![TicketEntry {
                    id: "#77".into(),
                    title: "Secret docs ticket".into(),
                    status: "open".into(),
                    repo: "OwO-Workshop/secret".into(),
                    ..TicketEntry::default()
                }],
                empty_reason: None,
                updated_unix_ms: Some(1_000),
                scope_label: Some("secret".into()),
                failed: false,
                refreshing: false,
            },
        );
        assert_eq!(
            engine.build_aggregated_tickets(&sessions, "s-git").tickets.len(),
            1
        );
        engine.tcc_gate_mut().latch_eperm(TccProtectedFolder::Documents);
        let allowed3 = engine.sync_session_workspace_roots(&sessions, "s-git");
        assert!(!allowed3.contains(&docs_secret));
        assert!(engine.session_workspace_root("s-sym-docs").is_none());
        assert!(!engine.workspace_tickets_cache().contains_key(&docs_secret));
        assert!(engine
            .build_aggregated_tickets(&sessions, "s-git")
            .tickets
            .is_empty());

        engine.upsert_workspace_tickets(
            git_repo.clone(),
            CachedWorkspaceTickets {
                tickets: vec![
                    TicketEntry {
                        id: "#42".into(),
                        title: "Slug test".into(),
                        status: "open".into(),
                        repo: "OwO-Workshop/repo-a".into(),
                        ..TicketEntry::default()
                    },
                    TicketEntry {
                        id: "##42".into(),
                        title: "Slug dup 1".into(),
                        status: "open".into(),
                        repo: "owo-workshop/repo-a".into(),
                        ..TicketEntry::default()
                    },
                    TicketEntry {
                        id: "42".into(),
                        title: "Slug dup 2".into(),
                        status: "open".into(),
                        repo: "OwO-Workshop/repo-a".into(),
                        ..TicketEntry::default()
                    },
                ],
                empty_reason: None,
                updated_unix_ms: Some(2_000),
                scope_label: Some("repo-a".into()),
                failed: false,
                refreshing: false,
            },
        );
        engine.set_workspace_tickets_status(
            plain_dir.clone(),
            false,
            false,
            Some("No git repository or local tickets in this folder.".into()),
        );
        let proj = engine.build_aggregated_tickets(&sessions, "s-plain");
        assert_eq!(proj.tickets.len(), 1, "#42, ##42, 42 must merge into one ticket");
        assert_eq!(proj.tickets[0].stable_key, "owo-workshop/repo-a#42");
        assert_eq!(
            TicketEntry {
                id: "##42".into(),
                repo: "OwO-Workshop/repo-a".into(),
                ..TicketEntry::default()
            }
            .stable_key()
            .as_ref(),
            "owo-workshop/repo-a#42"
        );
        assert_eq!(proj.scope_label.as_deref(), Some("repo-a"));

        engine.upsert_workspace_tickets(
            git_repo.clone(),
            CachedWorkspaceTickets {
                tickets: Vec::new(),
                empty_reason: Some("No open issues".into()),
                updated_unix_ms: Some(2_100),
                scope_label: Some("repo-a".into()),
                failed: false,
                refreshing: false,
            },
        );
        let proj_empty = engine.build_aggregated_tickets(&sessions, "s-plain");
        assert_eq!(proj_empty.empty_reason.as_deref(), Some("No open issues"));
        assert_eq!(proj_empty.scope_label.as_deref(), Some("repo-a"));

        let mut poll = RemoteWorkspacePollState::default();
        let eligible = vec![("s-git".to_owned(), git_repo.clone())];
        assert!(poll
            .next_workspace_poll_action(WorkspacePollContext {
                eligible_roots: &eligible,
                workspace_refresh: Some(("s-git".to_owned(), git_repo.clone())),
                is_live_ws: true,
                auth_online: true,
                workspace_pending: true,
                now_ms: 1_000,
            })
            .is_none());
        poll.rename_session("s-git", "s-git-renamed");
        let eligible_renamed = vec![("s-git-renamed".to_owned(), git_repo.clone())];
        let act = poll
            .next_workspace_poll_action(WorkspacePollContext {
                eligible_roots: &eligible_renamed,
                workspace_refresh: None,
                is_live_ws: true,
                auth_online: true,
                workspace_pending: false,
                now_ms: 1_050,
            })
            .ok_or("queued urgent refresh must survive workspace_pending")?;
        assert!(act.is_refresh && act.is_explicit);
        assert_eq!(act.sid, "s-git-renamed");

        poll.record_workspace_poll_conflict(&act.sid, &git_repo, true, 1_100);
        assert!(poll
            .next_workspace_poll_action(WorkspacePollContext {
                eligible_roots: &eligible_renamed,
                workspace_refresh: None,
                is_live_ws: true,
                auth_online: true,
                workspace_pending: false,
                now_ms: 1_300,
            })
            .is_none());
        let retry = poll
            .next_workspace_poll_action(WorkspacePollContext {
                eligible_roots: &eligible_renamed,
                workspace_refresh: None,
                is_live_ws: true,
                auth_online: true,
                workspace_pending: false,
                now_ms: 1_600,
            })
            .ok_or("explicit refresh must re-dispatch after Conflict backoff")?;
        assert!(retry.is_refresh && retry.is_explicit);

        poll.record_auto_primed(git_repo.clone(), 1_600);
        poll.record_workspace_poll_result(
            &retry.sid,
            &git_repo,
            true,
            Duration::from_millis(250),
            None,
            1_610,
        );
        poll.queue_explicit_refreshes(vec![("s-git-renamed".to_owned(), git_repo.clone())]);
        assert!(poll
            .next_workspace_poll_action(WorkspacePollContext {
                eligible_roots: &[],
                workspace_refresh: None,
                is_live_ws: true,
                auth_online: true,
                workspace_pending: false,
                now_ms: 2_000,
            })
            .is_none());
        poll.record_workspace_poll_timeout(&git_repo, true);
        poll.record_workspace_poll_result(
            "s-git-renamed",
            &git_repo,
            false,
            MULTI_ROOT_STATUS_INTERVAL,
            Some(&git_repo),
            2_010,
        );
        let after_to = poll
            .next_workspace_poll_action(WorkspacePollContext {
                eligible_roots: &eligible_renamed,
                workspace_refresh: None,
                is_live_ws: true,
                auth_online: true,
                workspace_pending: false,
                now_ms: 2_050,
            })
            .ok_or("auto-prime refresh must unblock after timeout rollback")?;
        assert!(after_to.is_refresh && !after_to.is_explicit);
        Ok(())
    }

    fn strip_rust_comments_and_strings(src: &str) -> String {
        let bytes = src.as_bytes();
        let mut out = String::with_capacity(src.len());
        let mut i = 0usize;
        let mut in_line_comment = false;
        let mut block_depth = 0usize;
        let mut in_string = false;
        let is_ident_continue = |b: u8| b.is_ascii_alphanumeric() || b == b'_';

        while i < bytes.len() {
            if in_line_comment {
                if bytes[i] == b'\n' {
                    in_line_comment = false;
                    out.push('\n');
                }
                i += 1;
                continue;
            }
            if block_depth > 0 {
                if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    block_depth += 1;
                    i += 2;
                } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    block_depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
                continue;
            }
            if in_string {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    let next_len = src[i + 1..].chars().next().map_or(1, char::len_utf8);
                    if bytes[i + 1] == b'\n' {
                        out.push('\n');
                    }
                    i += 1 + next_len;
                } else if bytes[i] == b'"' {
                    in_string = false;
                    out.push('"');
                    i += 1;
                } else {
                    let ch_len = src[i..].chars().next().map_or(1, char::len_utf8);
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += ch_len;
                }
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                in_line_comment = true;
                i += 2;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_depth = 1;
                i += 2;
                continue;
            }
            if bytes[i] == b'r' {
                let valid_prefix = if i == 0 || !is_ident_continue(bytes[i - 1]) {
                    true
                } else {
                    matches!(bytes[i - 1], b'b' | b'c')
                        && (i < 2 || !is_ident_continue(bytes[i - 2]))
                };
                if valid_prefix {
                    let mut hashes = 0usize;
                    let mut j = i + 1;
                    while j < bytes.len() && bytes[j] == b'#' {
                        hashes += 1;
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'"' {
                        out.push_str("\"\"");
                        j += 1;
                        while j < bytes.len() {
                            if bytes[j] == b'"' {
                                let mut closing = 0usize;
                                while closing < hashes
                                    && j + 1 + closing < bytes.len()
                                    && bytes[j + 1 + closing] == b'#'
                                {
                                    closing += 1;
                                }
                                if closing == hashes {
                                    j += 1 + hashes;
                                    break;
                                }
                            }
                            let ch_len = src[j..].chars().next().map_or(1, char::len_utf8);
                            if bytes[j] == b'\n' {
                                out.push('\n');
                            }
                            j += ch_len;
                        }
                        i = j;
                        continue;
                    }
                }
            }
            if bytes[i] == b'\'' && i + 1 < bytes.len() {
                if bytes[i + 1] == b'\\' {
                    let mut j = i + 2;
                    if j < bytes.len() {
                        j += src[j..].chars().next().map_or(1, char::len_utf8);
                    }
                    while j < bytes.len() && bytes[j] != b'\'' && bytes[j] != b'\n' {
                        j += src[j..].chars().next().map_or(1, char::len_utf8);
                    }
                    if j < bytes.len() && bytes[j] == b'\'' {
                        out.push_str("''");
                        i = j + 1;
                        continue;
                    }
                } else if bytes[i + 1] != b'\'' && bytes[i + 1] != b'\n' {
                    let ch_len = src[i + 1..].chars().next().map_or(1, char::len_utf8);
                    if i + 1 + ch_len < bytes.len() && bytes[i + 1 + ch_len] == b'\'' {
                        out.push_str("''");
                        i += 2 + ch_len;
                        continue;
                    }
                }
            }
            if bytes[i] == b'"' {
                in_string = true;
                out.push('"');
                i += 1;
                continue;
            }
            let ch_len = src[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&src[i..i + ch_len]);
            i += ch_len;
        }
        out
    }

    fn collapse_whitespace(src: &str) -> String {
        let mut out = String::with_capacity(src.len());
        for ch in src.chars() {
            if !ch.is_whitespace() {
                out.push(ch);
            }
        }
        out
    }

    fn has_rust_keyword(src: &str, kw: &str) -> bool {
        let bytes = src.as_bytes();
        let kw_bytes = kw.as_bytes();
        let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let mut pos = 0usize;
        while let Some(rel) = src[pos..].find(kw) {
            let start = pos + rel;
            let end = start + kw_bytes.len();
            let before_ok = start == 0 || !is_ident(bytes[start - 1]);
            let after_ok = end == bytes.len() || !is_ident(bytes[end]);
            if before_ok && after_ok {
                return true;
            }
            pos = start + 1;
        }
        false
    }

    #[test]
    fn strip_rust_comments_and_strings_handles_nested_comments_raw_strings_chars_and_lifetimes() {
        let sample = concat!(
            "fn f<'a>(c: char) -> &'a str {\n",
            "    // line comment with unsafe { std::fs::read }\n",
            "    /* outer /* nested \"comment\" unsafe{} */ still comment */\n",
            "    let q = '\"';\n",
            "    let bq = b'\"';\n",
            "    let sq = '\\'';\n",
            "    let bs = '\\\\';\n",
            "    let u = '\\u{22}';\n",
            "    let s = \"escaped \\\" quote \\\\ unsafe{}\";\n",
            "    let raw = r#\"reconcile_right_panel_tcc_state\"#;\n",
            "    let braw = br#\"remote_poll_mut\"#;\n",
            "    let craw = cr#\"Instant::now()\"#;\n",
            "    let real = project_panel(c);\n",
            "    real\n",
            "}\n",
        );
        let stripped = strip_rust_comments_and_strings(sample);
        assert!(stripped.contains("fn f<'a>(c: char) -> &'a str"));
        assert!(stripped.contains("let real = project_panel(c);"));
        assert!(!has_rust_keyword(&stripped, "unsafe"));
        assert!(!stripped.contains("std::fs"));
        assert!(!stripped.contains("reconcile_right_panel_tcc_state"));
        assert!(!stripped.contains("remote_poll_mut"));
        assert!(!stripped.contains("Instant::now"));
    }

    #[test]
    fn project_panel_and_right_panel_apply_enforce_tickets_artifacts_and_tcc_precedence(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::right_panel::RightPanelState;

        let probe = FakeHostProbe::new();
        let fake_home = PathBuf::from("/sim/home");
        let plain_dir = PathBuf::from("/sim/work/plain");
        let repo_a = PathBuf::from("/sim/work/repo-a");
        let docs_repo = fake_home.join("Documents/secret-repo");
        let dl_repo = fake_home.join("Downloads/dl-repo");

        probe.set_env("HOME", &fake_home);
        probe.set_unix_now_ms(1_750_000_000_000);
        probe.add_dir(&plain_dir);
        probe.add_dir(repo_a.join(".git"));
        probe.add_dir(docs_repo.join(".git"));
        probe.add_dir(dl_repo.join(".git"));

        let clock = ManualClock::new(20_000);
        let mut engine = WorkspaceDataEngine::new(probe.clone(), clock);
        engine.set_tcc_home_override(Some(fake_home));

        let sessions = vec![
            TicketSessionDescriptor {
                session_id: "s-plain".into(),
                title: "plain".into(),
                name: String::new(),
                monogram: "SHE".into(),
                status: SessionStatus::Running,
                cwd: Some(plain_dir.clone()),
                accepts_pty_input: true,
            },
            TicketSessionDescriptor {
                session_id: "s-repo-a".into(),
                title: "repo-a".into(),
                name: String::new(),
                monogram: "CLD".into(),
                status: SessionStatus::Idle,
                cwd: Some(repo_a.clone()),
                accepts_pty_input: true,
            },
            TicketSessionDescriptor {
                session_id: "s-docs".into(),
                title: "docs".into(),
                name: String::new(),
                monogram: "AGY".into(),
                status: SessionStatus::Idle,
                cwd: Some(docs_repo.clone()),
                accepts_pty_input: true,
            },
            TicketSessionDescriptor {
                session_id: "s-dl".into(),
                title: "downloads".into(),
                name: String::new(),
                monogram: "SHE".into(),
                status: SessionStatus::Idle,
                cwd: Some(dl_repo.clone()),
                accepts_pty_input: true,
            },
        ];

        // 1. Active plain session with TCC-paused sibling and 0 tickets:
        //    sibling card appears ONLY on `tickets_tcc_card`, never on `tcc_card` or `artifact_list_error`.
        let mut panel = RightPanelState::empty_live();
        engine.set_session_workspace_files(
            "s-plain",
            vec![ArtifactEntry {
                title: "plain-note.md".into(),
                kind: "Plan".into(),
                updated_label: "now".into(),
                preview: String::new(),
                path: Some(plain_dir.join("artifacts/plain-note.md")),
                remote_ref: None,
            }],
        );
        let proj0 = engine.project_panel(PanelProjectionRequest::authoritative(&sessions, "s-plain"));
        assert_eq!(proj0.active_tcc_card, ActiveTccCardUpdate::Replace(None));
        assert_eq!(
            proj0.sibling_tickets_tcc_card,
            Some(RightPanelTccCard {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::DrUnaudited,
                unstable_bundles: Vec::new(),
            })
        );
        assert!(proj0.artifact_list_error.is_none());
        let _ = panel.apply_workspace_projection(proj0, PanelProjectionScope::Full);
        assert!(panel.tcc_card().is_none());
        assert!(panel.tickets_tcc_card().is_some());
        assert!(panel.artifact_list_error.is_none());
        assert_eq!(panel.artifacts.len(), 1);
        assert_eq!(panel.artifacts[0].title, "plain-note.md");

        // 1b. With empty tickets, active Documents pause takes precedence over sibling Downloads pause.
        let proj_active_over_sibling =
            engine.project_panel(PanelProjectionRequest::authoritative(&sessions, "s-docs"));
        let _ = panel.apply_workspace_projection(proj_active_over_sibling, PanelProjectionScope::Full);
        assert_eq!(
            panel.tcc_card().map(|c| c.folder),
            Some(TccProtectedFolder::Documents)
        );
        assert!(
            panel.tickets_tcc_card().is_none(),
            "active TCC pause must suppress sibling Downloads card even when tickets are empty"
        );

        // Return to s-plain and open artifact preview; steady-state refresh preserves preview text.
        let _ = panel.apply_workspace_projection(
            engine.project_panel(PanelProjectionRequest::authoritative(&sessions, "s-plain")),
            PanelProjectionScope::Full,
        );
        panel.preview_artifact_idx = Some(0);
        panel.artifacts[0].preview = "loaded inline preview".into();

        // 2. Delivering tickets for sibling `repo-a` projects cross-session tickets onto `s-plain`,
        //    suppresses `tickets_tcc_card`, and preserves open artifact preview across refresh.
        let status_ok = json!({
            "refreshing": false,
            "failed": false,
            "stale": false,
            "updated_unix_ms": 1_750_000_000_000_u64,
            "tickets": [{ "number": 692, "title": "Deepen WorkspaceDataEngine", "repo": "OwO-Workshop/repo-a" }]
        });
        let outcome = engine.ingest_workspace_status(WorkspaceStatusIngestInput {
            sid: "s-repo-a",
            cwd: &repo_a,
            result: status_ok.as_object(),
            ctx: PanelProjectionContext {
                sessions: &sessions,
                active_session_id: "s-plain",
                title_revision: 0,
                prev_tickets_empty_reason: panel.tickets_empty_reason.as_deref(),
                was_showing_tcc_card: panel.is_showing_tcc_card(),
            },
        });
        assert!(outcome.accepted);
        let proj1 = outcome.projection.ok_or("expected projection")?;
        let _ = panel.apply_workspace_projection(proj1, PanelProjectionScope::Full);
        assert_eq!(panel.tickets.len(), 1);
        assert_eq!(panel.tickets[0].id, "#692");
        assert!(panel.tickets_tcc_card().is_none());
        assert_eq!(panel.artifacts.len(), 1);
        assert_eq!(panel.preview_artifact_idx, Some(0));
        assert_eq!(panel.artifacts[0].preview, "loaded inline preview");

        // 3. Switching active session to TCC-paused `s-docs` with `reset_artifact_preview: true`
        //    clears preview & resets artifacts (zero bleed), populates `tcc_card` + `artifact_list_error`.
        let mut req_docs = PanelProjectionRequest::authoritative(&sessions, "s-docs");
        req_docs.reset_artifact_preview = true;
        let proj_docs = engine.project_panel(req_docs);
        let _ = panel.apply_workspace_projection(proj_docs, PanelProjectionScope::Full);
        assert!(panel.artifacts.is_empty(), "s-plain artifacts must not bleed onto s-docs");
        assert_eq!(panel.preview_artifact_idx, None, "session switch must reset artifact preview");
        assert_eq!(
            panel.tcc_card().map(|c| (c.folder, c.reason)),
            Some((TccProtectedFolder::Documents, TccGateBlockReason::DrUnaudited))
        );
        assert!(panel.tickets_tcc_card().is_none());
        assert!(panel.artifact_list_error.is_some());
        assert_eq!(panel.tickets.len(), 1, "cross-session tickets stay visible on paused session");

        // 4. Staged active `tcc_card` (applied through `apply_workspace_projection`) survives
        //    steady-state `PreserveExisting` refresh, even with empty tickets + paused sibling.
        let _ = panel.apply_workspace_projection(
            engine.project_panel(PanelProjectionRequest::authoritative(&sessions, "s-plain")),
            PanelProjectionScope::Full,
        );
        panel.tickets.clear();
        let _ = panel.apply_workspace_projection(
            WorkspacePanelProjection::tcc_cards(
                ActiveTccCardUpdate::Replace(Some(RightPanelTccCard {
                    folder: TccProtectedFolder::Documents,
                    reason: TccGateBlockReason::DrUnstable,
                    unstable_bundles: vec!["OwO Mux".to_owned()],
                })),
                Some(RightPanelTccCard {
                    folder: TccProtectedFolder::Downloads,
                    reason: TccGateBlockReason::DrUnaudited,
                    unstable_bundles: Vec::new(),
                }),
            ),
            PanelProjectionScope::TccCardsOnly,
        );
        assert!(panel.tcc_card().is_some());
        assert!(panel.tickets_tcc_card().is_none());
        let steady = engine.project_panel(PanelProjectionRequest::steady(
            PanelProjectionContext {
                sessions: &sessions,
                active_session_id: "s-plain",
                title_revision: 0,
                prev_tickets_empty_reason: panel.tickets_empty_reason.as_deref(),
                was_showing_tcc_card: true,
            },
            false,
        ));
        assert_eq!(steady.active_tcc_card, ActiveTccCardUpdate::PreserveExisting);
        let _ = panel.apply_workspace_projection(steady, PanelProjectionScope::Full);
        assert!(panel.tcc_card().is_some(), "steady-state update must preserve staged active tcc_card");
        assert!(panel.tickets_tcc_card().is_none());

        // 5. Granting DR + Documents permission reports `newly_unlocked_folders` -> `unlock_refresh_target`
        //    and authoritatively clears `tcc_card`.
        let granted = json!({
            "items": [
                { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "granted", "dr_stable": true },
                { "bundle_id": "dev.owo.mux", "id": "documents_folder", "status": "granted", "dr_stable": true }
            ]
        });
        engine.ingest_permissions_projection(granted.as_object().ok_or("obj")?, true);
        let (_rows, unlocked) = engine.reconcile_tcc_permissions_and_pauses(Some(docs_repo.as_path()));
        assert!(unlocked.contains(&TccProtectedFolder::Documents));
        let proj_unlocked = engine.project_panel(PanelProjectionRequest {
            ctx: PanelProjectionContext {
                sessions: &sessions,
                active_session_id: "s-docs",
                title_revision: 0,
                prev_tickets_empty_reason: None,
                was_showing_tcc_card: true,
            },
            newly_unlocked_folders: Some(&unlocked),
            reconcile_active_tcc: true,
            force_fallback_empty: false,
            reset_artifact_preview: false,
        });
        assert_eq!(
            proj_unlocked.unlock_refresh_target,
            Some(("s-docs".to_owned(), docs_repo.to_string_lossy().into_owned()))
        );
        let _ = panel.apply_workspace_projection(proj_unlocked, PanelProjectionScope::Full);
        assert!(panel.tcc_card().is_none());
        assert!(panel.artifact_list_error.is_none());

        // 6. Repeated identical remote `tcc_paused: true` replies are idempotent: zero epoch bumps,
        //    zero FS re-probes on cached roots, and non-paused malformed reply still clears remote pause.
        let remote_pause = json!({
            "refreshing": false,
            "failed": false,
            "stale": true,
            "tickets": null,
            "tcc_paused": true,
            "tcc_folder": "documents_folder",
            "tcc_reason": "dr_unaudited"
        });
        let first_remote = engine.ingest_workspace_status(WorkspaceStatusIngestInput {
            sid: "s-docs",
            cwd: &docs_repo,
            result: remote_pause.as_object(),
            ctx: PanelProjectionContext::new(&sessions, "s-plain"),
        });
        assert!(first_remote.tcc_state_changed);
        let _ = engine.project_panel(PanelProjectionRequest::authoritative(&sessions, "s-plain"));
        let repo_a_probes_before = probe.path_probe_count(&repo_a);
        let second_remote = engine.ingest_workspace_status(WorkspaceStatusIngestInput {
            sid: "s-docs",
            cwd: &docs_repo,
            result: remote_pause.as_object(),
            ctx: PanelProjectionContext::new(&sessions, "s-plain"),
        });
        assert!(
            !second_remote.tcc_state_changed,
            "identical repeated remote tcc_paused reply must be idempotent"
        );
        assert_eq!(
            probe.path_probe_count(&repo_a),
            repo_a_probes_before,
            "repeated identical remote tcc_paused reply must not clear cache and re-probe open roots"
        );
        let malformed_clear = json!({
            "refreshing": false,
            "failed": false,
            "stale": false,
            "updated_unix_ms": 1_750_000_050_000_u64,
            "tickets": "not-an-array"
        });
        let cleared_out = engine.ingest_workspace_status(WorkspaceStatusIngestInput {
            sid: "s-docs",
            cwd: &docs_repo,
            result: malformed_clear.as_object(),
            ctx: PanelProjectionContext::new(&sessions, "s-docs"),
        });
        assert!(cleared_out.tcc_state_changed);
        assert!(
            cleared_out.projection.is_some(),
            "clearing remote pause with malformed tickets must still emit a clearing projection"
        );
        assert!(
            !engine.local_tcc_paused_scopes.contains_key(&TccProtectedFolder::Documents),
            "clearing remote pause when local gate is Allowed must also clear local_tcc_paused_scopes"
        );

        // 7. `apply_owner_artifacts` with `Ok(tcc_paused: true)` clears prior `list_error` so
        //    stale owner errors never resurrect once TCC clears.
        engine.set_session_artifact_error("s-docs", Some("ptyd restarting".into()));
        let paused_art = json!({
            "tcc_paused": true,
            "tcc_folder": "documents_folder",
            "tcc_reason": "dr_unaudited"
        });
        assert!(engine.apply_owner_artifacts(
            "s-docs",
            &docs_repo,
            Vec::new(),
            paused_art.as_object().ok_or("obj")?,
        ));
        assert!(
            !engine.apply_owner_artifacts(
                "s-docs",
                &docs_repo,
                Vec::new(),
                paused_art.as_object().ok_or("obj")?,
            ),
            "repeated identical paused artifact_list reply must be idempotent"
        );
        let ok_art = json!({ "tcc_paused": false });
        assert!(engine.apply_owner_artifacts(
            "s-docs",
            &docs_repo,
            Vec::new(),
            ok_art.as_object().ok_or("obj")?,
        ));
        let after_art_clear =
            engine.project_panel(PanelProjectionRequest::authoritative(&sessions, "s-docs"));
        assert_eq!(
            after_art_clear.artifact_list_error, None,
            "stale owner artifact error must not resurrect after Ok(tcc_paused: true) -> Ok(tcc_paused: false)"
        );
        Ok(())
    }

    #[test]
    fn multi_root_remote_poll_eperm_eviction_urgent_cmd_r_conflict_backoff_and_lost_reply_timeout(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::right_panel::RightPanelState;

        let probe = FakeHostProbe::new();
        let repo_a = PathBuf::from("/sim/work/repo-a");
        let repo_b = PathBuf::from("/sim/work/repo-b");
        probe.add_dir(repo_a.join(".git"));
        probe.add_dir(repo_b.join(".git"));
        probe.set_unix_now_ms(1_750_000_000_000);

        let clock = ManualClock::new(10_000);
        let mut engine = WorkspaceDataEngine::new(probe.clone(), clock.clone());
        let sessions = vec![
            TicketSessionDescriptor {
                session_id: "s-a".into(),
                title: "repo-a".into(),
                name: String::new(),
                monogram: "CLD".into(),
                status: SessionStatus::Running,
                cwd: Some(repo_a.clone()),
                accepts_pty_input: true,
            },
            TicketSessionDescriptor {
                session_id: "s-b".into(),
                title: "repo-b".into(),
                name: String::new(),
                monogram: "SHE".into(),
                status: SessionStatus::Idle,
                cwd: Some(repo_b.clone()),
                accepts_pty_input: true,
            },
        ];

        // 0. Off-lock multi-root sync planning resolves uncached roots and commits via CAS epoch.
        let (ep, uncached) =
            engine.collect_uncached_session_cwds(sessions.iter().filter_map(|s| s.cwd.as_deref()));
        assert_eq!(uncached.len(), 2);
        let resolved_off_lock = resolve_session_cwds_off_lock(&probe, engine.tcc_gate(), &uncached);
        engine.commit_resolved_session_cwds(ep, resolved_off_lock);
        let (_ep2, uncached_after) =
            engine.collect_uncached_session_cwds(sessions.iter().filter_map(|s| s.cwd.as_deref()));
        assert!(uncached_after.is_empty());

        // 1. Explicit ⌘R refresh targets active root and fans out to both sourced roots serially.
        let urgent = engine
            .plan_explicit_refresh(&sessions, "s-a")
            .ok_or("expected urgent target")?;
        assert_eq!(urgent.0, "s-a");
        assert_eq!(urgent.1, repo_a.to_string_lossy());

        let step1 = engine.plan_remote_poll_step(RemotePollStepInput {
            sessions: &sessions,
            active_session_id: "s-a",
            urgent_refresh: Some(("s-a".into(), repo_a.clone())),
            urgent_tcc_pause: None,
            refresh_all_roots: true,
            is_live_workspace: true,
            auth_online: true,
            workspace_pending: false,
        });
        let act1 = step1.action.ok_or("expected explicit refresh for repo-a")?;
        assert!(act1.is_refresh && act1.is_explicit);
        assert_eq!(act1.cwd, repo_a.to_string_lossy());

        // 2. Successful reply populates cached tickets; Conflict on repo-b backs off 500ms without
        //    wiping cached tickets or spamming retries before backoff elapses.
        let reply_a = json!({
            "refreshing": false,
            "failed": false,
            "stale": false,
            "updated_unix_ms": 1_750_000_010_000_u64,
            "tickets": [{ "number": 10, "title": "Alpha", "repo": "OwO-Workshop/repo-a" }]
        });
        let out_a = engine.on_remote_poll_reply(RemotePollReplyInput {
            sid: "s-a",
            cwd: &repo_a,
            result: reply_a.as_object().ok_or("obj")?,
            auto_prime_key: None,
            ctx: PanelProjectionContext::new(&sessions, "s-a"),
        });
        let mut panel = RightPanelState::empty_live();
        let _ = panel.apply_workspace_projection(out_a.projection.ok_or("proj")?, PanelProjectionScope::Full);
        assert_eq!(panel.tickets.len(), 1);

        clock.advance_ms(50);
        let step2 = engine.plan_remote_poll_step(RemotePollStepInput {
            sessions: &sessions,
            active_session_id: "s-a",
            urgent_refresh: None,
            urgent_tcc_pause: None,
            refresh_all_roots: false,
            is_live_workspace: true,
            auth_online: true,
            workspace_pending: false,
        });
        let act2 = step2.action.ok_or("expected queued explicit refresh for repo-b")?;
        assert!(act2.is_refresh && act2.is_explicit);
        assert_eq!(act2.cwd, repo_b.to_string_lossy());

        let conflict = engine.on_remote_poll_error(RemotePollErrorInput {
            sid: "s-b",
            cwd: &repo_b,
            is_refresh: true,
            is_explicit: true,
            is_conflict: true,
            ctx: PanelProjectionContext::new(&sessions, "s-a"),
        });
        assert!(conflict.projection.is_none(), "Conflict must not overwrite cached panel state");

        // During 500ms conflict backoff, explicit refresh for repo-b is NOT re-dispatched.
        clock.advance_ms(200);
        let during_backoff = engine.plan_remote_poll_step(RemotePollStepInput {
            sessions: &sessions,
            active_session_id: "s-a",
            urgent_refresh: None,
            urgent_tcc_pause: None,
            refresh_all_roots: false,
            is_live_workspace: true,
            auth_online: true,
            workspace_pending: false,
        });
        assert!(
            during_backoff
                .action
                .as_ref()
                .is_none_or(|a| !a.is_refresh),
            "must not re-fire refresh during Conflict backoff"
        );

        // After 500ms backoff elapses, explicit refresh for repo-b retries once.
        clock.advance_ms(350);
        let retry_step = engine.plan_remote_poll_step(RemotePollStepInput {
            sessions: &sessions,
            active_session_id: "s-a",
            urgent_refresh: None,
            urgent_tcc_pause: None,
            refresh_all_roots: false,
            is_live_workspace: true,
            auth_online: true,
            workspace_pending: false,
        });
        let retry_act = retry_step.action.ok_or("expected retry for repo-b")?;
        assert!(retry_act.is_refresh && retry_act.is_explicit);
        assert_eq!(retry_act.cwd, repo_b.to_string_lossy());

        // 3. Socket dispatch failure rolls back auto_primed and re-queues explicit refresh.
        engine.on_remote_poll_dispatch_failed("s-b".into(), repo_b.clone(), true, true);
        let redispatch = engine
            .plan_remote_poll_step(RemotePollStepInput {
                sessions: &sessions,
                active_session_id: "s-a",
                urgent_refresh: None,
                urgent_tcc_pause: None,
                refresh_all_roots: false,
                is_live_workspace: true,
                auth_online: true,
                workspace_pending: false,
            })
            .action
            .ok_or("expected re-queued explicit refresh after dispatch failure")?;
        assert!(redispatch.is_refresh && redispatch.is_explicit);

        // 4. Lost-reply timeout unlocks refreshing_root + rolls back auto_primed while preserving
        //    cached repo-a tickets without conflict storms (verified via `plan_remote_poll_step`).
        let refreshing_reply = json!({ "refreshing": true, "failed": false, "stale": true });
        let _ = engine.on_remote_poll_reply(RemotePollReplyInput {
            sid: "s-b",
            cwd: &repo_b,
            result: refreshing_reply.as_object().ok_or("obj")?,
            auto_prime_key: None,
            ctx: PanelProjectionContext::new(&sessions, "s-a"),
        });
        // While repo-b is refreshing, an urgent refresh for repo-a must NOT dispatch yet.
        let blocked_by_refresh = engine.plan_remote_poll_step(RemotePollStepInput {
            sessions: &sessions,
            active_session_id: "s-a",
            urgent_refresh: Some(("s-a".into(), repo_a.clone())),
            urgent_tcc_pause: None,
            refresh_all_roots: false,
            is_live_workspace: true,
            auth_online: true,
            workspace_pending: false,
        });
        assert!(
            blocked_by_refresh.action.as_ref().is_none_or(|a| !a.is_refresh),
            "refreshing_root must block concurrent refresh dispatch before timeout"
        );
        // Timeout clears refreshing_root AND rolls back repo-b auto_primed within the 60s window.
        engine.on_remote_poll_timeout(&repo_b, true);
        let unblocked = engine
            .plan_remote_poll_step(RemotePollStepInput {
                sessions: &sessions,
                active_session_id: "s-a",
                urgent_refresh: None,
                urgent_tcc_pause: None,
                refresh_all_roots: false,
                is_live_workspace: true,
                auth_online: true,
                workspace_pending: false,
            })
            .action
            .ok_or("queued repo-a refresh must dispatch once timeout unlocks refreshing_root")?;
        assert!(unblocked.is_refresh && unblocked.is_explicit);
        assert_eq!(unblocked.cwd, repo_a.to_string_lossy());
        // A stale status reply for repo-b within the 60s cooldown re-enqueues auto-prime refresh,
        // proving `on_remote_poll_timeout(&repo_b, true)` rolled back `auto_primed`.
        let stale_b = json!({ "refreshing": false, "failed": false, "stale": true });
        let _ = engine.on_remote_poll_reply(RemotePollReplyInput {
            sid: "s-b",
            cwd: &repo_b,
            result: stale_b.as_object().ok_or("obj")?,
            auto_prime_key: Some(&repo_b),
            ctx: PanelProjectionContext::new(&sessions, "s-a"),
        });
        let auto_prime_after_timeout = engine
            .plan_remote_poll_step(RemotePollStepInput {
                sessions: &sessions,
                active_session_id: "s-a",
                urgent_refresh: None,
                urgent_tcc_pause: None,
                refresh_all_roots: false,
                is_live_workspace: true,
                auth_online: true,
                workspace_pending: false,
            })
            .action
            .ok_or("repo-b auto-prime refresh must schedule after timeout rolled back cooldown")?;
        assert!(auto_prime_after_timeout.is_refresh && !auto_prime_after_timeout.is_explicit);
        assert_eq!(auto_prime_after_timeout.cwd, repo_b.to_string_lossy());
        let after_timeout_proj =
            engine.project_panel(PanelProjectionRequest::authoritative(&sessions, "s-a"));
        assert_eq!(
            after_timeout_proj.tickets.len(),
            1,
            "lost-reply timeout must preserve cached repo-a tickets"
        );
        assert_eq!(after_timeout_proj.tickets[0].id, "#10");

        // 5. EPERM on repo-b evicts stale repo-b tickets; clearing EPERM rebinds & recovers.
        let (p_b, _) = engine.ingest_root_tickets(RootTicketsIngestInput {
            target_sid: "s-b",
            cwd: &repo_b,
            refresh: IssuesRefresh {
                tickets: vec![TicketEntry {
                    id: "#20".into(),
                    repo: "OwO-Workshop/repo-b".into(),
                    title: "Beta".into(),
                    status: "open".into(),
                    ..TicketEntry::default()
                }],
                empty_message: String::new(),
            },
            updated_unix_ms: 1_750_000_020_000,
            failed: false,
            refreshing: false,
            ctx: PanelProjectionContext::new(&sessions, "s-a"),
        });
        assert_eq!(p_b.tickets.len(), 2);

        probe.set_path_error(&repo_b, Some(io::ErrorKind::PermissionDenied));
        let (p_evicted, _) = engine.ingest_root_tickets(RootTicketsIngestInput {
            target_sid: "s-b",
            cwd: &repo_b,
            refresh: IssuesRefresh {
                tickets: vec![TicketEntry {
                    id: "#21".into(),
                    repo: "OwO-Workshop/repo-b".into(),
                    title: "Blocked".into(),
                    status: "open".into(),
                    ..TicketEntry::default()
                }],
                empty_message: String::new(),
            },
            updated_unix_ms: 1_750_000_030_000,
            failed: false,
            refreshing: false,
            ctx: PanelProjectionContext::new(&sessions, "s-a"),
        });
        assert_eq!(
            p_evicted.tickets.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["#10"],
            "EPERM must evict stale repo-b tickets"
        );

        probe.set_path_error(&repo_b, None);
        let (p_recovered, _) = engine.ingest_root_tickets(RootTicketsIngestInput {
            target_sid: "s-b",
            cwd: &repo_b,
            refresh: IssuesRefresh {
                tickets: vec![TicketEntry {
                    id: "#22".into(),
                    repo: "OwO-Workshop/repo-b".into(),
                    title: "Recovered".into(),
                    status: "open".into(),
                    ..TicketEntry::default()
                }],
                empty_message: String::new(),
            },
            updated_unix_ms: 1_750_000_040_000,
            failed: false,
            refreshing: false,
            ctx: PanelProjectionContext::new(&sessions, "s-a"),
        });
        assert_eq!(
            p_recovered.tickets.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["#10", "#22"],
            "clearing EPERM must rebind repo-b and restore tickets"
        );
        Ok(())
    }

    #[test]
    fn workspace_data_engine_owns_projection_polling_and_tcc_reconciliation(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (wde_raw, _) = include_str!("workspace_data_engine.rs")
            .split_once("\n#[cfg(test)]\n")
            .ok_or("workspace_data_engine.rs missing #[cfg(test)] boundary")?;
        let (rb_raw, _) = include_str!("runtime_bridge.rs")
            .split_once("\n#[cfg(test)]\nmod tests")
            .ok_or("runtime_bridge.rs missing #[cfg(test)] mod tests boundary")?;
        let (rp_raw, _) = include_str!("right_panel.rs")
            .split_once("\n#[cfg(test)]\nmod tests")
            .ok_or("right_panel.rs missing #[cfg(test)] mod tests boundary")?;
        let (sh_raw, _) = include_str!("shell.rs")
            .split_once("\n#[cfg(test)]\n")
            .ok_or("shell.rs missing #[cfg(test)] boundary")?;

        let wde_code = strip_rust_comments_and_strings(wde_raw);
        let rb_code = strip_rust_comments_and_strings(rb_raw);
        let rp_code = strip_rust_comments_and_strings(rp_raw);
        let sh_code = strip_rust_comments_and_strings(sh_raw);

        let wde_compact = collapse_whitespace(&wde_code);
        let rb_compact = collapse_whitespace(&rb_code);
        let rp_compact = collapse_whitespace(&rp_code);
        let sh_compact = collapse_whitespace(&sh_code);

        // (a) Production projection API has live production callers; dead snapshot_for_panel is gone;
        //     RightPanelState::tcc_card & tickets_tcc_card are private behind apply_workspace_projection.
        assert!(
            wde_compact.contains("pubfnproject_panel("),
            "WorkspaceDataEngine must expose live production project_panel interface"
        );
        assert!(
            rp_compact.contains("pubfnapply_workspace_projection("),
            "RightPanelState must expose single apply_workspace_projection setter"
        );
        assert!(
            !rp_compact.contains("pubtcc_card:") && !rp_compact.contains("pubtickets_tcc_card:"),
            "RightPanelState::tcc_card and tickets_tcc_card must stay private"
        );
        assert!(
            rb_compact.contains(".project_panel(") && rb_compact.contains("rp.apply_workspace_projection("),
            "runtime_bridge.rs must invoke WorkspaceDataEngine::project_panel and RightPanelState::apply_workspace_projection in production"
        );
        assert!(
            !wde_code.contains("snapshot_for_panel") && !wde_code.contains("WorkspacePanelSnapshot"),
            "dead snapshot_for_panel / WorkspacePanelSnapshot must stay deleted"
        );

        // (b) runtime_bridge.rs and shell.rs have zero direct .tcc_card / .tickets_tcc_card
        //     field mutations, zero remote_poll_mut reach-throughs, and zero duplicate helpers.
        for (file, compact) in [("runtime_bridge.rs", &rb_compact), ("shell.rs", &sh_compact)] {
            for forbidden in [".tcc_card=", ".tickets_tcc_card=", ".tcc_card.", ".tickets_tcc_card."] {
                assert!(
                    !compact.contains(forbidden),
                    "{file} production code must not access raw tcc_card fields (`{forbidden}`)"
                );
            }
        }
        for forbidden in [
            "remote_poll_mut",
            "reconcile_right_panel_tcc_state",
            "reconcile_sibling_tickets_tcc_card",
            "reproject_aggregated_tickets_with_descriptors",
            "ticket_session_descriptors",
            "eligible_ticket_poll_roots",
            "apply_root_tickets_update",
            "fnauto_prime_candidate_key(",
        ] {
            assert!(
                !rb_compact.contains(forbidden),
                "runtime_bridge.rs production code must not contain `{forbidden}`"
            );
        }

        // (c) workspace_data_engine.rs preserves strict zero OS I/O, unsafe, wall clock, or #[allow].
        let forbidden_instant = concat!("Instant", "::now");
        let forbidden_sys_time = concat!("SystemTime", "::now");
        let forbidden_fs = concat!("std::", "fs");
        let forbidden_cmd = concat!("Command", "::new");
        let forbidden_proc_cmd = concat!("std::process::", "Command");
        let forbidden_allow = concat!("#[", "allow(");
        let forbidden_inner_allow = concat!("#![", "allow(");
        assert!(
            !has_rust_keyword(&wde_code, "unsafe"),
            "workspace_data_engine.rs production code must contain zero unsafe blocks"
        );
        for (needle, reason) in [
            (forbidden_instant, "wall clock Instant::now"),
            ("std::time::Instant", "wall clock std::time::Instant"),
            (forbidden_sys_time, "wall clock SystemTime::now"),
            ("std::time::SystemTime", "wall clock std::time::SystemTime"),
            (forbidden_fs, "direct std::fs OS I/O"),
            (forbidden_cmd, "direct Command::new subprocess"),
            (forbidden_proc_cmd, "direct std::process::Command"),
            (forbidden_allow, "#[allow(...)] suppression"),
            (forbidden_inner_allow, "#![allow(...)] suppression"),
            ("allow(", "attribute allow(...) suppression"),
        ] {
            assert!(
                !wde_compact.contains(needle),
                "workspace_data_engine.rs production code must contain zero {reason}"
            );
        }
        Ok(())
    }
}
