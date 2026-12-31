//! `Clock`-driven workspace telemetry, caches, and TCC scope-gate engine (`#604`).
//!
//! Encapsulates all workspace/host telemetry state previously scattered across `MuxRuntime`
//! (27 fields) and `ConnectedSessionState` (6 `workspace_*` fields) behind one cohesive module
//! parameterized by [`HostProbePort`] and [`Clock`]:
//! - Host metrics (`CpuSample`, `MemorySample`, `VolumesSample`) and `DaemonProcessSampler`
//! - Synchronous [`WorkspaceDataEngine::tick`] plus optional background [`LiveDataPoller`]
//!   preserving `#596`'s `0.0%` idle Condvar pause gate
//! - Per-session ticket/artifact caches and pulled artifact paths (zero cross-session leakage)
//! - Fleet auth providers (`cli_auth_providers`, `authd_providers`, `authd_online`)
//! - `#586`/`#597` TCC scope gating (`TccDrState`, local vs. remote pauses, partial audit merge)
//! - Remote `auth.workspace_status` / `workspace_refresh` debounce & auto-prime state

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use owo_ctl::{
    is_permission_denied_io_error, ArtifactRef, Clock, TccDrState, TccGateBlockReason,
    TccGateDecision, TccProtectedFolder, TccScopeGate, UptimeClock,
};
use serde_json::{Map, Value};

use crate::host_probe::{HostProbePort, LiveMacOsHostProbe};
use crate::left_rail::SessionStatus;
use crate::live_data::{
    artifact_entry_from_ref, extract_repo_from_github_url, is_placeholder_cwd,
    map_service_health_to_daemons_with_sampler, merge_artifacts, merge_auth_providers, merge_permission_health_rows, parse_auth_permissions_local,
    reconcile_daemon_versions, reconcile_mux_tcc_revocations, resolve_workspace_root_with_probe,
    sync_tcc_gate_from_permissions, validate_github_repo_slug,
    workspace_has_ticket_source_with_probe, workspace_name_from_cwd, ComponentHealthMeta,
    DaemonProcessSampler, LiveDataPoller, LiveDataUpdate, LivePollInputs, LivePollSchedule,
    LivePollerInit, LiveWakeCallback, SessionPollTarget, SystemMetricsSnapshot,
    DEFAULT_ARTIFACTS_DIR, DEFAULT_MAX_ARTIFACTS, SYSTEM_METRICS_INTERVAL,
};
use crate::monitor_wire::{DaemonHealthRow, MuxTccProbeEntry, PermissionHealthRow};
use crate::right_panel::{ArtifactEntry, TicketEntry, TicketSessionRef};
use crate::session_ledger::is_workspace_uri;
use crate::top_bar::AuthProviderSummary;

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

/// Lightweight open-session snapshot passed into [`WorkspaceDataEngine::build_aggregated_tickets`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketSessionDescriptor {
    /// Stable left-rail session ID.
    pub session_id: String,
    /// Display title of the session from the left rail.
    pub title: String,
    /// Compact 3-character uppercase monogram (`SHE`, `CLD`, `AGY`, etc.).
    pub monogram: String,
    /// Current session execution status driving the fold-down status pip color.
    pub status: SessionStatus,
    /// Raw working directory path (or workspace URI) owned by this session, if any.
    pub cwd: Option<PathBuf>,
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

/// Cached per-session artifacts merging owner `ptyd.artifact_list`, workspace files, and live
/// `owod` `ArtifactRef` state/events.
#[derive(Debug, Clone, Default)]
pub struct CachedSessionArtifacts {
    pub owner_files: Vec<ArtifactEntry>,
    pub workspace_files: Vec<ArtifactEntry>,
    pub live_state_artifacts: BTreeMap<String, Vec<(ArtifactRef, u64)>>,
    pub live_event_artifacts: Vec<(ArtifactRef, u64)>,
}

/// Read-only panel projection returned by [`WorkspaceDataEngine::snapshot_for_panel`].
#[derive(Debug, Clone)]
pub struct WorkspacePanelSnapshot {
    pub session_id: String,
    pub cwd: PathBuf,
    pub tickets: Vec<TicketEntry>,
    pub tickets_empty_reason: Option<String>,
    pub tickets_updated_unix_ms: Option<u64>,
    pub scope_label: Option<String>,
    pub artifacts: Vec<ArtifactEntry>,
    pub tcc_paused: Option<(TccProtectedFolder, TccGateBlockReason)>,
    pub dr_state: TccDrState,
}

