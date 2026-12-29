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
    ArtifactRef, Clock, TccDrState, TccGateBlockReason, TccGateDecision, TccProtectedFolder,
    TccScopeGate, UptimeClock,
};
use serde_json::{Map, Value};

use crate::host_probe::{HostProbePort, LiveMacOsHostProbe};
use crate::live_data::{
    artifact_entry_from_ref, map_service_health_to_daemons_with_sampler, merge_artifacts,
    merge_auth_providers, merge_permission_health_rows, parse_auth_permissions_local,
    reconcile_daemon_versions, reconcile_mux_tcc_revocations, sync_tcc_gate_from_permissions,
    workspace_has_ticket_source_with_probe, ComponentHealthMeta, DaemonProcessSampler,
    LiveDataPoller, LiveDataUpdate, LivePollInputs, LivePollSchedule, LivePollerInit,
    LiveWakeCallback, SessionPollTarget, SystemMetricsSnapshot, DEFAULT_ARTIFACTS_DIR,
    DEFAULT_MAX_ARTIFACTS, GITHUB_ISSUES_INTERVAL, SYSTEM_METRICS_INTERVAL,
};
use crate::monitor_wire::{DaemonHealthRow, MuxTccProbeEntry, PermissionHealthRow};
use crate::right_panel::{ArtifactEntry, TicketEntry};
use crate::top_bar::AuthProviderSummary;

/// Injectable single-directory TCC probe used by explicit `Unlock` flows (overridable in tests).
pub type TccFolderProbe = Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>;

/// Injectable process-CWD probe override (defaults to [`HostProbePort::probe_process_cwd`]).
pub type ProcessCwdProbe = Arc<dyn Fn(u32) -> Option<PathBuf> + Send + Sync>;

/// Cached workspace tickets scoped to a single session and canonical directory.
#[derive(Debug, Clone)]
pub struct CachedSessionTickets {
    pub cwd: PathBuf,
    pub tickets: Vec<TicketEntry>,
    pub empty_reason: Option<String>,
    pub updated_unix_ms: Option<u64>,
    pub scope_label: Option<String>,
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
}

/// Remote `auth.workspace_status` / `workspace_refresh` poll & auto-prime state owned by
/// [`WorkspaceDataEngine`] (formerly 6 scattered fields on `ConnectedSessionState`).
#[derive(Debug, Clone)]
pub struct RemoteWorkspacePollState {
    last_poll_ms: Option<u64>,
    target: Option<(String, String)>,
    delay: Duration,
    auto_prime: Option<(String, String)>,
    auto_primed: HashMap<PathBuf, u64>,
    tcc_paused_key: Option<(String, String, TccProtectedFolder, TccGateBlockReason)>,
}

impl Default for RemoteWorkspacePollState {
    fn default() -> Self {
        Self {
            last_poll_ms: None,
            target: None,
            delay: GITHUB_ISSUES_INTERVAL,
            auto_prime: None,
            auto_primed: HashMap::new(),
            tcc_paused_key: None,
        }
    }
}