/// Cooldown between automatic `auth.workspace_refresh` primes per canonical repo root.
pub(crate) const WORKSPACE_AUTO_PRIME_COOLDOWN: Duration = Duration::from_secs(60);

/// Pure in-memory dispatch plan emitted by [`RemoteWorkspacePollState::next_workspace_poll_action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspacePollAction {
    pub sid: String,
    pub cwd: String,
    pub is_refresh: bool,
    pub is_explicit: bool,
}

/// Remote `auth.workspace_status` / `workspace_refresh` multi-root serial poll & auto-prime state
/// owned by [`WorkspaceDataEngine`] (`#604`, `#684`).
#[derive(Debug, Clone, Default)]
pub struct RemoteWorkspacePollState {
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
pub(crate) struct WorkspacePollContext<'a> {
    /// Unique TCC-allowed `(representative_sid, root)` pairs in priority order (active root first).
    pub eligible_roots: &'a [(String, PathBuf)],
    /// Optional urgent single-root explicit refresh (e.g. post-TCC unlock or single-root `⌘R`).
    pub workspace_refresh: Option<(String, PathBuf)>,
    pub is_live_ws: bool,
    pub auth_online: bool,
    pub workspace_pending: bool,
    pub now_ms: u64,
}

impl RemoteWorkspacePollState {
    /// Resets per-connection poll timers and deduplication keys upon a fresh `owod` connection.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Clears cached auto-prime timestamps and forces immediate polls on next bridge tick.
    pub fn invalidate_for_refresh(&mut self) {
        self.auto_primed.clear();
        self.last_poll_ms_by_root.clear();
        self.delay_by_root.clear();
        self.refreshing_root = None;
    }