/// Inputs for [`RemoteWorkspacePollState::next_workspace_poll_action`].
pub(crate) struct WorkspacePollContext<'a> {
    pub active_ui_id: &'a str,
    pub effective_ws_cwd: &'a str,
    pub workspace_refresh: Option<(String, String)>,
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

    /// Clears cached auto-prime timestamps and forces an immediate poll on next bridge tick.
    pub fn invalidate_for_refresh(&mut self) {
        self.auto_primed.clear();
        self.last_poll_ms = None;
    }

    /// Clears paused-banner dedup and immediate poll timer after a successful TCC unlock.
    pub fn clear_tcc_pause(&mut self) {
        self.tcc_paused_key = None;
        self.last_poll_ms = None;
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

    /// Pure in-memory decision for the next remote `auth.workspace_status`/`workspace_refresh` RPC.
    /// Does zero filesystem I/O so it is safe to run under `Mutex<MuxRuntime>`.
    pub(crate) fn next_workspace_poll_action(
        &mut self,
        ctx: WorkspacePollContext<'_>,
    ) -> Option<WorkspacePollAction> {
        self.tcc_paused_key = None;
        let auto_prime = if ctx.auth_online && !ctx.workspace_pending {
            self.auto_prime
                .take()
                .filter(|(sid, cwd)| sid == ctx.active_ui_id && cwd == ctx.effective_ws_cwd)
        } else {
            None
        };
        let refresh_req = ctx.workspace_refresh.or(auto_prime);
        let changed = self
            .target
            .as_ref()
            .is_none_or(|(sid, cwd)| sid != ctx.active_ui_id || cwd != ctx.effective_ws_cwd);
        let delay_ms = u64::try_from(self.delay.as_millis()).unwrap_or(u64::MAX);
        let due = ctx.is_live_ws
            && (refresh_req.is_some()
                || (ctx.auth_online
                    && !ctx.workspace_pending
                    && (changed
                        || self
                            .last_poll_ms
                            .is_none_or(|t| ctx.now_ms.saturating_sub(t) >= delay_ms))));
        if !due {
            return None;
        }
        let is_refresh = refresh_req.is_some();
        let (sid, cwd) = refresh_req
            .unwrap_or_else(|| (ctx.active_ui_id.to_owned(), ctx.effective_ws_cwd.to_owned()));
        self.target = Some((sid.clone(), cwd.clone()));
        self.last_poll_ms = Some(ctx.now_ms);
        Some(WorkspacePollAction {
            sid,
            cwd,
            is_refresh,
        })
    }

    /// Records a dispatched `workspace_refresh` canonical key in the bounded auto-prime cooldown map.
    pub(crate) fn record_auto_primed(&mut self, canonical_key: PathBuf, now_ms: u64) {
        let cooldown_ms =
            u64::try_from(WORKSPACE_AUTO_PRIME_COOLDOWN.as_millis()).unwrap_or(u64::MAX);
        if self.auto_primed.len() >= 64 {
            self.auto_primed
                .retain(|_, t| now_ms.saturating_sub(*t) < cooldown_ms);
        }
        self.auto_primed.insert(canonical_key, now_ms);
    }

    /// Removes a canonical key from `auto_primed` when dispatch fails or hits `Conflict`.
    pub(crate) fn rollback_auto_primed(&mut self, canonical_key: &Path) {
        self.auto_primed.remove(canonical_key);
    }

    /// Applies a `workspace_status`/`workspace_refresh` reply: updates poll delay and queues
    /// `auto_prime` when `auto_prime_canonical_key` is outside cooldown.
    pub(crate) fn record_workspace_poll_result(
        &mut self,
        sid: &str,
        cwd: &str,
        next_delay: Duration,
        auto_prime_canonical_key: Option<&Path>,
        now_ms: u64,
    ) {
        self.delay = next_delay;
        if let Some(key) = auto_prime_canonical_key {
            let cooldown_ms =
                u64::try_from(WORKSPACE_AUTO_PRIME_COOLDOWN.as_millis()).unwrap_or(u64::MAX);
            let eligible = self
                .auto_primed
                .get(key)
                .is_none_or(|last| now_ms.saturating_sub(*last) >= cooldown_ms);
            if eligible {
                self.auto_prime = Some((sid.to_owned(), cwd.to_owned()));
            }
        }
    }

    /// Handles `Conflict` on a refresh RPC: clears `canonical_key` from cooldown and backs off 500ms.
    pub(crate) fn record_workspace_poll_conflict(&mut self, canonical_key: &Path) {
        self.auto_primed.remove(canonical_key);
        self.delay = Duration::from_millis(500);
    }

    /// Handles non-conflict workspace RPC errors: resets cadence to [`GITHUB_ISSUES_INTERVAL`].
    pub(crate) fn record_workspace_poll_error(&mut self) {
        self.delay = GITHUB_ISSUES_INTERVAL;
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
    last_valid_pty_workspace_cwd: Option<PathBuf>,
    session_tickets_cache: HashMap<String, CachedSessionTickets>,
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
            last_valid_pty_workspace_cwd: None,
            session_tickets_cache: HashMap::new(),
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

    /// Updates the active workspace `(session_id, cwd)`, invalidating stale cached tickets when
    /// the same session switches directories, and notifies any running background poller.
    pub fn set_active_workspace(&mut self, session_id: impl Into<String>, cwd: PathBuf) {
        let sid = session_id.into();
        let same_session_cwd_changed =
            self.active_right_panel_session_id == sid && self.active_right_panel_cwd != cwd;
        let changed =
            self.active_right_panel_session_id != sid || self.active_right_panel_cwd != cwd;
        if same_session_cwd_changed
            && self
                .session_tickets_cache
                .get(&sid)
                .is_some_and(|c| c.cwd != cwd)
        {
            self.session_tickets_cache.remove(&sid);
        }
        self.active_right_panel_session_id = sid.clone();
        self.active_right_panel_cwd = cwd.clone();
        if changed {
            if let Some(ref poller) = self.live_poller {
                poller.set_active_workspace(sid, cwd);
            }
        }
    }

    /// Updates only the right-panel scope tracking fields without forwarding to `LiveDataPoller`
    /// (used for `ExternalApp` sessions without a repo so background scans do not overwrite
    /// `EXTERNAL_APP_NO_REPO_TICKETS_MSG`).
    pub(crate) fn set_active_panel_scope_only(
        &mut self,
        session_id: impl Into<String>,
        cwd: PathBuf,
    ) {
        let sid = session_id.into();
        if self.active_right_panel_session_id == sid
            && self.active_right_panel_cwd != cwd
            && self
                .session_tickets_cache
                .get(&sid)
                .is_some_and(|c| c.cwd != cwd)
        {
            self.session_tickets_cache.remove(&sid);
        }
        self.active_right_panel_session_id = sid;
        self.active_right_panel_cwd = cwd;
        if let Some(ref poller) = self.live_poller {
            poller.clear_active_workspace();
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
        if let Some(ref poller) = self.live_poller {
            poller.set_tcc_home_override(home);
        }
    }

    /// Updates tri-state DR status on the engine's [`TccScopeGate`] and background poller.
    pub fn set_tcc_dr_state(&mut self, dr_state: TccDrState) {
        self.tcc_gate.set_dr_state(dr_state);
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
        self.tcc_gate.gate_path(path)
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
        let mut perms = merge_permission_health_rows(&self.auth_permissions_local, &service_rows);
        sync_tcc_gate_from_permissions(&mut self.tcc_gate, &perms);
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
            self.force_next_tick = true;
            if let Some(ref poller) = self.live_poller {
                let _ = poller.unlock_tcc_scope(folder);
            }
        }
        unlocked
    }

    /// Requests an immediate refresh on the next [`Self::tick`] and wakes any background poller.
    pub fn trigger_refresh(&mut self) {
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
                self.session_tickets_cache.insert(
                    session_id.clone(),
                    CachedSessionTickets {
                        cwd: cwd.clone(),
                        tickets: refresh.tickets.clone(),
                        empty_reason,
                        updated_unix_ms: Some(*updated_unix_ms),
                        scope_label: None,
                    },
                );
            }
            LiveDataUpdate::TccScopePaused { folder, reason, .. } if folder.is_protected() => {
                self.local_tcc_paused_scopes.insert(*folder, *reason);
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
            self.session_tickets_cache
                .get(session_id)
                .map(|c| c.cwd.clone())
                .unwrap_or_default()
        };
        let (tickets, tickets_empty_reason, tickets_updated_unix_ms, scope_label) =
            self.session_tickets_cache.get(session_id).map_or_else(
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
        if let Some(tickets) = self.session_tickets_cache.remove(old_id) {
            self.session_tickets_cache
                .insert(new_id.to_owned(), tickets);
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
    }

    /// Retains only caches belonging to currently live sessions.
    pub(crate) fn retain_live_sessions(&mut self, live_ids: &HashSet<&str>) {
        if !live_ids.is_empty() {
            self.session_tickets_cache
                .retain(|sid, _| live_ids.contains(sid.as_str()));
            self.session_artifacts_cache
                .retain(|sid, _| live_ids.contains(sid.as_str()));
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

    pub(crate) fn last_valid_pty_workspace_cwd(&self) -> Option<&PathBuf> {
        self.last_valid_pty_workspace_cwd.as_ref()
    }

    pub(crate) fn set_last_valid_pty_workspace_cwd(&mut self, cwd: PathBuf) {
        self.last_valid_pty_workspace_cwd = Some(cwd);
    }

    pub(crate) fn tickets_cache(&self) -> &HashMap<String, CachedSessionTickets> {
        &self.session_tickets_cache
    }

    pub(crate) fn tickets_cache_mut(&mut self) -> &mut HashMap<String, CachedSessionTickets> {
        &mut self.session_tickets_cache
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
        &mut self.tcc_gate
    }

    pub(crate) fn local_tcc_paused_scopes_mut(
        &mut self,
    ) -> &mut BTreeMap<TccProtectedFolder, TccGateBlockReason> {
        &mut self.local_tcc_paused_scopes
    }

    pub(crate) fn remote_tcc_paused_scopes_mut(
        &mut self,
    ) -> &mut BTreeMap<TccProtectedFolder, TccGateBlockReason> {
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
}