    /// Clears paused-banner dedup and immediate poll timers after a successful TCC unlock.
    pub fn clear_tcc_pause(&mut self) {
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

/// Single `Clock`-driven owner for workspace telemetry, caches, auth providers, TCC scope gating,
/// and background polling (`#604`).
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

    /// Invalidates cached `has_ticket_source` and root-resolution entries so an explicit refresh
    /// picks up newly initialized git repositories or local ticket trackers.
    pub(crate) fn invalidate_root_resolution_cache(&mut self) {
        self.root_resolution_cache.clear();
        self.root_has_ticket_source.clear();
        self.ticket_cache_revision = self.ticket_cache_revision.wrapping_add(1);
    }

    /// Monotonic revision bumped whenever cached tickets, session root mappings, or TCC state
    /// change so steady-state 120 Hz UI ticks can skip redundant reprojection and FS probes.
    #[must_use]
    pub(crate) fn ticket_cache_revision(&self) -> u64 {
        self.ticket_cache_revision
    }

    /// Returns the cached `has_ticket_source` classification for `root` without FS I/O.
    #[must_use]
    pub(crate) fn cached_root_has_ticket_source(&self, root: &Path) -> bool {
        self.root_has_ticket_source
            .get(root)
            .copied()
            .unwrap_or(false)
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

    /// Evicts any cached root and session mapping for `raw_cwd` after a live `EPERM` or TCC block
    /// so stale pre-revocation tickets never linger in the panel projection.
    pub(crate) fn evict_blocked_workspace_path(&mut self, raw_cwd: &Path) {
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

    /// Re-binds live sessions referencing `raw_cwd` to a freshly resolved allowed `root` after
    /// transient `EPERM` clears so subsequent `sync_session_workspace_roots` retains the root.
    pub(crate) fn bind_resolved_session_root(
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

    /// Updates status metadata (`failed`, `refreshing`, `empty_reason`) for `root` without wiping
    /// previously cached tickets.
    pub(crate) fn set_workspace_tickets_status(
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
        (perms, newly_unlocked_folders)
    }

    /// Explicitly unlocks a paused TCC folder scope (only when `dr_stable == true`),
    /// propagating the reset to any running background poller and queuing an immediate refresh.
    pub fn unlock_tcc_scope(&mut self, folder: TccProtectedFolder) -> bool {
        let unlocked = self.tcc_gate.unlock_scope(folder);
        if unlocked {
            self.local_tcc_paused_scopes.remove(&folder);
            self.remote_tcc_paused_scopes.remove(&folder);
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

    /// Builds a read-only [`WorkspacePanelSnapshot`] for `session_id` without exposing internal
    /// cache or TCC fields.
    #[must_use]
    pub fn snapshot_for_panel(&self, session_id: &str) -> WorkspacePanelSnapshot {
        let cwd = if self.active_right_panel_session_id == session_id {
            self.active_right_panel_cwd.clone()
        } else {
            self.session_raw_cwds
                .get(session_id)
                .or_else(|| self.session_workspace_roots.get(session_id))
                .cloned()
                .unwrap_or_default()
        };
        let (tickets, tickets_empty_reason, tickets_updated_unix_ms, scope_label) = self
            .session_workspace_roots
            .get(session_id)
            .and_then(|root| self.workspace_tickets_cache.get(root))
            .map_or_else(
                || (Vec::new(), None, None, None),
                |c| {
                    (
                        c.tickets.clone(),
                        c.empty_reason.clone(),
                        c.updated_unix_ms,
                        c.scope_label.clone(),
                    )
                },
            );
        let artifacts = self.merged_artifacts_for_session(session_id);
        let tcc_paused = self.effective_tcc_pause_for_path(&cwd);
        WorkspacePanelSnapshot {
            session_id: session_id.to_owned(),
            cwd,
            tickets,
            tickets_empty_reason,
            tickets_updated_unix_ms,
            scope_label,
            artifacts,
            tcc_paused,
            dr_state: self.tcc_gate.dr_state(),
        }
    }

    /// Computes merged artifacts for `session_id` (live `ArtifactRef`s + owner/workspace files).
    #[must_use]
    pub(crate) fn merged_artifacts_for_session(&self, session_id: &str) -> Vec<ArtifactEntry> {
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

    /// Returns the effective TCC pause for `cwd`, checking local [`TccScopeGate`] first and
    /// falling back to peer-daemon (`owo-authd`/`owo-ptyd`) reported pauses (`#597`).
    #[must_use]
    pub(crate) fn effective_tcc_pause_for_path(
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

    /// Returns `true` when `cwd` has a local or git ticket source (probed through [`Self::probe`]).
    #[must_use]
    pub(crate) fn workspace_has_ticket_source(&self, cwd: &Path) -> bool {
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

    pub(crate) fn artifacts_cache_mut(&mut self) -> &mut HashMap<String, CachedSessionArtifacts> {
        &mut self.session_artifacts_cache
    }

    pub(crate) fn pulled_artifact_paths_mut(&mut self) -> &mut HashMap<String, PathBuf> {
        &mut self.pulled_artifact_paths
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

    pub(crate) fn auth_permissions_local_mut(&mut self) -> &mut Vec<PermissionHealthRow> {
        &mut self.auth_permissions_local
    }

    pub(crate) fn auth_permissions_local_received(&self) -> bool {
        self.auth_permissions_local_received
    }

    pub(crate) fn set_auth_permissions_local_received(&mut self, received: bool) {
        self.auth_permissions_local_received = received;
    }

    pub(crate) fn auto_perm_audit_fallback(&self) -> bool {
        self.auto_perm_audit_fallback
    }

    pub(crate) fn set_auto_perm_audit_fallback(&mut self, enabled: bool) {
        self.auto_perm_audit_fallback = enabled;
    }

    pub(crate) fn tcc_gate_mut(&mut self) -> &mut TccScopeGate {
        self.bump_tcc_gate_epoch();
        &mut self.tcc_gate
    }

    pub(crate) fn local_tcc_paused_scopes_mut(
        &mut self,
    ) -> &mut BTreeMap<TccProtectedFolder, TccGateBlockReason> {
        self.bump_tcc_gate_epoch();
        &mut self.local_tcc_paused_scopes
    }

    pub(crate) fn remote_tcc_paused_scopes_mut(
        &mut self,
    ) -> &mut BTreeMap<TccProtectedFolder, TccGateBlockReason> {
        self.bump_tcc_gate_epoch();
        &mut self.remote_tcc_paused_scopes
    }

    pub(crate) fn ptyd_session_targets(&self) -> &[SessionPollTarget] {
        &self.ptyd_session_targets
    }

    pub(crate) fn probed_set_cwds_mut(&mut self) -> &mut HashMap<String, String> {
        &mut self.probed_set_cwds
    }

    pub(crate) fn remote_poll_mut(&mut self) -> &mut RemoteWorkspacePollState {
        &mut self.remote_poll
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
        let snap_beta = engine.snapshot_for_panel("sess-beta");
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
        engine.set_active_workspace("sess-alpha", docs_repo.clone());
        assert!(engine.tick() >= 1);
        let snap_alpha_paused = engine.snapshot_for_panel("sess-alpha");
        assert_eq!(
            snap_alpha_paused.tcc_paused,
            Some((
                TccProtectedFolder::Documents,
                TccGateBlockReason::DrUnaudited
            ))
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
        let snap_alpha_live = engine.snapshot_for_panel("sess-alpha");
        assert_eq!(snap_alpha_live.tcc_paused, None);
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
        engine.set_active_workspace("sess-gh", gh_repo);
        let _ = engine.tick();
        let snap = engine.snapshot_for_panel("sess-gh");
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

        // 2. Switching CWD for the same session invalidates stale tickets in snapshot_for_panel.
        let dir_a = PathBuf::from("/sim/work/a");
        let dir_b = PathBuf::from("/sim/work/b");
        probe.add_file(
            dir_a.join("docs/agents/issue-tracker.md"),
            "- [ ] #11 Dir A\n",
            1_700_000_000,
        );
        probe.add_dir(&dir_b);
        let mut sync_engine = WorkspaceDataEngine::new(probe.clone(), ManualClock::new(10_000));
        sync_engine.set_active_workspace("local-1", dir_a);
        let _ = sync_engine.tick();
        assert_eq!(sync_engine.snapshot_for_panel("local-1").tickets.len(), 1);
        sync_engine.set_active_workspace("local-1", dir_b.clone());
        let snap_b = sync_engine.snapshot_for_panel("local-1");
        assert_eq!(snap_b.cwd, dir_b);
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
    fn workspace_data_engine_prod_has_zero_os_io_unsafe_or_wall_clock() {
        let src = include_str!("workspace_data_engine.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        let forbidden_instant = concat!("Instant", "::now(");
        let forbidden_fs = concat!("std::", "fs::");
        let forbidden_cmd = concat!("Command", "::new");
        let forbidden_allow = concat!("#[", "allow(");
        assert!(
            !prod.contains(forbidden_instant),
            "workspace_data_engine.rs production code must route time through Clock"
        );
        assert!(
            !prod.contains(forbidden_fs),
            "workspace_data_engine.rs production code must route filesystem reads through HostProbePort"
        );
        assert!(
            !prod.contains(forbidden_cmd),
            "workspace_data_engine.rs production code must route CLI probes through HostProbePort"
        );
        assert!(
            !prod.contains("unsafe "),
            "workspace_data_engine.rs production code must contain zero unsafe blocks"
        );
        assert!(
            !prod.contains(forbidden_allow),
            "workspace_data_engine.rs production code must contain zero #[allow(...)] suppressions"
        );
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
                monogram: "SHE".into(),
                status: SessionStatus::Idle,
                cwd: Some(docs_repo.clone()),
            },
            TicketSessionDescriptor {
                session_id: "s-a-main".into(),
                title: "core-main".into(),
                monogram: "CLD".into(),
                status: SessionStatus::Running,
                cwd: Some(repo_a_main.clone()),
            },
            TicketSessionDescriptor {
                session_id: "s-a-sub".into(),
                title: "core-sub".into(),
                monogram: "AGY".into(),
                status: SessionStatus::Thinking,
                cwd: Some(repo_a_sub.clone()),
            },
            TicketSessionDescriptor {
                session_id: "s-a-wt".into(),
                title: "core-wt".into(),
                monogram: "SHE".into(),
                status: SessionStatus::NeedsAttention,
                cwd: Some(repo_a_wt.clone()),
            },
            TicketSessionDescriptor {
                session_id: "s-local-b".into(),
                title: "local-b".into(),
                monogram: "SHE".into(),
                status: SessionStatus::Idle,
                cwd: Some(local_b.clone()),
            },
            TicketSessionDescriptor {
                session_id: "s-local-c".into(),
                title: "local-c".into(),
                monogram: "SHE".into(),
                status: SessionStatus::Idle,
                cwd: Some(local_c.clone()),
            },
            TicketSessionDescriptor {
                session_id: "osrs:main".into(),
                title: "OSRS".into(),
                monogram: "OSR".into(),
                status: SessionStatus::Running,
                cwd: None,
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
                monogram: "SHE".into(),
                status: SessionStatus::Idle,
                cwd: Some(symlink_docs.clone()),
            },
            TicketSessionDescriptor {
                session_id: "s-sym-eperm".into(),
                title: "sym-eperm".into(),
                monogram: "SHE".into(),
                status: SessionStatus::Idle,
                cwd: Some(symlink_eperm.clone()),
            },
            TicketSessionDescriptor {
                session_id: "s-git".into(),
                title: "repo-a".into(),
                monogram: "CLD".into(),
                status: SessionStatus::Running,
                cwd: Some(git_repo.clone()),
            },
            TicketSessionDescriptor {
                session_id: "s-plain".into(),
                title: "plain".into(),
                monogram: "SHE".into(),
                status: SessionStatus::Idle,
                cwd: Some(plain_dir.clone()),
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
}
