//! Deep OwO Mux control-plane session over an injected frame + `SCM_RIGHTS` transport port.
//!
//! Consolidates `owod.sock` wire framing, request encoding, owned in-flight slot tracking,
//! `SCM_RIGHTS` descriptor handoff/draining, timeout/backoff management, and per-domain RPC
//! lifecycles behind [`MuxControlTransport`], exchanging batched [`OutboundTurn`] intents and
//! [`ControlDelta`] updates with [`MuxController`].

use std::collections::{HashMap, VecDeque};
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use owo_ctl::agent_registry::{AgentManifest, AgentRegistry};
use owo_ctl::{
    is_permission_denied_io_error, parse_hub_draining_reconnect_ms, ArtifactRef, BackoffConfig,
    Clock, ConfigApplyTracker, CtlError, Envelope, ErrorCode, ErrorObject, EventEmitParams,
    EventSubscribeParams, ForwardedServiceCall, IdempotencyTable, ReconnectMachine, RegisterParams,
    StateWatchParams, StreamCloseParams, StreamFdKind, StreamOpenParams, StreamTransport,
    SyncCursor, SyncStep, TccDrState, TccGateBlockReason, TccGateDecision, TccProtectedFolder,
    METHOD_STREAM_CLOSE,
};
use serde_json::{json, Map, Value};

use crate::audio_queue::AudioOutputBackend;
use crate::clock::LiveClockCatchUp;
use crate::left_rail::SessionLinkState;
use crate::live_data::{
    build_dr_blocked_unlock_guide, build_fallback_folder_unlock_guide,
    build_perm_guide_error_state, parse_perm_guide_response, verify_unlock_dr_audit,
};
use crate::monitor_wire::{
    canonical_bundle_id_for_service, MonitorAction, MuxTccProbeEntry, PermissionGuideState,
};
use crate::mux_controller::{ControlEffect, MuxController};
use crate::raster::{terminal_pixel_dims_with_metrics, TerminalCellMetrics};
use crate::render_target::{MuxRenderTarget, RenderError};
use crate::right_panel::ArtifactEntry;
use crate::runtime_bridge::{
    build_mux_ability_manifest, fail_closed_mux_gate_decision, handle_mux_service_call,
    open_validated_settings_url_with, prepare_pty_stream_off_lock, service_entry_is_online,
    set_caffeine, start_session_client, ConfigSyncState, ConfigWriterWorker, ConnectedMuxHub,
    DisplayStartupOverrides, OutboundTurn, ResolvedSessionCwdBatch, SessionControlGuard,
    WorkspaceRefreshGateSnapshot, DEFAULT_SHM_REQUEST_BYTES, MAX_FRAMES_PER_POLL, MUX_SERVICE_ID,
    PRINT_CAMERA_SHM_REQUEST_BYTES,
};
use crate::session_presets::CustomSessionPreset;
use crate::shell::{
    AuthShellAction, BuddyAskPayload, BuddyShellAction, CalcShellAction, ConfigUndoAction,
    MuxBuddyEvent, PtyShellAction, SpeakShellAction,
};
use crate::workspace_data_engine::{
    resolve_allowed_workspace_root_with_probe, resolve_auto_prime_key_off_lock,
    resolve_session_cwds_off_lock,
};

/// Pending RPC timeout expressed as monotonic milliseconds from [`crate::clock::Clock`].
pub(crate) const PENDING_RPC_TIMEOUT_MS: u64 = 15_000;

/// Readiness status reported by [`MuxControlTransport::wait_readable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct TransportReadiness {
    pub(crate) readable: bool,
    pub(crate) hangup: bool,
}

/// In-memory descriptor token used by [`FakeControlTransport`] tests to prove every received
/// `SCM_RIGHTS` descriptor is either explicitly attached or dropped with zero leaks.
#[cfg(test)]
pub(crate) struct MockFdHandle {
    id: u64,
    attached_ids: Arc<Mutex<Vec<u64>>>,
    dropped_ids: Arc<Mutex<Vec<u64>>>,
}

#[cfg(test)]
impl MockFdHandle {
    fn new(
        id: u64,
        attached_ids: Arc<Mutex<Vec<u64>>>,
        dropped_ids: Arc<Mutex<Vec<u64>>>,
    ) -> Self {
        Self {
            id,
            attached_ids,
            dropped_ids,
        }
    }

    fn mark_attached(&self) {
        if let Ok(mut list) = self.attached_ids.lock() {
            list.push(self.id);
        }
    }
}

#[cfg(test)]
impl Drop for MockFdHandle {
    fn drop(&mut self) {
        if let Ok(mut list) = self.dropped_ids.lock() {
            list.push(self.id);
        }
    }
}

/// Descriptor received out-of-band alongside a `stream.open` reply.
pub(crate) enum ReceivedStreamFd {
    /// Production OS file descriptor received over `SCM_RIGHTS`.
    Os(OwnedFd),
    /// In-memory test descriptor tracking drop/attach lifecycle with zero OS sockets.
    #[cfg(test)]
    Mock(MockFdHandle),
}

/// Narrow frame + `SCM_RIGHTS` transport port separating [`MuxControlSession`] from OS sockets.
pub(crate) trait MuxControlTransport {
    /// Encodes and writes one control-plane [`Envelope`] frame.
    fn send_frame(&mut self, env: &Envelope) -> Result<(), CtlError>;

    /// Reads and decodes the next control-plane [`Envelope`] frame.
    fn recv_frame(&mut self) -> Result<Envelope, CtlError>;

    /// Waits up to `timeout` for inbound readability or peer hangup.
    fn wait_readable(&self, timeout: Duration) -> Result<TransportReadiness, CtlError>;

    /// Receives one out-of-band `SCM_RIGHTS` descriptor and its 4-byte BE `stream_id` tag.
    fn recv_stream_fd(
        &mut self,
        kind: StreamFdKind,
    ) -> Result<(usize, [u8; 4], ReceivedStreamFd), CtlError>;
}

/// Reason a connected [`MuxControlSession`] loop terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectedMuxExit {
    HubDraining { reconnect_after_ms: u64 },
    ShutdownSignal,
    HubDisconnected,
}

/// Inputs supplied by [`MuxControlSession`] when polling one atomic [`OutboundTurn`] from
/// [`MuxController`].
pub(crate) struct ControlTurnPollInput<'a> {
    pub(crate) mux_pid: u32,
    pub(crate) last_parked_status_sync: &'a mut u64,
    pub(crate) ptyd_seen: bool,
    pub(crate) pty_list_checked: bool,
    pub(crate) pty_stream_ids: &'a HashMap<String, u32>,
    pub(crate) need_tcc_report_entries: bool,
    pub(crate) check_dr_audit_fallback: bool,
}

/// Wire-inspector frame record applied inside a batched [`ControlDelta`].
pub(crate) struct WireFrameRecord {
    pub(crate) src: String,
    pub(crate) dst: String,
    pub(crate) label: String,
    pub(crate) latency_us: u32,
    pub(crate) bytes: usize,
    pub(crate) payload: Value,
}

/// Domain timeout consequences produced by [`MuxControlSession::sweep_expired_pending`].
#[derive(Default)]
pub(crate) struct TimeoutSweepDelta {
    pub(crate) buddy_asks: Vec<u64>,
    pub(crate) helper_approvals: Vec<String>,
    pub(crate) contextual_ensure_timeouts: Vec<(String, u64, String)>,
    pub(crate) shm_timeout_err: Option<String>,
    pub(crate) print_shm_timeout: Option<(String, String)>,
    pub(crate) workspace_timeouts: Vec<(String, bool)>,
    pub(crate) calc_tab_edit_timeouts: Vec<(String, String, u64, String)>,
}

impl TimeoutSweepDelta {
    #[must_use]
    fn is_empty(&self) -> bool {
        self.buddy_asks.is_empty()
            && self.helper_approvals.is_empty()
            && self.contextual_ensure_timeouts.is_empty()
            && self.shm_timeout_err.is_none()
            && self.print_shm_timeout.is_none()
            && self.workspace_timeouts.is_empty()
            && self.calc_tab_edit_timeouts.is_empty()
    }
}

/// Typed inbound/outbound control-plane mutation applied atomically by
/// [`MuxController::apply_control_deltas`].
pub(crate) enum ControlDelta {
    RecordWireFrame(WireFrameRecord),
    RecordCoordinatorTelemetry {
        rpc_timeouts_total: u64,
        in_flight_rpcs: u64,
        last_health_at_ms: Option<u64>,
        timed_out_kinds: Vec<String>,
    },
    ApplyRpcTimeoutSweep(TimeoutSweepDelta),
    RollbackFailedPresetSync {
        dropped: Vec<PtyShellAction>,
        err_msg: String,
    },
    ReloadAgentRegistryFromOwoHome,
    ResetPrintShmBackoff,
    DetachBuddyShm,
    SetLastShmError(Option<String>),
    SetLastPtydError(Option<String>),
    RecordPrintShmFailureIfActive {
        device_id: String,
        err_msg: String,
    },
    RemoveClosedPtyMapping {
        ui_session_id: String,
        target_pty: String,
    },
    ClearContextualPty {
        context_key: Option<String>,
        session_id: String,
    },
    FailContextualEnsure {
        context_key: String,
        retry_after_ms: u64,
        err_msg: String,
    },
    ApplyBuddyAskOutcome {
        request_id: u64,
        result: Result<BuddyAskPayload, String>,
        sync_side_effects: bool,
        wake: bool,
    },
    ApplyBuddyAmbientResult(Map<String, Value>),
    ApplyHelperApprovalOutcome {
        approval_id: String,
        result: Result<String, String>,
    },
    ApplyConfigSchema(Map<String, Value>),
    ApplyComponentList(Map<String, Value>),
    ApplyServiceDiscover(Map<String, Value>),
    ApplyPtydBoxes(Map<String, Value>),
    ApplyPtydFilePush {
        ui_session_id: String,
        result: Map<String, Value>,
    },
    ApplyPtydArtifactPull {
        artifact_id: String,
        result: Result<Map<String, Value>, String>,
    },
    ApplyPtydReconnectError {
        ui_session_id: String,
        host_id: String,
    },
    ApplyArtifactListError {
        session: String,
        pty: String,
        cwd: String,
        err_msg: String,
    },
    ApplyArtifactPreview {
        session: String,
        path: PathBuf,
        preview: String,
    },
    ApplyAuthList(Map<String, Value>),
    ApplyAuthSwitchResult(Map<String, Value>),
    ApplyAuthSwitchConfirmResult(Map<String, Value>),
    ApplyAuthPermissionsPayload(Map<String, Value>),
    ApplySpeakDictations(Map<String, Value>),
    ApplyCalcWorkbookOpen {
        wb_id: String,
        result: Result<Map<String, Value>, String>,
    },
    ApplyCalcTabGet {
        wb_id: String,
        result: Result<Map<String, Value>, String>,
    },
    ApplyCalcTabEdit {
        wb_id: String,
        tab_id: String,
        client_edit_seq: u64,
        result: Result<Map<String, Value>, (ErrorCode, String)>,
    },
    ApplyLivePtydFolders(Map<String, Value>),
    PushHelperPluginLaunchError {
        service_id: String,
        message: String,
    },
    SetActivePermissionGuide(PermissionGuideState),
    IngestLogRecord(Map<String, Value>),
    ApplyWorkspacePollError {
        sid: String,
        cwd: PathBuf,
        is_refresh: bool,
        is_explicit: bool,
        is_conflict: bool,
    },
    OnRemotePollDispatchFailed {
        sid: String,
        cwd: PathBuf,
        is_refresh: bool,
        is_explicit: bool,
    },
    ApplyWorkspacePollReply {
        sid: String,
        cwd: PathBuf,
        result: Map<String, Value>,
        auto_prime_key: Option<PathBuf>,
    },
    ApplyStateDelta {
        service_id: Option<String>,
        key: String,
        removed: bool,
        payload: Option<Map<String, Value>>,
        invalidate_workspace_poll: bool,
        print_went_online: bool,
        ptyd_online_edge: Option<bool>,
    },
    ApplyJobProgress {
        method: String,
        params: Map<String, Value>,
    },
    NotifyHostWake,
}

/// Owned dedup/single-flight key derived from each live [`PendingMuxReq`].
///
/// Every in-flight request owns its [`InflightSlotKey`] inside [`InflightTracker`], so
/// `ResOk`, `ResErr`, timeout sweep, and disconnect release the slot in one place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum InflightSlotKey {
    LogSubscription,
    BuddyShmOpen,
    PrintShmOpen,
    ServiceHealth,
    WorkspacePoll,
    ArtifactList,
    AuthList,
    SpeakDictationList,
    PtySessionList,
    PtyFolderList,
    PtyBoxStatus,
    PtyPresetSync,
    PtyAgentSync,
    BuddyServiceStart,
    CmdRAudit,
}

/// Discriminated in-flight Control RPC request kind tracked by [`InflightTracker`].
pub(crate) enum PendingMuxReq {
    ConfigGet {
        reset_omitted: bool,
    },
    ConfigSchema,
    ComponentList,
    ServiceDiscover,
    LogSubscribe,
    LogUnsubscribe,
    ServiceHealth,
    AuthList,
    Workspace {
        sid: String,
        cwd: String,
        is_refresh: bool,
        is_explicit: bool,
    },
    AuthSwitch,
    AuthSwitchConfirm,
    AuthLogin,
    AuthLogout,
    AuthProbe,
    BuddyAction,
    BuddyAsk {
        request_id: u64,
    },
    HelperApprove {
        approval_id: String,
        decision: String,
    },
    SpeakDictationList,
    PtySessionList {
        requested_active: String,
    },
    PtyFolderList,
    PtyBoxStatus,
    PtyBoxWake,
    StreamOpenBuddyShm,
    StreamOpenPrintShm {
        device_id: String,
    },
    PtySessionCreate {
        ui_session_id: String,
        is_auto_bootstrap: bool,
        retry_args: Option<Box<Map<String, Value>>>,
    },
    PtyContextualCreate {
        context_key: String,
    },
    PtyContextualList,
    PtyContextualPromote {
        session_id: String,
    },
    PtyStreamOpen {
        ui_session_id: String,
        pty_session_id: String,
        framed: bool,
        is_contextual: bool,
    },
    PtySessionResize,
    PtySessionRename,
    PtySessionMove,
    PtySessionSetCwd {
        session: String,
        cwd: String,
    },
    PtySessionClose,
    PtySessionSend,
    PtyFolderCreate,
    PtyFolderRename,
    PtyFolderDelete,
    PtyReconnect {
        ui_session_id: String,
        pty_session_id: Option<String>,
        host_id: String,
    },
    PtyFilePush {
        ui_session_id: String,
    },
    ArtifactList {
        session: String,
        pty: String,
        cwd: String,
    },
    ArtifactOpen {
        session: String,
        path: PathBuf,
    },
    PtyArtifactPull {
        artifact_id: String,
    },
    PtyPresetSync {
        is_edit: bool,
    },
    PtyAgentSync,
    PluginLaunch {
        service_id: String,
    },
    ExternalAppClose,
    ServiceStart {
        service_id: String,
    },
    ServiceStopForRestart {
        service_id: String,
    },
    UpdaterCheck,
    SpeakAction {
        action: &'static str,
    },
    CalcTabGet {
        wb_id: String,
    },
    CalcTabEdit {
        wb_id: String,
        tab_id: String,
        client_edit_seq: u64,
    },
    RequestPermission {
        service_id: String,
        permission: String,
    },
    AuthPermList,
    AuthPermReport,
    AuthPermAudit,
    AuthPermAuditForCmdR {
        sid: String,
        cwd: String,
    },
    AuthPermAuditForUnlock {
        bundle_id: String,
        permission: String,
        folder_label: String,
    },
    AuthPermGuide {
        bundle_id: String,
        permission: String,
        open_settings: bool,
        unlock_folder: Option<String>,
    },
    StateWatchResync,
}

impl PendingMuxReq {
    /// Returns the single-flight [`InflightSlotKey`] owned by this request, if any.
    #[must_use]
    fn slot_key(&self) -> Option<InflightSlotKey> {
        match self {
            Self::LogSubscribe | Self::LogUnsubscribe => Some(InflightSlotKey::LogSubscription),
            Self::StreamOpenBuddyShm => Some(InflightSlotKey::BuddyShmOpen),
            Self::StreamOpenPrintShm { .. } => Some(InflightSlotKey::PrintShmOpen),
            Self::ServiceHealth => Some(InflightSlotKey::ServiceHealth),
            Self::Workspace { .. } => Some(InflightSlotKey::WorkspacePoll),
            Self::ArtifactList { .. } => Some(InflightSlotKey::ArtifactList),
            Self::AuthList => Some(InflightSlotKey::AuthList),
            Self::SpeakDictationList => Some(InflightSlotKey::SpeakDictationList),
            Self::PtySessionList { .. } => Some(InflightSlotKey::PtySessionList),
            Self::PtyFolderList => Some(InflightSlotKey::PtyFolderList),
            Self::PtyBoxStatus => Some(InflightSlotKey::PtyBoxStatus),
            Self::PtyPresetSync { .. } => Some(InflightSlotKey::PtyPresetSync),
            Self::PtyAgentSync => Some(InflightSlotKey::PtyAgentSync),
            Self::ServiceStart { service_id } if service_id == "buddy" => {
                Some(InflightSlotKey::BuddyServiceStart)
            }
            Self::AuthPermAuditForCmdR { .. } => Some(InflightSlotKey::CmdRAudit),
            _ => None,
        }
    }

    /// True when this in-flight request holds primary PTY bootstrap/attach exclusivity.
    #[must_use]
    const fn blocks_pty_bootstrap(&self) -> bool {
        matches!(
            self,
            Self::PtySessionList { .. }
                | Self::PtySessionCreate { .. }
                | Self::PtyStreamOpen {
                    is_contextual: false,
                    ..
                }
                | Self::PtyReconnect { .. }
        )
    }

    /// True when this in-flight request cannot survive a `ptyd` offline edge and must be dropped
    /// (covering primary bootstrap, all primary/contextual `stream.open`s, and contextual creates).
    #[must_use]
    const fn invalidated_by_ptyd_offline(&self) -> bool {
        self.blocks_pty_bootstrap()
            || matches!(
                self,
                Self::PtyStreamOpen { .. } | Self::PtyContextualCreate { .. }
            )
    }

    /// Stable diagnostic name for timeout telemetry.
    #[must_use]
    const fn kind_name(&self) -> &'static str {
        match self {
            Self::ConfigGet { .. } => "ConfigGet",
            Self::ConfigSchema => "ConfigSchema",
            Self::ComponentList => "ComponentList",
            Self::ServiceDiscover => "ServiceDiscover",
            Self::LogSubscribe => "LogSubscribe",
            Self::LogUnsubscribe => "LogUnsubscribe",
            Self::ServiceHealth => "ServiceHealth",
            Self::AuthList => "AuthList",
            Self::Workspace { .. } => "Workspace",
            Self::AuthSwitch => "AuthSwitch",
            Self::AuthSwitchConfirm => "AuthSwitchConfirm",
            Self::AuthLogin => "AuthLogin",
            Self::AuthLogout => "AuthLogout",
            Self::AuthProbe => "AuthProbe",
            Self::BuddyAction => "BuddyAction",
            Self::BuddyAsk { .. } => "BuddyAsk",
            Self::HelperApprove { .. } => "HelperApprove",
            Self::SpeakDictationList => "SpeakDictationList",
            Self::PtySessionList { .. } => "PtySessionList",
            Self::PtyFolderList => "PtyFolderList",
            Self::PtyBoxStatus => "PtyBoxStatus",
            Self::PtyBoxWake => "PtyBoxWake",
            Self::StreamOpenBuddyShm => "StreamOpenBuddyShm",
            Self::StreamOpenPrintShm { .. } => "StreamOpenPrintShm",
            Self::PtySessionCreate { .. } => "PtySessionCreate",
            Self::PtyContextualCreate { .. } => "PtyContextualCreate",
            Self::PtyContextualList => "PtyContextualList",
            Self::PtyContextualPromote { .. } => "PtyContextualPromote",
            Self::PtyStreamOpen { .. } => "PtyStreamOpen",
            Self::PtySessionResize => "PtySessionResize",
            Self::PtySessionRename => "PtySessionRename",
            Self::PtySessionMove => "PtySessionMove",
            Self::PtySessionSetCwd { .. } => "PtySessionSetCwd",
            Self::PtySessionClose => "PtySessionClose",
            Self::PtySessionSend => "PtySessionSend",
            Self::PtyFolderCreate => "PtyFolderCreate",
            Self::PtyFolderRename => "PtyFolderRename",
            Self::PtyFolderDelete => "PtyFolderDelete",
            Self::PtyReconnect { .. } => "PtyReconnect",
            Self::PtyFilePush { .. } => "PtyFilePush",
            Self::ArtifactList { .. } => "ArtifactList",
            Self::ArtifactOpen { .. } => "ArtifactOpen",
            Self::PtyArtifactPull { .. } => "PtyArtifactPull",
            Self::PtyPresetSync { .. } => "PtyPresetSync",
            Self::PtyAgentSync => "PtyAgentSync",
            Self::PluginLaunch { .. } => "PluginLaunch",
            Self::ExternalAppClose => "ExternalAppClose",
            Self::ServiceStart { .. } => "ServiceStart",
            Self::ServiceStopForRestart { .. } => "ServiceStopForRestart",
            Self::UpdaterCheck => "UpdaterCheck",
            Self::SpeakAction { .. } => "SpeakAction",
            Self::CalcTabGet { .. } => "CalcTabGet",
            Self::CalcTabEdit { .. } => "CalcTabEdit",
            Self::RequestPermission { .. } => "RequestPermission",
            Self::AuthPermList => "AuthPermList",
            Self::AuthPermReport => "AuthPermReport",
            Self::AuthPermAudit => "AuthPermAudit",
            Self::AuthPermAuditForCmdR { .. } => "AuthPermAuditForCmdR",
            Self::AuthPermAuditForUnlock { .. } => "AuthPermAuditForUnlock",
            Self::AuthPermGuide { .. } => "AuthPermGuide",
            Self::StateWatchResync => "StateWatchResync",
        }
    }
}

/// One tracked in-flight Control RPC slot owned by [`InflightTracker`].
pub(crate) struct InflightEntry {
    pub(crate) kind: PendingMuxReq,
    pub(crate) method: String,
    pub(crate) dst: String,
    pub(crate) sent_at_ms: u64,
    pub(crate) req_bytes: usize,
}

/// Single-owner table of in-flight Control RPCs and their derived single-flight slot counts.
///
/// Inserting, removing (`ResOk`/`ResErr`), sweeping timeouts, and clearing on disconnect all
/// mutate `entries` and `slot_counts` together so no pending flag can ever wedge out of sync.
#[derive(Default)]
pub(crate) struct InflightTracker {
    entries: HashMap<u64, InflightEntry>,
    slot_counts: HashMap<InflightSlotKey, usize>,
}

impl InflightTracker {
    pub(crate) fn insert(&mut self, id: u64, entry: InflightEntry) {
        if let Some(prev) = self.entries.remove(&id) {
            self.release_slot_key(prev.kind.slot_key());
        }
        if let Some(key) = entry.kind.slot_key() {
            let count = self.slot_counts.entry(key).or_insert(0);
            *count = count.saturating_add(1);
        }
        self.entries.insert(id, entry);
    }

    pub(crate) fn remove(&mut self, id: u64) -> Option<InflightEntry> {
        let entry = self.entries.remove(&id)?;
        self.release_slot_key(entry.kind.slot_key());
        Some(entry)
    }

    fn sweep_expired(&mut self, now_ms: u64, timeout_ms: u64) -> Vec<(u64, InflightEntry)> {
        let mut expired_ids: Vec<u64> = self
            .entries
            .iter()
            .filter_map(|(&id, req)| {
                (now_ms.saturating_sub(req.sent_at_ms) >= timeout_ms).then_some(id)
            })
            .collect();
        expired_ids.sort_unstable();
        let mut out = Vec::with_capacity(expired_ids.len());
        for id in expired_ids {
            if let Some(entry) = self.remove(id) {
                out.push((id, entry));
            }
        }
        out
    }

    pub(crate) fn clear(&mut self) -> Vec<(u64, InflightEntry)> {
        self.slot_counts.clear();
        self.entries.drain().collect()
    }

    fn retain_entries(
        &mut self,
        mut keep: impl FnMut(&u64, &InflightEntry) -> bool,
    ) -> Vec<(u64, InflightEntry)> {
        let drop_ids: Vec<u64> = self
            .entries
            .iter()
            .filter_map(|(id, entry)| (!keep(id, entry)).then_some(*id))
            .collect();
        let mut removed = Vec::with_capacity(drop_ids.len());
        for id in drop_ids {
            if let Some(entry) = self.remove(id) {
                removed.push((id, entry));
            }
        }
        removed
    }

    fn drop_pty_on_ptyd_offline(&mut self) -> Vec<(u64, InflightEntry)> {
        self.retain_entries(|_, entry| !entry.kind.invalidated_by_ptyd_offline())
    }

    #[must_use]
    pub(crate) fn is_in_flight(&self, key: InflightSlotKey) -> bool {
        self.slot_counts.get(&key).copied().unwrap_or(0) > 0
    }

    #[must_use]
    pub(crate) fn is_pty_bootstrap_in_flight(&self) -> bool {
        self.entries.values().any(|e| e.kind.blocks_pty_bootstrap())
    }

    #[must_use]
    pub(crate) fn is_preset_edit_in_flight(&self) -> bool {
        self.entries
            .values()
            .any(|e| matches!(e.kind, PendingMuxReq::PtyPresetSync { is_edit: true }))
    }

    #[must_use]
    fn has_pty_stream_open_for(&self, pty_session_id: &str) -> bool {
        self.entries.values().any(|e| {
            matches!(
                &e.kind,
                PendingMuxReq::PtyStreamOpen {
                    pty_session_id: sid,
                    ..
                } if sid == pty_session_id
            )
        })
    }

    #[must_use]
    fn has_in_flight_set_cwd(&self, session_id: &str) -> bool {
        self.entries.values().any(|e| {
            matches!(
                &e.kind,
                PendingMuxReq::PtySessionSetCwd { session, .. } if session == session_id
            )
        })
    }

    /// Returns the newest (highest request ID) in-flight `session_set_cwd` path per UI session so
    /// stale completions or timeouts never mask a newer queued CWD sync for the same session.
    #[must_use]
    pub(crate) fn in_flight_set_cwds(&self) -> HashMap<String, String> {
        let mut latest: HashMap<String, (u64, String)> = HashMap::new();
        for (&id, entry) in &self.entries {
            if let PendingMuxReq::PtySessionSetCwd { session, cwd } = &entry.kind {
                match latest.get(session) {
                    Some((prev_id, _)) if *prev_id >= id => {}
                    _ => {
                        latest.insert(session.clone(), (id, cwd.clone()));
                    }
                }
            }
        }
        latest
            .into_iter()
            .map(|(session, (_, cwd))| (session, cwd))
            .collect()
    }

    fn rekey_set_cwds(&mut self, old_session_id: &str, new_session_id: &str) {
        for entry in self.entries.values_mut() {
            if let PendingMuxReq::PtySessionSetCwd { session, .. } = &mut entry.kind {
                if session == old_session_id {
                    *session = new_session_id.to_owned();
                }
            }
        }
    }

    fn remove_set_cwds_for(&mut self, session_id: &str) {
        let _ = self.retain_entries(|_, entry| {
            !matches!(
                &entry.kind,
                PendingMuxReq::PtySessionSetCwd { session, .. } if session == session_id
            )
        });
    }

    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    #[must_use]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    #[must_use]
    fn contains_id(&self, id: u64) -> bool {
        self.entries.contains_key(&id)
    }

    #[cfg(test)]
    #[must_use]
    fn get(&self, id: u64) -> Option<&InflightEntry> {
        self.entries.get(&id)
    }

    fn release_slot_key(&mut self, slot_key: Option<InflightSlotKey>) {
        if let Some(key) = slot_key {
            if let Some(count) = self.slot_counts.get_mut(&key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.slot_counts.remove(&key);
                }
            }
        }
    }
}

/// Cooldown deadlines and jittered exponential backoff machines for reconnectable Control streams.
pub(crate) struct RetryBackoffs {
    pub(crate) log_sub_retry_after: Option<u64>,
    pub(crate) shm_retry_after: Option<u64>,
    pub(crate) pty_retry_after: Option<u64>,
    pub(crate) artifact_list_retry_after: Option<u64>,
    pub(crate) agent_sync_retry_after: Option<u64>,
    pub(crate) buddy_start_retry_after: Option<u64>,
    pub(crate) shm: ReconnectMachine,
    pub(crate) pty: ReconnectMachine,
    pub(crate) buddy_start: ReconnectMachine,
}

impl RetryBackoffs {
    fn new(pid: u32) -> Self {
        Self {
            log_sub_retry_after: None,
            shm_retry_after: None,
            pty_retry_after: None,
            artifact_list_retry_after: None,
            agent_sync_retry_after: None,
            buddy_start_retry_after: None,
            shm: ReconnectMachine::new(
                BackoffConfig {
                    initial_ms: 500,
                    max_ms: 10_000,
                    jitter_pct: 25,
                },
                u64::from(pid) ^ 0xB0DD_5400,
            ),
            pty: ReconnectMachine::new(
                BackoffConfig {
                    initial_ms: 500,
                    max_ms: 10_000,
                    jitter_pct: 25,
                },
                u64::from(pid) ^ 0x5054_5942,
            ),
            buddy_start: ReconnectMachine::new(
                BackoffConfig {
                    initial_ms: 1_000,
                    max_ms: 30_000,
                    jitter_pct: 25,
                },
                u64::from(pid) ^ 0xB0DD_57A0,
            ),
        }
    }

    fn on_shm_failure(&mut self, now_ms: u64) {
        let delay = self.shm.on_failure();
        self.shm_retry_after =
            Some(now_ms.saturating_add(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)));
    }

    fn on_pty_failure(&mut self, now_ms: u64) {
        let delay = self.pty.on_failure();
        self.pty_retry_after =
            Some(now_ms.saturating_add(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)));
    }

    fn on_buddy_start_failure(&mut self, now_ms: u64) {
        let delay = self.buddy_start.on_failure();
        self.buddy_start_retry_after =
            Some(now_ms.saturating_add(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)));
    }
}

#[derive(Default)]
pub(crate) struct PresetSyncState {
    pub(crate) loaded: bool,
    pub(crate) queue: VecDeque<(Value, bool)>,
    pub(crate) deferred_creates: Vec<PtyShellAction>,
}

impl PresetSyncState {
    fn has_queued_edits(&self) -> bool {
        self.queue.iter().any(|(_, is_edit)| *is_edit)
    }

    fn rollback_failed_into_deltas(
        &mut self,
        deltas: &mut Vec<ControlDelta>,
        config_sync: &mut ConfigSyncState,
        pty_refresh_queued: &mut bool,
        bootstrapped_initial_pty: &mut bool,
        is_edit: bool,
        err_msg: &str,
    ) {
        if is_edit {
            // Reconcile from the owner on the next tick. Never retry a failed edit
            // automatically or invoke its older definition.
            config_sync
                .pending_entries
                .remove("mux.default_session_preset");
            *pty_refresh_queued = true;
            self.loaded = false;
            self.queue.clear();
            let dropped = std::mem::take(&mut self.deferred_creates);
            if !dropped.is_empty() {
                *bootstrapped_initial_pty = true;
            }
            deltas.push(ControlDelta::RollbackFailedPresetSync {
                dropped,
                err_msg: err_msg.to_owned(),
            });
        } else {
            self.loaded = true;
            deltas.push(ControlDelta::RollbackFailedPresetSync {
                dropped: Vec::new(),
                err_msg: err_msg.to_owned(),
            });
        }
    }
}

/// Encodes a queued [`AuthShellAction`] into the `(action, arguments)` payload for an `owod`
/// `service.call` targeting `service_id = "auth"`.
#[must_use]
pub fn encode_auth_shell_action(action: &AuthShellAction) -> (&'static str, Map<String, Value>) {
    let mut args = Map::new();
    match action {
        AuthShellAction::Switch {
            provider,
            profile,
            active_sessions,
        } => {
            args.insert("provider".into(), Value::String(provider.clone()));
            args.insert("profile".into(), Value::String(profile.clone()));
            args.insert("require_immediate".into(), Value::Bool(false));
            if !active_sessions.is_empty() {
                args.insert(
                    "active_sessions".into(),
                    Value::Array(
                        active_sessions
                            .iter()
                            .map(|s| Value::String(s.clone()))
                            .collect(),
                    ),
                );
            }
            ("switch", args)
        }
        AuthShellAction::SwitchConfirm {
            handoff_id,
            approve,
        } => {
            args.insert("handoff_id".into(), Value::String(handoff_id.clone()));
            args.insert("approve".into(), Value::Bool(*approve));
            ("switch_confirm", args)
        }
        AuthShellAction::Login { provider, profile } => {
            args.insert("provider".into(), Value::String(provider.clone()));
            args.insert("profile".into(), Value::String(profile.clone()));
            ("login", args)
        }
        AuthShellAction::Logout { provider, profile } => {
            args.insert("provider".into(), Value::String(provider.clone()));
            if let Some(prof) = profile {
                args.insert("profile".into(), Value::String(prof.clone()));
            }
            ("logout", args)
        }
        AuthShellAction::Probe { provider, profile } => {
            if let Some(prov) = provider {
                args.insert("provider".into(), Value::String(prov.clone()));
            }
            if let Some(prof) = profile {
                args.insert("profile".into(), Value::String(prof.clone()));
            }
            ("probe", args)
        }
    }
}

/// Encodes a queued [`BuddyShellAction`] into the `(action, arguments)` payload for an `owod`
/// `service.call` targeting `service_id = "buddy"`.
#[must_use]
pub fn encode_buddy_shell_action(action: &BuddyShellAction) -> (&'static str, Map<String, Value>) {
    let mut args = Map::new();
    match action {
        BuddyShellAction::PropEvent { prop_id, event } => {
            args.insert("prop_id".into(), Value::String(prop_id.clone()));
            args.insert("event".into(), Value::String(event.clone()));
            ("prop_event", args)
        }
        BuddyShellAction::Select { buddy_id } => {
            args.insert("buddy_id".into(), Value::String(buddy_id.clone()));
            ("select", args)
        }
        BuddyShellAction::Equip {
            buddy_id,
            slot,
            gear_id,
        } => {
            args.insert("buddy_id".into(), Value::String(buddy_id.clone()));
            args.insert("slot".into(), Value::String(slot.clone()));
            args.insert(
                "gear_id".into(),
                gear_id
                    .as_ref()
                    .map_or(Value::Null, |g| Value::String(g.clone())),
            );
            ("equip", args)
        }
        BuddyShellAction::Care { action } => {
            args.insert("action".into(), Value::String(action.clone()));
            ("care", args)
        }
        BuddyShellAction::Animate { animation } => {
            args.insert("animation".into(), Value::String(animation.clone()));
            ("animate", args)
        }
        BuddyShellAction::Ask {
            prompt,
            workspace_context,
            ..
        } => {
            args.insert("prompt".into(), Value::String(prompt.clone()));
            args.insert("workspace_context".into(), workspace_context.clone());
            ("ask", args)
        }
    }
}

/// Encodes a queued [`MuxBuddyEvent`] into `owod` `events.emit` parameters (`source_service = "mux"`).
#[must_use]
pub fn encode_mux_buddy_event(event: &MuxBuddyEvent) -> EventEmitParams {
    let mut payload = Map::new();
    if !event.summary.is_empty() {
        payload.insert("summary".into(), Value::String(event.summary.clone()));
    }
    if let Some(ref biome) = event.biome {
        payload.insert("biome".into(), Value::String(biome.clone()));
    }
    if let Some(ref sid) = event.session_id {
        payload.insert("session_id".into(), Value::String(sid.clone()));
    }
    EventEmitParams {
        topic: event.topic.clone(),
        source_service: MUX_SERVICE_ID.to_owned(),
        payload,
        hub_epoch: None,
        seq: None,
        origin_host: None,
        hop_count: None,
    }
}

pub(crate) struct ShmStreamSpec<'a> {
    pub(crate) service_id: &'a str,
    pub(crate) purpose: &'a str,
    pub(crate) max_bytes: u32,
    pub(crate) extra: Map<String, Value>,
    pub(crate) kind: PendingMuxReq,
}

struct PtyCreateSpec<'a> {
    preset_id: Option<&'a str>,
    ui_session_id: &'a str,
    session_id: Option<&'a str>,
    is_auto_bootstrap: bool,
    title: &'a str,
    folder_id: Option<&'a str>,
    cols: u16,
    rows: u16,
    cwd: Option<&'a str>,
    host_id: Option<&'a str>,
    transport: Option<&'a str>,
    ssh_target: Option<&'a str>,
    agent: Option<&'a str>,
    program: Option<&'a str>,
    args: &'a [String],
}

struct PtyFilePushSpec<'a> {
    ui_session_id: &'a str,
    host_id: &'a str,
    ssh_target: Option<&'a str>,
    local_path: &'a str,
}

struct PtyDispatchContext<'a> {
    pty_map_snapshot: &'a HashMap<String, String>,
    non_pty_session_ids: &'a std::collections::HashSet<String>,
    contextual_session_ids: &'a std::collections::HashSet<String>,
    remote_host_by_session: &'a HashMap<String, String>,
    terminal_cell_metrics: TerminalCellMetrics,
    live_pty_id: Option<&'a str>,
    active_cwd: &'a str,
    is_live_ws: bool,
    cols: u16,
    rows: u16,
    force_owod_refresh: bool,
    preset_edit_pending: bool,
    preset_edit_failed: bool,
}

struct ArtifactReconcileInput<'a> {
    active_ui_id: &'a str,
    active_cwd: &'a str,
    live_pty_id: Option<&'a str>,
    show_files: bool,
    force_owod_refresh: bool,
    ptyd_refresh_requested: bool,
    remaining_effects: &'a [ControlEffect],
}

struct PtyBootstrapInput<'a> {
    remaining_effects: &'a [ControlEffect],
    is_live_ws: bool,
    active_ui_id: &'a str,
    active_cwd: &'a str,
    pty_attached: bool,
    active_pty_detached: bool,
    active_is_non_pty: bool,
    live_pty_id: Option<&'a str>,
    cols: u16,
    rows: u16,
    pty_retry_ready: bool,
}

struct PtyStreamOpenErrCtx {
    ui_session_id: String,
    pty_session_id: String,
    framed: bool,
    is_contextual: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WireLogSubAction {
    None,
    Subscribe,
    Unsubscribe,
}

#[must_use]
const fn next_wire_log_sub_action(
    wire_inspector_open: bool,
    subscribed: bool,
    in_flight: bool,
) -> WireLogSubAction {
    if in_flight {
        return WireLogSubAction::None;
    }
    match (wire_inspector_open, subscribed) {
        (true, false) => WireLogSubAction::Subscribe,
        (false, true) => WireLogSubAction::Unsubscribe,
        _ => WireLogSubAction::None,
    }
}

fn default_user_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|s| s.starts_with('/') && Path::new(s).is_file())
        .unwrap_or_else(|| "/bin/zsh".to_owned())
}

fn format_contextual_agent_pill(rec: &Value) -> Option<String> {
    rec.get("context_agent")
        .and_then(Value::as_str)
        .map(|agent| {
            let effort = rec
                .get("context_effort")
                .and_then(Value::as_str)
                .unwrap_or("low");
            format!(
                "{} · {}",
                agent.to_ascii_uppercase(),
                effort.to_ascii_uppercase()
            )
        })
}

fn collect_ptyd_offline_deltas(
    dropped: Vec<(u64, InflightEntry)>,
    retry_after_ms: u64,
) -> Vec<ControlDelta> {
    let mut deltas = Vec::new();
    for (_, dropped_entry) in dropped {
        match dropped_entry.kind {
            PendingMuxReq::PtyReconnect {
                ui_session_id,
                host_id,
                ..
            } => {
                deltas.push(ControlDelta::ApplyPtydReconnectError {
                    ui_session_id,
                    host_id,
                });
            }
            PendingMuxReq::PtyContextualCreate { context_key } => {
                deltas.push(ControlDelta::FailContextualEnsure {
                    context_key,
                    retry_after_ms,
                    err_msg: "owo-ptyd disconnected".to_owned(),
                });
            }
            _ => {}
        }
    }
    deltas
}

fn open_guide_settings_url_note(
    opener: Option<&crate::runtime_bridge::LinkOpener>,
    guide: &mut PermissionGuideState,
) {
    let open_res = open_validated_settings_url_with(opener, &guide.settings_url);
    guide.status_note = Some(match open_res {
        Ok(_) => format!("Opened System Settings -> {}", guide.settings_pane),
        Err(err) => err,
    });
}

/// Deep control-plane session owning wire transport `T`, [`InflightTracker`], [`RetryBackoffs`],
/// config sync state, stream IDs, and per-domain RPC lifecycles.
pub(crate) struct MuxControlSession<T: MuxControlTransport> {
    pub(crate) transport: T,
    socket_path: PathBuf,
    mux_pid: u32,
    last_published_stage: Option<crate::external_view::MuxStageSnapshot>,
    startup_default_preset: Option<String>,
    startup_remote_workspace: Option<Value>,
    pub(crate) config_sync: ConfigSyncState,
    config_writer: ConfigWriterWorker,
    pub(crate) buffered_envelopes: VecDeque<Envelope>,
    next_req_id: u64,
    pub(crate) inflight: InflightTracker,
    pub(crate) backoffs: RetryBackoffs,
    pub(crate) log_subscribed: bool,
    pub(crate) shm_stream_id: Option<u32>,
    pty_attached_since: Option<u64>,
    pub(crate) buddy_seen: bool,
    pub(crate) buddy_online: bool,
    pub(crate) buddy_service_missing: bool,
    pub(crate) mux_perms_bootstrapped: bool,
    mux_dr_audit_fallback_sent: bool,
    prev_wants_buddy_start: bool,
    deferred_buddy_asks: Vec<(BuddyShellAction, u64)>,
    pending_undo_queue: VecDeque<ConfigUndoAction>,
    pub(crate) pty_stream_ids: HashMap<String, u32>,
    pub(crate) bootstrapped_initial_pty: bool,
    pub(crate) pty_list_checked: bool,
    pub(crate) pty_refresh_queued: bool,
    pub(crate) preset_sync: PresetSyncState,
    pub(crate) agents_loaded: bool,
    last_parked_status_sync: u64,
    listed_session: Option<(String, String, String)>,
    pub(crate) box_status_checked: bool,
    pub(crate) last_health_at: Option<u64>,
    pub(crate) auth_online: bool,
    pub(crate) ptyd_seen: bool,
    pub(crate) ptyd_online: bool,
    pub(crate) print_online: bool,
    pub(crate) last_auth_at: Option<u64>,
    pub(crate) speak_online: bool,
    pub(crate) last_speak_at: Option<u64>,
    last_want_print_device: Option<String>,
    pub(crate) clock_now_ms: u64,
    rpc_timeouts_total: u64,
    idempotency: IdempotencyTable,
    config_tracker: ConfigApplyTracker,
}

impl<T: MuxControlTransport> MuxControlSession<T> {
    fn new_with_writer(
        transport: T,
        socket_path: PathBuf,
        pid: u32,
        config_sync: ConfigSyncState,
        config_writer: ConfigWriterWorker,
    ) -> Self {
        Self {
            transport,
            socket_path,
            mux_pid: pid,
            last_published_stage: None,
            startup_default_preset: None,
            startup_remote_workspace: None,
            config_sync,
            config_writer,
            buffered_envelopes: VecDeque::new(),
            next_req_id: 101,
            inflight: InflightTracker::default(),
            backoffs: RetryBackoffs::new(pid),
            log_subscribed: false,
            shm_stream_id: None,
            pty_attached_since: None,
            buddy_seen: false,
            buddy_online: false,
            buddy_service_missing: false,
            mux_perms_bootstrapped: false,
            mux_dr_audit_fallback_sent: false,
            prev_wants_buddy_start: false,
            deferred_buddy_asks: Vec::new(),
            pending_undo_queue: VecDeque::new(),
            pty_stream_ids: HashMap::new(),
            bootstrapped_initial_pty: false,
            pty_list_checked: false,
            pty_refresh_queued: false,
            preset_sync: PresetSyncState::default(),
            agents_loaded: false,
            last_parked_status_sync: 0,
            listed_session: None,
            box_status_checked: false,
            last_health_at: None,
            auth_online: false,
            ptyd_seen: false,
            ptyd_online: false,
            print_online: false,
            last_auth_at: None,
            speak_online: false,
            last_speak_at: None,
            last_want_print_device: None,
            clock_now_ms: 0,
            rpc_timeouts_total: 0,
            idempotency: IdempotencyTable::default(),
            config_tracker: ConfigApplyTracker::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        transport: T,
        socket_path: PathBuf,
    ) -> (Self, std::sync::mpsc::Receiver<crate::runtime_bridge::ConfigWriteJob>) {
        let (config_writer, job_rx) = ConfigWriterWorker::in_memory();
        (
            Self::new_with_writer(transport, socket_path, 1, ConfigSyncState::new(), config_writer),
            job_rx,
        )
    }

    fn flush_deltas<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        deltas: &mut Vec<ControlDelta>,
    ) {
        if deltas.is_empty() {
            return;
        }
        let batch = std::mem::take(deltas);
        if let Ok(mut ctrl) = controller.lock() {
            ctrl.apply_control_deltas(batch);
        }
    }

    /// Acquires `controller.lock()` after applying any buffered `deltas` so mid-turn reads never
    /// observe stale state before earlier deltas from the same turn take effect.
    fn with_controller_lock<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend, Out>(
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        deltas: &mut Vec<ControlDelta>,
        f: impl FnOnce(&mut crate::runtime_bridge::MuxRuntime<R, C, B>) -> Out,
    ) -> Option<Out> {
        let early = std::mem::take(deltas);
        controller.lock().ok().map(|mut ctrl| {
            if !early.is_empty() {
                ctrl.apply_control_deltas(early);
            }
            f(ctrl.runtime_mut())
        })
    }

    fn make_wire_frame(
        &self,
        entry: &InflightEntry,
        payload: Value,
    ) -> WireFrameRecord {
        let latency_us = u32::try_from(
            self.clock_now_ms
                .saturating_sub(entry.sent_at_ms)
                .saturating_mul(1_000),
        )
        .unwrap_or(u32::MAX);
        let resp_bytes = serde_json::to_vec(&payload).map_or(0, |buf| buf.len());
        WireFrameRecord {
            src: "owo-mux".to_owned(),
            dst: entry.dst.clone(),
            label: entry.method.clone(),
            latency_us,
            bytes: entry.req_bytes.saturating_add(resp_bytes),
            payload,
        }
    }

    /// Low-level request primitive: sends the wire frame FIRST and records the in-flight slot
    /// ONLY on write success, guaranteeing failed sends never leave a wedged slot behind.
    fn send_req(
        &mut self,
        method: &str,
        mut params: Map<String, Value>,
        kind: PendingMuxReq,
    ) -> Result<u64, CtlError> {
        let id = self.next_req_id;
        self.next_req_id = self.next_req_id.saturating_add(2);
        let dst = if method == "service.call" {
            if !params.contains_key("idempotency_key") {
                params.insert(
                    "idempotency_key".to_owned(),
                    Value::String(owo_ctl::generate_idempotency_key("mux")),
                );
            }
            params
                .get("service_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("owod")
                .to_owned()
        } else {
            "owod".to_owned()
        };
        let env = Envelope::Req {
            id,
            method: method.to_owned(),
            params,
        };
        let req_bytes = serde_json::to_vec(&env).map_or(0, |buf| buf.len());
        self.transport.send_frame(&env)?;
        self.inflight.insert(
            id,
            InflightEntry {
                kind,
                method: method.to_owned(),
                dst,
                sent_at_ms: self.clock_now_ms,
                req_bytes,
            },
        );
        Ok(id)
    }

    fn send_service_call(
        &mut self,
        service_id: &str,
        action: &str,
        arguments: Map<String, Value>,
        kind: PendingMuxReq,
    ) -> Result<u64, CtlError> {
        self.send_service_call_with_idempotency(service_id, action, arguments, None, kind)
    }

    fn send_service_call_with_idempotency(
        &mut self,
        service_id: &str,
        action: &str,
        arguments: Map<String, Value>,
        idempotency_key: Option<String>,
        kind: PendingMuxReq,
    ) -> Result<u64, CtlError> {
        let mut params = Map::new();
        params.insert("service_id".into(), Value::String(service_id.to_owned()));
        params.insert("action".into(), Value::String(action.to_owned()));
        params.insert("arguments".into(), Value::Object(arguments));
        if let Some(key) = idempotency_key.filter(|k| !k.is_empty()) {
            params.insert("idempotency_key".into(), Value::String(key));
        }
        self.send_req("service.call", params, kind)
    }

    fn send_service_call_empty(
        &mut self,
        service_id: &str,
        action: &str,
        kind: PendingMuxReq,
    ) -> Result<u64, CtlError> {
        self.send_service_call(service_id, action, Map::new(), kind)
    }

    fn send_stream_close(&mut self, stream_id: u32, reason: &str) {
        let params = StreamCloseParams {
            stream_id,
            reason: Some(reason.to_owned()),
            origin_host: None,
            hop_count: None,
        };
        match params.to_json_map() {
            Ok(map) => {
                let env = Envelope::Notify {
                    method: METHOD_STREAM_CLOSE.to_owned(),
                    params: map,
                    seq: None,
                    ts_ms: None,
                };
                if let Err(err) = self.transport.send_frame(&env) {
                    eprintln!(
                        "owo-mux stream.close(stream_id={stream_id}, reason={reason}) write failed: {err}"
                    );
                }
            }
            Err(err) => {
                eprintln!(
                    "owo-mux stream.close(stream_id={stream_id}, reason={reason}) serialize failed: {err}"
                );
            }
        }
    }

    fn publish_mux_state(
        &mut self,
        key: &str,
        payload: Map<String, Value>,
    ) -> Result<(), CtlError> {
        let mut params = Map::new();
        params.insert(
            "service_id".into(),
            Value::String(MUX_SERVICE_ID.to_owned()),
        );
        params.insert("key".into(), Value::String(key.to_owned()));
        params.insert("payload".into(), Value::Object(payload));
        let env = Envelope::Notify {
            method: "state.publish".to_owned(),
            params,
            seq: None,
            ts_ms: None,
        };
        self.transport.send_frame(&env)
    }

    fn publish_config_tracker_state(&mut self) {
        if let Ok(pub_params) = self.config_tracker.state_publish_params(MUX_SERVICE_ID) {
            if let Ok(Value::Object(map)) = serde_json::to_value(&pub_params) {
                let _ = self.transport.send_frame(&Envelope::Notify {
                    method: "state.publish".to_owned(),
                    seq: None,
                    ts_ms: None,
                    params: map,
                });
            }
        }
    }

    fn publish_mux_applied_config(&mut self, rev: u64) {
        let _ = self.config_tracker.record_applied(rev);
        self.publish_config_tracker_state();
    }

    fn publish_mux_config_apply_error(&mut self, attempted_rev: Option<u64>, err_msg: &str) {
        let _ = self
            .config_tracker
            .record_apply_error(attempted_rev, err_msg);
        self.publish_config_tracker_state();
    }

    /// Drains a delayed `SCM_RIGHTS` FD from a `stream.open` `ResOk` that arrived after the
    /// request was evicted by timeout sweep or `ptyd` offline reset, keeping framing synchronized
    /// and releasing the hub stream quota slot via `stream.close` (when `stream_id > 0`).
    fn drain_late_stream_open_reply(&mut self, result: &Map<String, Value>) {
        let fd_kind = match result.get("transport").and_then(Value::as_str) {
            Some("shm") => StreamFdKind::Shm,
            Some("fd") => StreamFdKind::Socket,
            _ => return,
        };
        let Some(sid) = result
            .get("stream_id")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        else {
            return;
        };
        match self.transport.recv_stream_fd(fd_kind) {
            Ok((_, _, fd)) => drop(fd),
            Err(err) => {
                eprintln!("owo-mux late stream.open(stream_id={sid}) recv_stream_fd failed: {err}");
            }
        }
        if sid > 0 {
            self.send_stream_close(sid, "late_timeout");
        }
    }

    /// Validates a `stream.open` `ResOk` for `expected` (`Shm` or `Socket`), drains any unexpected
    /// alternate-transport descriptor so framing never desyncs, and enforces `stream_id >= 1`,
    /// `fd_kind` absent or matching, and exact 4-byte BE `stream_id` tag equality.
    fn recv_typed_stream_open_fd(
        &mut self,
        result: &Map<String, Value>,
        expected: StreamFdKind,
    ) -> Result<(u32, ReceivedStreamFd), (Option<u32>, String)> {
        let (expected_transport, expected_kind_str, alt_transport, alt_kind) = match expected {
            StreamFdKind::Shm => ("shm", "shm", "fd", StreamFdKind::Socket),
            StreamFdKind::Socket => ("fd", "socket", "shm", StreamFdKind::Shm),
            StreamFdKind::Blob => {
                return Err((
                    None,
                    "unsupported stream kind \"blob\" for mux stream.open".to_owned(),
                ));
            }
        };
        let transport = result.get("transport").and_then(Value::as_str);
        let stream_id = result
            .get("stream_id")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let close_sid = stream_id.filter(|&id| id > 0);
        if transport != Some(expected_transport) {
            if transport == Some(alt_transport) && stream_id.is_some() {
                match self.transport.recv_stream_fd(alt_kind) {
                    Ok((_, _, drained)) => drop(drained),
                    Err(err) => {
                        eprintln!(
                            "owo-mux unexpected {alt_transport} fd drain failed (stream_id={stream_id:?}): {err}"
                        );
                    }
                }
            }
            return Err((
                close_sid,
                format!("unexpected transport {transport:?} (expected {expected_transport:?})"),
            ));
        }
        let Some(sid) = stream_id else {
            return Err((
                None,
                "missing or invalid stream_id in stream.open response".to_owned(),
            ));
        };
        let (n, tag, fd) = match self.transport.recv_stream_fd(expected) {
            Ok(triple) => triple,
            Err(err) => {
                return Err((
                    close_sid,
                    format!("recv_stream_fd(stream_id={sid}) failed: {err}"),
                ));
            }
        };
        if sid == 0 {
            drop(fd);
            return Err((
                None,
                "stream.open response stream_id must be >= 1".to_owned(),
            ));
        }
        if let Some(kind) = result.get("fd_kind").and_then(Value::as_str) {
            if kind != expected_kind_str {
                drop(fd);
                return Err((
                    Some(sid),
                    format!("unexpected fd_kind {kind:?} (expected {expected_kind_str:?})"),
                ));
            }
        }
        let got_tag = u32::from_be_bytes(tag);
        if n != 4 || got_tag != sid {
            drop(fd);
            return Err((
                Some(sid),
                format!(
                    "SCM_RIGHTS tag mismatch for stream_id={sid}: read {n} bytes (tag={got_tag})"
                ),
            ));
        }
        Ok((sid, fd))
    }

    #[cfg(test)]
    pub(crate) fn recv_shm_stream_open_fd(
        &mut self,
        result: &Map<String, Value>,
    ) -> Result<(u32, ReceivedStreamFd), (Option<u32>, String)> {
        self.recv_typed_stream_open_fd(result, StreamFdKind::Shm)
    }

    /// Sweeps expired in-flight RPCs at `now_ms`, releasing every owned [`InflightSlotKey`] in
    /// one place, advancing backoffs, and returning domain timeout deltas without retrying
    /// non-idempotent mutations.
    pub(crate) fn sweep_expired_pending(
        &mut self,
        now_ms: u64,
        timeout_ms: u64,
    ) -> (TimeoutSweepDelta, Option<bool>, u64, Vec<&'static str>) {
        let expired = self.inflight.sweep_expired(now_ms, timeout_ms);
        let mut sweep = TimeoutSweepDelta::default();
        let mut expired_preset_sync = None;
        let mut timeout_count = 0_u64;
        let mut timed_out_kinds = Vec::with_capacity(expired.len());

        for (id, req) in expired {
            let elapsed_ms = now_ms.saturating_sub(req.sent_at_ms);
            timeout_count = timeout_count.saturating_add(1);
            timed_out_kinds.push(req.kind.kind_name());
            eprintln!(
                "owo-mux RPC '{}' (id={id}, dst={}) timed out after {elapsed_ms}ms",
                req.method, req.dst
            );
            match req.kind {
                PendingMuxReq::LogSubscribe | PendingMuxReq::LogUnsubscribe => {
                    self.backoffs.log_sub_retry_after = Some(now_ms.saturating_add(2_000));
                }
                PendingMuxReq::StreamOpenBuddyShm => {
                    self.backoffs.on_shm_failure(now_ms);
                    sweep.shm_timeout_err = Some(format!(
                        "stream.open for buddy SHM timed out after {elapsed_ms}ms"
                    ));
                }
                PendingMuxReq::StreamOpenPrintShm { device_id } => {
                    sweep.print_shm_timeout = Some((
                        device_id,
                        format!("stream.open for print SHM timed out after {elapsed_ms}ms"),
                    ));
                }
                PendingMuxReq::Workspace {
                    cwd, is_refresh, ..
                } => {
                    sweep.workspace_timeouts.push((cwd, is_refresh));
                }
                PendingMuxReq::ArtifactList { .. } => {
                    self.backoffs.artifact_list_retry_after = Some(now_ms.saturating_add(2_000));
                }
                PendingMuxReq::PtyContextualCreate { context_key } => {
                    self.backoffs.pty_retry_after = Some(now_ms.saturating_add(2_000));
                    sweep.contextual_ensure_timeouts.push((
                        context_key,
                        now_ms.saturating_add(5_000),
                        format!("contextual session_create timed out after {elapsed_ms}ms"),
                    ));
                }
                PendingMuxReq::PtySessionList { .. }
                | PendingMuxReq::PtySessionCreate { .. }
                | PendingMuxReq::PtyContextualList
                | PendingMuxReq::PtyContextualPromote { .. }
                | PendingMuxReq::PtyStreamOpen { .. }
                | PendingMuxReq::PtyReconnect { .. } => {
                    self.backoffs.pty_retry_after = Some(now_ms.saturating_add(2_000));
                }
                PendingMuxReq::BuddyAsk { request_id } => {
                    sweep.buddy_asks.push(request_id);
                }
                PendingMuxReq::HelperApprove { approval_id, .. } => {
                    sweep.helper_approvals.push(approval_id);
                }
                PendingMuxReq::PtyPresetSync { is_edit } => {
                    expired_preset_sync = Some(is_edit);
                }
                PendingMuxReq::PtyAgentSync => {
                    self.backoffs.agent_sync_retry_after = Some(now_ms.saturating_add(5_000));
                }
                PendingMuxReq::CalcTabEdit {
                    wb_id,
                    tab_id,
                    client_edit_seq,
                } => {
                    sweep.calc_tab_edit_timeouts.push((
                        wb_id,
                        tab_id,
                        client_edit_seq,
                        format!("calc.tab_edit timed out after {elapsed_ms}ms"),
                    ));
                }
                _ => {}
            }
        }
        (sweep, expired_preset_sync, timeout_count, timed_out_kinds)
    }

    /// Polls one atomic [`OutboundTurn`] from [`MuxController`] under a single lock.
    pub(crate) fn poll_session_turn<
        R: MuxRenderTarget,
        C: LiveClockCatchUp,
        B: AudioOutputBackend,
    >(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
    ) -> Result<OutboundTurn, RenderError> {
        let mut ctrl = controller
            .lock()
            .map_err(|_| RenderError::CommandExecution("mux controller lock poisoned".into()))?;
        let need_tcc_report_entries = self.auth_online && !self.mux_perms_bootstrapped;
        let check_dr_audit_fallback = self.auth_online
            && !self.mux_dr_audit_fallback_sent
            && !self.inflight.is_in_flight(InflightSlotKey::CmdRAudit);
        let turn = ctrl.poll_control_turn(ControlTurnPollInput {
            mux_pid: self.mux_pid,
            last_parked_status_sync: &mut self.last_parked_status_sync,
            ptyd_seen: self.ptyd_seen,
            pty_list_checked: self.pty_list_checked,
            pty_stream_ids: &self.pty_stream_ids,
            need_tcc_report_entries,
            check_dr_audit_fallback,
        });
        self.clock_now_ms = turn.clock_now_ms;
        Ok(turn)
    }

    /// Dispatches one polled [`OutboundTurn`] over [`MuxControlTransport`], unconditionally
    /// flushing all accumulated [`ControlDelta`]s and telemetry even when a transport write fails.
    pub(crate) fn dispatch_outbound<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        turn: OutboundTurn,
    ) -> Result<(), RenderError> {
        let mut deltas = Vec::new();
        let mut timed_out_kinds: Vec<&'static str> = Vec::new();
        let res = self.dispatch_outbound_body(controller, turn, &mut deltas, &mut timed_out_kinds);
        deltas.push(ControlDelta::RecordCoordinatorTelemetry {
            rpc_timeouts_total: self.rpc_timeouts_total,
            in_flight_rpcs: u64::try_from(self.inflight.len()).unwrap_or(u64::MAX),
            last_health_at_ms: self.last_health_at,
            timed_out_kinds: timed_out_kinds.into_iter().map(str::to_owned).collect(),
        });
        Self::flush_deltas(controller, &mut deltas);
        res
    }

    fn dispatch_outbound_body<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        turn: OutboundTurn,
        deltas: &mut Vec<ControlDelta>,
        timed_out_kinds: &mut Vec<&'static str>,
    ) -> Result<(), RenderError> {
        let OutboundTurn {
            effects,
            clock_now_ms: _,
            is_live_ws,
            active_ui_id,
            active_cwd,
            stale_pty_streams,
            pending_print_closes,
            stage_snapshot,
            force_owod_refresh,
            ptyd_refresh_requested,
            box_wake_requested,
            artifact_opens,
            workspace_refresh,
            workspace_refresh_all,
            workspace_refresh_gate,
            uncached_session_cwds,
            tcc_report_entries,
            needs_dr_audit_fallback,
            show_files,
            show_habitat,
            buddy_enabled,
            helper_thinking_request_id,
            wire_inspector_open,
            shm_attached,
            active_print_device,
            print_shm_attached,
            attached_print_device,
            print_shm_retry_ready,
            pty_attached,
            active_pty_detached,
            active_is_non_pty,
            live_pty_id,
            cols,
            rows,
            terminal_cell_metrics,
            pty_map_snapshot,
            non_pty_session_ids,
            contextual_session_ids,
            remote_host_by_session,
            display_snapshot,
            workspace_snapshot,
            print_dismissal_gen,
            presets_snapshot,
            settings_snapshot,
        } = turn;

        let mut remaining_effects = Vec::with_capacity(effects.control.len());
        for effect in effects.control {
            match effect {
                ControlEffect::ConfigUndo(act) => self.pending_undo_queue.push_back(act),
                other => remaining_effects.push(other),
            }
        }

        for (ui_id, sid) in stale_pty_streams {
            if self.pty_stream_ids.remove(&ui_id) == Some(sid) {
                self.send_stream_close(sid, "pty_detached");
            }
        }
        for (sid, reason) in pending_print_closes {
            self.send_stream_close(sid, reason);
        }

        if let Some(next_stage) = stage_snapshot {
            if self.last_published_stage.as_ref() != Some(&next_stage) {
                if let Err(err) = self.publish_mux_state(
                    crate::external_view::MUX_STAGE_STATE_KEY,
                    next_stage.to_state_payload(),
                ) {
                    eprintln!("owo-mux mux.stage publish failed: {err}");
                } else {
                    self.last_published_stage = Some(next_stage);
                }
            }
        }

        let mut preset_edit_failed = false;
        let now_ms = self.clock_now_ms;
        let (sweep, expired_preset_sync, timeout_count, swept_kinds) =
            self.sweep_expired_pending(now_ms, PENDING_RPC_TIMEOUT_MS);
        self.rpc_timeouts_total = self.rpc_timeouts_total.saturating_add(timeout_count);
        timed_out_kinds.extend(swept_kinds);
        // Prevent an immediate retry on the same tick before `ApplyRpcTimeoutSweep` records backoff.
        let print_shm_retry_ready =
            print_shm_retry_ready && (sweep.print_shm_timeout.is_none() || force_owod_refresh);
        if let Some(is_edit) = expired_preset_sync {
            if is_edit {
                preset_edit_failed = true;
            }
            self.preset_sync.rollback_failed_into_deltas(
                deltas,
                &mut self.config_sync,
                &mut self.pty_refresh_queued,
                &mut self.bootstrapped_initial_pty,
                is_edit,
                "Preset sync timed out.",
            );
        }
        if !sweep.is_empty() {
            deltas.push(ControlDelta::ApplyRpcTimeoutSweep(sweep));
        }

        if box_wake_requested && self.ptyd_seen {
            if let Err(err) =
                self.send_service_call_empty("ptyd", "box_wake", PendingMuxReq::PtyBoxWake)
            {
                eprintln!("owo-mux pty box_wake dispatch failed: {err}");
            }
        }

        self.reconcile_artifacts(
            ArtifactReconcileInput {
                active_ui_id: &active_ui_id,
                active_cwd: &active_cwd,
                live_pty_id: live_pty_id.as_deref(),
                show_files,
                force_owod_refresh,
                ptyd_refresh_requested,
                remaining_effects: &remaining_effects,
            },
            artifact_opens,
        )?;
        if let Some(acked_gen) = self.flush_config_sync_and_undo(
            display_snapshot,
            workspace_snapshot,
            print_dismissal_gen,
            presets_snapshot,
            settings_snapshot,
        ) {
            let _ = Self::with_controller_lock(controller, deltas, |guard| {
                guard.ack_print_dismissal_overrides(acked_gen);
            });
        }
        let preset_edit_pending = self.reconcile_presets_and_agents(
            deltas,
            force_owod_refresh,
            ptyd_refresh_requested,
            &mut preset_edit_failed,
        );

        self.reconcile_buddy_cold_start(
            show_habitat,
            buddy_enabled,
            force_owod_refresh,
            helper_thinking_request_id,
            &remaining_effects,
            preset_edit_pending,
        );

        self.poll_health_and_log_sub(
            deltas,
            wire_inspector_open,
            force_owod_refresh,
            is_live_ws,
            &active_ui_id,
        );

        let pty_retry_ready = self.update_pty_attach_and_lists(
            is_live_ws,
            &active_ui_id,
            ptyd_refresh_requested,
            pty_attached,
        );

        if is_live_ws {
            self.poll_workspace_projection(
                controller,
                deltas,
                workspace_refresh,
                workspace_refresh_all,
                workspace_refresh_gate,
                uncached_session_cwds,
            );
        }
        self.bootstrap_mux_permissions(tcc_report_entries, needs_dr_audit_fallback);
        self.poll_auth_and_speak(is_live_ws);

        self.reconcile_buddy_shm(deltas, show_habitat, buddy_enabled, shm_attached)?;
        self.reconcile_print_shm(
            controller,
            deltas,
            active_print_device.as_deref(),
            print_shm_attached,
            attached_print_device.as_deref(),
            print_shm_retry_ready,
        )?;

        self.reconcile_pty_auto_bootstrap(
            deltas,
            PtyBootstrapInput {
                remaining_effects: &remaining_effects,
                is_live_ws,
                active_ui_id: &active_ui_id,
                active_cwd: &active_cwd,
                pty_attached,
                active_pty_detached,
                active_is_non_pty,
                live_pty_id: live_pty_id.as_deref(),
                cols,
                rows,
                pty_retry_ready,
            },
        );

        self.flush_deferred_buddy_asks(deltas);

        let pty_ctx = PtyDispatchContext {
            pty_map_snapshot: &pty_map_snapshot,
            non_pty_session_ids: &non_pty_session_ids,
            contextual_session_ids: &contextual_session_ids,
            remote_host_by_session: &remote_host_by_session,
            terminal_cell_metrics,
            live_pty_id: live_pty_id.as_deref(),
            active_cwd: &active_cwd,
            is_live_ws,
            cols,
            rows,
            force_owod_refresh,
            preset_edit_pending,
            preset_edit_failed,
        };
        if !preset_edit_pending
            && !preset_edit_failed
            && !self.preset_sync.deferred_creates.is_empty()
        {
            for action in std::mem::take(&mut self.preset_sync.deferred_creates) {
                self.dispatch_pty_action(deltas, action, &pty_ctx);
            }
        }

        for effect in remaining_effects {
            match effect {
                ControlEffect::HelperApproval(approval_act) => {
                    self.dispatch_helper_approval(deltas, approval_act)?;
                }
                ControlEffect::Monitor(mon_action) => {
                    self.dispatch_monitor_action(
                        controller,
                        deltas,
                        mon_action,
                        &active_ui_id,
                        &active_cwd,
                    );
                }
                ControlEffect::Speak(speak_action) => {
                    self.dispatch_speak_action(speak_action);
                }
                ControlEffect::Calc(calc_action) => {
                    self.dispatch_calc_action(deltas, calc_action);
                }
                ControlEffect::Auth(auth_action) => {
                    if let Err(err) = self.request_auth_shell_action(&auth_action) {
                        eprintln!("owo-mux auth RPC dispatch failed: {err}");
                    }
                }
                ControlEffect::Buddy(buddy_action) => {
                    if !self.buddy_online
                        && !self.buddy_service_missing
                        && matches!(buddy_action, BuddyShellAction::Ask { .. })
                    {
                        self.deferred_buddy_asks.clear();
                        self.deferred_buddy_asks
                            .push((buddy_action, self.clock_now_ms.saturating_add(5_000)));
                    } else {
                        self.dispatch_buddy_action(deltas, buddy_action);
                    }
                }
                ControlEffect::MuxBuddy(mux_ev) => {
                    if let Err(err) = self.emit_mux_buddy_event(&mux_ev) {
                        eprintln!("owo-mux events.emit dispatch failed: {err}");
                    }
                }
                ControlEffect::Pty(action) => {
                    self.dispatch_pty_action(deltas, action, &pty_ctx);
                }
                ControlEffect::ConfigUndo(_) => {}
            }
        }
        Ok(())
    }

    /// Processes one inbound control-plane [`Envelope`] (ping/pong, notify, forwarded req,
    /// `ResOk`, `ResErr`), returning `Some(exit)` when the hub signals draining.
    pub(crate) fn handle_inbound_envelope<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        sync_cursor: &mut SyncCursor,
        env: Envelope,
    ) -> Result<Option<ConnectedMuxExit>, RenderError> {
        // `log.record` carries `owo-log.db` SQLite rowids rather than `owod`'s `shared_seq`, so
        // exclude `log.*` notifications from `SyncCursor` to avoid poisoning `since_seq` on reconnect.
        let is_log_notify =
            matches!(&env, Envelope::Notify { method, .. } if method.starts_with("log."));
        let sync_step = if is_log_notify {
            SyncStep::Accepted
        } else {
            sync_cursor.observe_envelope(&env)
        };
        if sync_step == SyncStep::Stale {
            return Ok(None);
        }
        if sync_step == SyncStep::ResyncRequired {
            self.handle_resync_required(sync_cursor)?;
        }

        match env {
            Envelope::Ping { ts_ms } => {
                self.transport.send_frame(&Envelope::Pong { ts_ms })?;
            }
            Envelope::Pong { .. } => {}
            Envelope::Notify { method, params, .. } => {
                if let Some(exit) = self.handle_notify(controller, method, params)? {
                    return Ok(Some(exit));
                }
            }
            Envelope::Req { id, method, params } => {
                self.handle_inbound_req(controller, id, method, params)?;
            }
            Envelope::ResOk { id, result } => {
                self.handle_res_ok(controller, id, result)?;
            }
            Envelope::ResErr { id, error } => {
                self.handle_res_err(controller, id, error);
            }
            _ => {}
        }
        Ok(None)
    }

    /// Runs the connected session poll/dispatch/drain loop over the injected transport port until
    /// shutdown, hub draining, hub disconnect, or fatal transport error.
    fn run_connected_loop<
        R: MuxRenderTarget,
        C: LiveClockCatchUp + Send + Sync + 'static,
        B: AudioOutputBackend,
    >(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        shutdown: &AtomicBool,
        sync_cursor: &mut SyncCursor,
    ) -> Result<ConnectedMuxExit, RenderError> {
        while !shutdown.load(Ordering::Acquire) {
            let turn = self.poll_session_turn(controller)?;
            self.dispatch_outbound(controller, turn)?;

            if self.buffered_envelopes.is_empty() {
                match self.transport.wait_readable(Duration::from_millis(25)) {
                    Ok(ready) if ready.readable => {}
                    Ok(ready) if ready.hangup => return Ok(ConnectedMuxExit::HubDisconnected),
                    Ok(_) => continue,
                    Err(err) => return Err(RenderError::Ctl(err)),
                }
            }

            'drain_frames: for frame_idx in 0..MAX_FRAMES_PER_POLL {
                let env = if let Some(buffered) = self.buffered_envelopes.pop_front() {
                    buffered
                } else {
                    if frame_idx > 0 {
                        if shutdown.load(Ordering::Acquire) {
                            break 'drain_frames;
                        }
                        match self.transport.wait_readable(Duration::ZERO) {
                            Ok(ready) if ready.readable => {}
                            Ok(ready) if ready.hangup => {
                                return Ok(ConnectedMuxExit::HubDisconnected);
                            }
                            Ok(_) => break 'drain_frames,
                            Err(err) => return Err(RenderError::Ctl(err)),
                        }
                    }
                    match self.transport.recv_frame() {
                        Ok(e) => e,
                        Err(CtlError::Io { ref source, .. })
                            if matches!(
                                source.kind(),
                                io::ErrorKind::UnexpectedEof
                                    | io::ErrorKind::ConnectionReset
                                    | io::ErrorKind::BrokenPipe
                            ) =>
                        {
                            return Ok(ConnectedMuxExit::HubDisconnected);
                        }
                        Err(err) => return Err(RenderError::Ctl(err)),
                    }
                };

                if let Some(exit) = self.handle_inbound_envelope(controller, sync_cursor, env)? {
                    return Ok(exit);
                }
            }
        }

        self.shutdown_flush(controller);
        Ok(ConnectedMuxExit::ShutdownSignal)
    }

    /// Releases every remaining in-flight slot on disconnect in one place and rolls back all
    /// UI-side pending states (`BuddyAsk`, `HelperApprove`, `PtyContextualCreate`, `PtyPresetSync`).
    fn on_disconnect<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        reason: &str,
    ) {
        let mut deltas = Vec::new();
        self.fail_deferred_buddy_asks_into(&mut deltas, reason);
        let retry_after_ms = self.clock_now_ms.saturating_add(1_000);
        for (_, entry) in self.inflight.clear() {
            match entry.kind {
                PendingMuxReq::BuddyAsk { request_id } => {
                    deltas.push(ControlDelta::ApplyBuddyAskOutcome {
                        request_id,
                        result: Err(reason.to_owned()),
                        sync_side_effects: false,
                        wake: true,
                    });
                }
                PendingMuxReq::HelperApprove { approval_id, .. } => {
                    deltas.push(ControlDelta::ApplyHelperApprovalOutcome {
                        approval_id,
                        result: Err(reason.to_owned()),
                    });
                }
                PendingMuxReq::PtyContextualCreate { context_key } => {
                    deltas.push(ControlDelta::FailContextualEnsure {
                        context_key,
                        retry_after_ms,
                        err_msg: reason.to_owned(),
                    });
                }
                PendingMuxReq::PtyPresetSync { is_edit } => {
                    self.preset_sync.rollback_failed_into_deltas(
                        &mut deltas,
                        &mut self.config_sync,
                        &mut self.pty_refresh_queued,
                        &mut self.bootstrapped_initial_pty,
                        is_edit,
                        reason,
                    );
                }
                PendingMuxReq::CalcTabEdit {
                    wb_id,
                    tab_id,
                    client_edit_seq,
                } => {
                    deltas.push(ControlDelta::ApplyCalcTabEdit {
                        wb_id,
                        tab_id,
                        client_edit_seq,
                        result: Err((ErrorCode::Unavailable, reason.to_owned())),
                    });
                }
                _ => {}
            }
        }
        Self::flush_deltas(controller, &mut deltas);
    }

    /// Final flush on clean shutdown: closes all open SHM/PTY streams, drains final PTY close and
    /// edit intents, joins the async config writer, and persists final display/workspace/presets.
    pub(crate) fn shutdown_flush<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
    ) {
        if let Some(sid) = self.shm_stream_id.take() {
            self.send_stream_close(sid, "mux_shutdown");
        }
        let snapshot = controller.lock().ok().map(|mut ctrl| {
            ctrl.runtime_mut()
                .snapshot_shutdown_flush(self.ptyd_seen, self.pty_list_checked)
        });
        let Some(snap) = snapshot else {
            for (_, sid) in std::mem::take(&mut self.pty_stream_ids) {
                self.send_stream_close(sid, "mux_shutdown");
            }
            return;
        };
        for (sid, _) in &snap.pending_print_closes {
            self.send_stream_close(*sid, "mux_shutdown");
        }
        if let Some(sid) = snap.active_print_sid {
            if !snap.pending_print_closes.iter().any(|(psid, _)| *psid == sid) {
                self.send_stream_close(sid, "mux_shutdown");
            }
        }
        for (_, sid) in std::mem::take(&mut self.pty_stream_ids) {
            self.send_stream_close(sid, "mux_shutdown");
        }
        let mut closed_mappings = Vec::new();
        for action in snap.final_pty_actions {
            match action {
                PtyShellAction::CloseSession { session_id } => {
                    if session_id.starts_with(crate::print_view::PRINT_SESSION_ID_PREFIX)
                        || session_id.starts_with(crate::calc_view::CALC_SESSION_ID_PREFIX)
                    {
                        continue;
                    }
                    let target_pty = snap
                        .pty_map
                        .get(&session_id)
                        .map_or(session_id.as_str(), String::as_str);
                    if let Err(err) = self.request_pty_session_close(target_pty) {
                        eprintln!("owo-mux shutdown session_close failed: {err}");
                    }
                    closed_mappings.push(ControlDelta::RemoveClosedPtyMapping {
                        ui_session_id: session_id.clone(),
                        target_pty: target_pty.to_owned(),
                    });
                }
                PtyShellAction::CloseExternalApp { service_id } => {
                    if let Err(err) = self.request_external_app_close(&service_id) {
                        eprintln!(
                            "owo-mux shutdown external app close '{service_id}' failed: {err}"
                        );
                    }
                }
                PtyShellAction::SendInput { session_id, data } => {
                    let target_pty = snap
                        .pty_map
                        .get(&session_id)
                        .map_or(session_id.as_str(), String::as_str);
                    if let Err(err) = self.request_pty_session_send(target_pty, &data) {
                        eprintln!("owo-mux shutdown session_send failed: {err}");
                    }
                }
                PtyShellAction::RenameSession { session_id, title } => {
                    let target_pty = snap
                        .pty_map
                        .get(&session_id)
                        .map_or(session_id.as_str(), String::as_str);
                    if let Err(err) = self.request_pty_session_rename(target_pty, &title) {
                        eprintln!("owo-mux shutdown session_rename failed: {err}");
                    }
                }
                PtyShellAction::MoveSession {
                    session_id,
                    folder_id,
                } => {
                    let target_pty = snap
                        .pty_map
                        .get(&session_id)
                        .map_or(session_id.as_str(), String::as_str);
                    if let Err(err) =
                        self.request_pty_session_move(target_pty, folder_id.as_deref())
                    {
                        eprintln!("owo-mux shutdown session_move failed: {err}");
                    }
                }
                PtyShellAction::SetSessionCwd { session_id, cwd } => {
                    let target_pty = snap
                        .pty_map
                        .get(&session_id)
                        .map_or(session_id.as_str(), String::as_str);
                    if let Err(err) = self.request_pty_session_set_cwd(&session_id, target_pty, &cwd)
                    {
                        eprintln!("owo-mux shutdown session_set_cwd failed: {err}");
                    }
                }
                PtyShellAction::CreateFolder {
                    folder_id,
                    name,
                    sort_order,
                } => {
                    if let Err(err) = self.request_pty_folder_create(&folder_id, &name, sort_order) {
                        eprintln!("owo-mux shutdown folder_create failed: {err}");
                    }
                }
                PtyShellAction::RenameFolder { folder_id, name } => {
                    if let Err(err) = self.request_pty_folder_rename(&folder_id, &name) {
                        eprintln!("owo-mux shutdown folder_rename failed: {err}");
                    }
                }
                PtyShellAction::DeleteFolder { folder_id } => {
                    if let Err(err) = self.request_pty_folder_delete(&folder_id) {
                        eprintln!("owo-mux shutdown folder_delete failed: {err}");
                    }
                }
                _ => {}
            }
        }
        Self::flush_deltas(controller, &mut closed_mappings);

        let now_end = self.clock_now_ms;
        self.config_writer
            .finish_and_join(&mut self.config_sync, now_end);
        for (args, is_edit) in self.preset_sync.queue.drain(..) {
            if is_edit {
                self.config_sync.preset_edits.push(args);
            }
        }
        self.config_sync
            .observe(snap.display_snapshot, snap.workspace_snapshot, now_end);
        self.config_sync.observe_presets(snap.presets_snapshot, now_end);
        self.config_sync
            .observe_settings(snap.settings_snapshot, now_end);
        if let Err(err) = self.config_sync.sync_presets(&self.socket_path, false) {
            eprintln!("owo-mux shutdown preset sync failed: {err}");
        }
        self.config_sync.flush_now(&self.socket_path, now_end);
    }

    fn handle_res_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        id: u64,
        result: Map<String, Value>,
    ) -> Result<(), RenderError> {
        let Some(entry) = self.inflight.remove(id) else {
            self.drain_late_stream_open_reply(&result);
            return Ok(());
        };
        let wire_payload = redacted_wire_payload(&entry.kind, &result);
        let wire = self.make_wire_frame(&entry, wire_payload);
        match entry.kind {
            PendingMuxReq::ConfigGet { reset_omitted } => {
                self.on_config_get_ok(controller, wire, result, reset_omitted);
            }
            PendingMuxReq::ConfigSchema => {
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ApplyConfigSchema(result),
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::ComponentList => {
                self.buddy_service_missing = false;
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ApplyComponentList(result),
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::ServiceDiscover => {
                self.on_service_discover_ok(controller, wire, result);
            }
            PendingMuxReq::StateWatchResync => {
                self.on_state_watch_resync_ok(controller, wire, result);
            }
            PendingMuxReq::ServiceHealth => {
                self.on_service_health_ok(controller, wire, result);
            }
            PendingMuxReq::LogSubscribe => {
                self.log_subscribed = true;
                self.backoffs.log_sub_retry_after = None;
                let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::LogUnsubscribe => {
                self.log_subscribed = false;
                self.backoffs.log_sub_retry_after = None;
                let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::PluginLaunch { service_id } => {
                let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
                if service_id.eq_ignore_ascii_case("calc") && result.contains_key("wb_id") {
                    let wb_id = result
                        .get("wb_id")
                        .and_then(Value::as_str)
                        .unwrap_or("scratch")
                        .to_owned();
                    deltas.push(ControlDelta::ApplyCalcWorkbookOpen {
                        wb_id,
                        result: Ok(result),
                    });
                }
                Self::flush_deltas(controller, &mut deltas);
                if let Err(err) =
                    self.send_req("service.component.list", Map::new(), PendingMuxReq::ComponentList)
                {
                    eprintln!("owo-mux post-launch component.list failed: {err}");
                }
            }
            PendingMuxReq::ServiceStopForRestart { service_id } => {
                let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
                Self::flush_deltas(controller, &mut deltas);
                if let Err(err) = self.send_service_start(&service_id) {
                    eprintln!("owo-mux restart service.start({service_id}) failed: {err}");
                }
            }
            PendingMuxReq::ServiceStart { .. }
            | PendingMuxReq::UpdaterCheck
            | PendingMuxReq::RequestPermission { .. } => {
                self.last_health_at = None;
                let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::AuthPermList
            | PendingMuxReq::AuthPermReport
            | PendingMuxReq::AuthPermAudit
            | PendingMuxReq::AuthPermAuditForCmdR { .. }
            | PendingMuxReq::AuthPermAuditForUnlock { .. }
            | PendingMuxReq::AuthPermGuide { .. } => {
                self.on_auth_perm_ok(controller, wire, entry.kind, result);
            }
            PendingMuxReq::Workspace {
                sid,
                cwd,
                is_refresh,
                ..
            } => {
                self.on_workspace_ok(controller, wire, sid, cwd, is_refresh, result);
            }
            PendingMuxReq::AuthList
            | PendingMuxReq::AuthSwitch
            | PendingMuxReq::AuthSwitchConfirm
            | PendingMuxReq::AuthLogin
            | PendingMuxReq::AuthLogout
            | PendingMuxReq::AuthProbe => {
                self.on_auth_ok(controller, wire, entry.kind, result);
            }
            PendingMuxReq::SpeakDictationList => {
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ApplySpeakDictations(result),
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::SpeakAction { .. } => {
                self.last_speak_at = None;
                let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::CalcTabGet { wb_id } => {
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ApplyCalcTabGet {
                        wb_id,
                        result: Ok(result),
                    },
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::CalcTabEdit {
                wb_id,
                tab_id,
                client_edit_seq,
            } => {
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ApplyCalcTabEdit {
                        wb_id,
                        tab_id,
                        client_edit_seq,
                        result: Ok(result),
                    },
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::BuddyAction => {
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ApplyBuddyAmbientResult(result),
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::BuddyAsk { request_id } => {
                let decoded =
                    serde_json::from_value::<BuddyAskPayload>(Value::Object(result))
                        .map_err(|err| format!("invalid buddy.ask response: {err}"));
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ApplyBuddyAskOutcome {
                        request_id,
                        result: decoded,
                        sync_side_effects: true,
                        wake: false,
                    },
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::HelperApprove {
                approval_id,
                decision,
            } => {
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ApplyHelperApprovalOutcome {
                        approval_id,
                        result: Ok(decision),
                    },
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::StreamOpenBuddyShm => {
                self.on_buddy_shm_open_ok(controller, wire, &result);
            }
            PendingMuxReq::StreamOpenPrintShm { device_id } => {
                self.on_print_shm_open_ok(controller, wire, device_id, &result);
            }
            PendingMuxReq::PtyBoxStatus => {
                self.box_status_checked = true;
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ApplyPtydBoxes(result),
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::PtyBoxWake => {
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ApplyPtydBoxes(result),
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::PtyFolderList => {
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ApplyLivePtydFolders(result),
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::PtySessionList { requested_active } => {
                self.on_pty_session_list_ok(controller, wire, requested_active, result);
            }
            PendingMuxReq::PtySessionCreate {
                ui_session_id,
                is_auto_bootstrap,
                ..
            } => {
                self.on_pty_session_create_ok(
                    controller,
                    wire,
                    ui_session_id,
                    is_auto_bootstrap,
                    result,
                );
            }
            PendingMuxReq::PtyStreamOpen {
                ui_session_id,
                pty_session_id,
                framed,
                ..
            } => {
                self.on_pty_stream_open_ok(
                    controller,
                    wire,
                    ui_session_id,
                    pty_session_id,
                    framed,
                    &result,
                );
            }
            PendingMuxReq::PtyContextualCreate { context_key } => {
                self.on_pty_contextual_create_ok(controller, wire, context_key, result);
            }
            PendingMuxReq::PtyContextualList => {
                self.on_pty_contextual_list_ok(controller, wire, result);
            }
            PendingMuxReq::PtyContextualPromote { session_id } => {
                self.pty_refresh_queued = true;
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ClearContextualPty {
                        context_key: None,
                        session_id,
                    },
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::PtyReconnect {
                ui_session_id,
                pty_session_id,
                host_id,
            } => {
                self.on_pty_reconnect_ok(
                    controller,
                    wire,
                    ui_session_id,
                    pty_session_id,
                    host_id,
                    result,
                );
            }
            PendingMuxReq::PtyFilePush { ui_session_id } => {
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ApplyPtydFilePush {
                        ui_session_id,
                        result,
                    },
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::PtySessionSetCwd { session, .. } => {
                if self
                    .listed_session
                    .as_ref()
                    .is_some_and(|(listed_sid, _, _)| listed_sid == &session)
                {
                    self.listed_session = None;
                }
                self.backoffs.artifact_list_retry_after = None;
                let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::ArtifactList { session, pty, cwd } => {
                self.on_artifact_list_ok(controller, wire, session, pty, cwd, result);
            }
            PendingMuxReq::ArtifactOpen { session, path } => {
                let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
                if let Some(text) = result.get("preview").and_then(Value::as_str) {
                    deltas.push(ControlDelta::ApplyArtifactPreview {
                        session,
                        path,
                        preview: text.to_owned(),
                    });
                }
                deltas.push(ControlDelta::NotifyHostWake);
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::PtyArtifactPull { artifact_id } => {
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ApplyPtydArtifactPull {
                        artifact_id,
                        result: Ok(result),
                    },
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::PtyPresetSync { is_edit } => {
                self.on_pty_preset_sync_ok(controller, wire, is_edit, result);
            }
            PendingMuxReq::PtyAgentSync => {
                self.on_pty_agent_sync_ok(controller, wire, result);
            }
            PendingMuxReq::ExternalAppClose
            | PendingMuxReq::PtySessionResize
            | PendingMuxReq::PtySessionRename
            | PendingMuxReq::PtySessionMove
            | PendingMuxReq::PtySessionClose
            | PendingMuxReq::PtySessionSend
            | PendingMuxReq::PtyFolderCreate
            | PendingMuxReq::PtyFolderRename
            | PendingMuxReq::PtyFolderDelete => {
                let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
                Self::flush_deltas(controller, &mut deltas);
            }
        }
        Ok(())
    }

    fn handle_res_err<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        id: u64,
        error: ErrorObject,
    ) {
        let Some(entry) = self.inflight.remove(id) else {
            return;
        };
        let wire = self.make_wire_frame(&entry, json!({ "error": error }));
        let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
        match entry.kind {
            PendingMuxReq::LogSubscribe => {
                self.backoffs.log_sub_retry_after = Some(self.clock_now_ms.saturating_add(2_000));
            }
            PendingMuxReq::LogUnsubscribe => {
                self.log_subscribed = false;
                self.backoffs.log_sub_retry_after = None;
            }
            PendingMuxReq::StreamOpenBuddyShm => {
                self.on_buddy_shm_open_err(&mut deltas, &error);
            }
            PendingMuxReq::StreamOpenPrintShm { device_id } => {
                self.on_print_shm_open_err(&mut deltas, device_id, &error);
            }
            PendingMuxReq::Workspace {
                sid,
                cwd,
                is_refresh,
                is_explicit,
            } => {
                deltas.push(ControlDelta::ApplyWorkspacePollError {
                    sid,
                    cwd: PathBuf::from(cwd),
                    is_refresh,
                    is_explicit,
                    is_conflict: error.code == ErrorCode::Conflict,
                });
            }
            PendingMuxReq::AuthSwitch
            | PendingMuxReq::AuthSwitchConfirm
            | PendingMuxReq::AuthLogin
            | PendingMuxReq::AuthLogout
            | PendingMuxReq::AuthProbe => {
                self.refresh_auth_list_if_idle("recovery");
            }
            PendingMuxReq::BuddyAsk { request_id } => {
                deltas.push(ControlDelta::ApplyBuddyAskOutcome {
                    request_id,
                    result: Err(error.message),
                    sync_side_effects: false,
                    wake: false,
                });
            }
            PendingMuxReq::PtyFolderList => {
                eprintln!(
                    "owo-mux pty folder_list failed ({}): {}",
                    error.code, error.message
                );
            }
            PendingMuxReq::PtySessionList { .. } => {
                // Do NOT mark `pty_list_checked = true` on error — retry cleanly so
                // Mux never spawns an orphan `zsh` over live `ptyd` sessions.
                self.backoffs.pty_retry_after = Some(self.clock_now_ms.saturating_add(2_000));
                deltas.push(ControlDelta::SetLastPtydError(Some(format!(
                    "{}: {}",
                    error.code, error.message
                ))));
                eprintln!(
                    "owo-mux pty session_list failed ({}): {}",
                    error.code, error.message
                );
            }
            PendingMuxReq::PtyBoxStatus => {
                self.box_status_checked = true;
                eprintln!(
                    "owo-mux pty box_status failed ({}): {}",
                    error.code, error.message
                );
            }
            PendingMuxReq::PtyBoxWake => {
                eprintln!(
                    "owo-mux pty box_wake failed ({}): {}",
                    error.code, error.message
                );
            }
            PendingMuxReq::PtyStreamOpen {
                ui_session_id,
                pty_session_id,
                framed,
                is_contextual,
            } => {
                self.on_pty_stream_open_err(
                    &mut deltas,
                    &entry.method,
                    PtyStreamOpenErrCtx {
                        ui_session_id,
                        pty_session_id,
                        framed,
                        is_contextual,
                    },
                    &error,
                );
            }
            PendingMuxReq::PtyContextualCreate { context_key } => {
                deltas.push(ControlDelta::FailContextualEnsure {
                    context_key,
                    retry_after_ms: self.clock_now_ms.saturating_add(5_000),
                    err_msg: format!("{}: {}", error.code, error.message),
                });
                eprintln!(
                    "owo-mux contextual session_create failed ({}): {}",
                    error.code, error.message
                );
            }
            PendingMuxReq::PtyContextualList | PendingMuxReq::PtyContextualPromote { .. } => {
                eprintln!(
                    "owo-mux contextual pty request failed ({}): {}",
                    error.code, error.message
                );
            }
            PendingMuxReq::PtySessionCreate {
                ui_session_id,
                is_auto_bootstrap,
                retry_args,
            } => {
                self.on_pty_session_create_err(
                    &mut deltas,
                    &entry.method,
                    ui_session_id,
                    is_auto_bootstrap,
                    retry_args,
                    &error,
                );
            }
            PendingMuxReq::ServiceStopForRestart { service_id } => {
                let msg_low = error.message.to_ascii_lowercase();
                let already_stopped = msg_low.contains("not running")
                    || msg_low.contains("already stopped")
                    || msg_low.contains("offline");
                if already_stopped {
                    if let Err(err) = self.send_service_start(&service_id) {
                        eprintln!("owo-mux restart service.start({service_id}) failed: {err}");
                    }
                } else {
                    eprintln!(
                        "owo-mux service.stop({service_id}) rejected ({}): {}",
                        error.code, error.message
                    );
                }
            }
            PendingMuxReq::PluginLaunch { service_id } => {
                eprintln!(
                    "owo-mux plugin launch({service_id}) rejected ({}): {}",
                    error.code, error.message
                );
                deltas.push(ControlDelta::PushHelperPluginLaunchError {
                    service_id,
                    message: error.message,
                });
            }
            PendingMuxReq::ServiceStart { service_id } => {
                if service_id == "buddy" {
                    let reason = error
                        .data
                        .as_ref()
                        .and_then(|d| d.get("reason"))
                        .and_then(Value::as_str);
                    if matches!(reason, Some("unknown_component" | "cold_start_unsupported")) {
                        self.buddy_service_missing = true;
                    }
                    if reason != Some("boot_reconciling") {
                        self.fail_deferred_buddy_asks_into(&mut deltas, &error.message);
                    }
                } else if service_id == "calc" {
                    deltas.push(ControlDelta::PushHelperPluginLaunchError {
                        service_id: service_id.clone(),
                        message: error.message.clone(),
                    });
                }
                eprintln!(
                    "owo-mux service.start({service_id}) rejected ({}): {}",
                    error.code, error.message
                );
            }
            PendingMuxReq::UpdaterCheck => {
                eprintln!(
                    "owo-mux updater.check rejected ({}): {}",
                    error.code, error.message
                );
            }
            PendingMuxReq::SpeakAction { action } => {
                eprintln!(
                    "owo-mux speak.{action} rejected ({}): {}",
                    error.code, error.message
                );
            }
            PendingMuxReq::CalcTabGet { wb_id } => {
                deltas.push(ControlDelta::ApplyCalcTabGet {
                    wb_id,
                    result: Err(error.message),
                });
            }
            PendingMuxReq::CalcTabEdit {
                wb_id,
                tab_id,
                client_edit_seq,
            } => {
                deltas.push(ControlDelta::ApplyCalcTabEdit {
                    wb_id,
                    tab_id,
                    client_edit_seq,
                    result: Err((error.code, error.message)),
                });
            }
            PendingMuxReq::RequestPermission {
                service_id,
                permission,
            } => {
                eprintln!(
                    "owo-mux {service_id}.request_permission({permission}) rejected ({}): {}",
                    error.code, error.message
                );
            }
            PendingMuxReq::AuthPermReport
            | PendingMuxReq::AuthPermList
            | PendingMuxReq::AuthPermAudit
            | PendingMuxReq::AuthPermAuditForCmdR { .. }
            | PendingMuxReq::AuthPermAuditForUnlock { .. }
            | PendingMuxReq::AuthPermGuide { .. } => {
                self.on_auth_perm_err(controller, &mut deltas, &entry.method, entry.kind, &error);
            }
            PendingMuxReq::PtyReconnect {
                ui_session_id,
                host_id,
                ..
            } => {
                deltas.push(ControlDelta::ApplyPtydReconnectError {
                    ui_session_id,
                    host_id,
                });
            }
            PendingMuxReq::PtyFilePush { .. } => {
                eprintln!("owo-mux pty file_push rejected: {}", error.message);
            }
            PendingMuxReq::PtySessionSetCwd { session, .. } => {
                eprintln!(
                    "owo-mux pty session_set_cwd rejected for {session} ({}): {}",
                    error.code, error.message
                );
            }
            PendingMuxReq::ArtifactList { session, pty, cwd } => {
                self.listed_session = None;
                self.backoffs.artifact_list_retry_after =
                    Some(self.clock_now_ms.saturating_add(2_000));
                eprintln!("Artifact list unavailable for {session}: {}", error.message);
                deltas.push(ControlDelta::ApplyArtifactListError {
                    session,
                    pty,
                    cwd,
                    err_msg: format!("Files unavailable ({})", error.code),
                });
            }
            PendingMuxReq::ArtifactOpen { session, path } => {
                deltas.push(ControlDelta::ApplyArtifactPreview {
                    session,
                    path,
                    preview: format!(
                        "Cannot open artifact ({}). {}. Check OwO Control.",
                        error.code, error.message
                    ),
                });
                deltas.push(ControlDelta::NotifyHostWake);
            }
            PendingMuxReq::HelperApprove { approval_id, .. } => {
                deltas.push(ControlDelta::ApplyHelperApprovalOutcome {
                    approval_id,
                    result: Err(format!("{}: {}", error.code, error.message)),
                });
            }
            PendingMuxReq::PtyArtifactPull { artifact_id } => {
                deltas.push(ControlDelta::ApplyPtydArtifactPull {
                    artifact_id,
                    result: Err(error.message),
                });
            }
            PendingMuxReq::PtyPresetSync { is_edit } => {
                let msg = format!("{}: {}", error.code, error.message);
                self.preset_sync.rollback_failed_into_deltas(
                    &mut deltas,
                    &mut self.config_sync,
                    &mut self.pty_refresh_queued,
                    &mut self.bootstrapped_initial_pty,
                    is_edit,
                    &msg,
                );
                eprintln!("owo-mux preset sync: {msg}");
            }
            PendingMuxReq::PtyAgentSync => {
                let permanent = matches!(
                    error.code,
                    ErrorCode::MethodNotFound | ErrorCode::InvalidParams
                );
                if permanent {
                    self.agents_loaded = true;
                } else {
                    self.backoffs.agent_sync_retry_after =
                        Some(self.clock_now_ms.saturating_add(5_000));
                }
                deltas.push(ControlDelta::ReloadAgentRegistryFromOwoHome);
                eprintln!("owo-mux agent sync error ({})", error.code);
            }
            _ => {}
        }
        Self::flush_deltas(controller, &mut deltas);
    }

    fn send_config_get(&mut self) -> Result<u64, CtlError> {
        self.send_config_get_with_reset(false)
    }

    fn send_config_get_with_reset(&mut self, reset_omitted: bool) -> Result<u64, CtlError> {
        self.send_req(
            "config.get",
            Map::new(),
            PendingMuxReq::ConfigGet { reset_omitted },
        )
    }

    fn flush_config_sync_and_undo(
        &mut self,
        display_snapshot: crate::runtime_bridge::PersistedDisplayState,
        workspace_snapshot: Option<crate::shell::PersistedMuxWorkspace>,
        print_dismissal_gen: u64,
        presets_snapshot: crate::runtime_bridge::PersistedSessionPresetsState,
        settings_snapshot: std::collections::BTreeMap<String, Value>,
    ) -> Option<u64> {
        let now_cfg = self.clock_now_ms;
        if self
            .config_writer
            .poll_completions(&mut self.config_sync, now_cfg)
        {
            if let Err(err) = self.send_config_get_with_reset(true) {
                eprintln!("owo-mux post-undo config.get failed: {err}");
            }
        }
        let acked_gen = self.config_sync.take_acked_print_dismissal_gen();
        let mut undo_consumed = false;
        while let Some(undo_act) = self.pending_undo_queue.front() {
            if self
                .config_writer
                .send_undo(undo_act, &mut self.config_sync)
            {
                let _ = self.pending_undo_queue.pop_front();
                undo_consumed = true;
            } else {
                break;
            }
        }
        if undo_consumed {
            // Re-arm baselines to the undone UI state so `observe*` does not re-queue a stale
            // `config.set` on top of the cancelled debounce or in-flight `config.undo`.
            self.config_sync.arm_display_baseline(display_snapshot);
            if let Some(ws) = workspace_snapshot {
                self.config_sync.arm_workspace_baseline(ws);
            }
            self.config_sync.arm_presets_baseline(presets_snapshot);
            self.config_sync.arm_settings_baseline(settings_snapshot);
        } else {
            self.config_sync
                .observe(display_snapshot, workspace_snapshot, now_cfg);
            self.config_sync
                .note_pending_print_dismissal_gen(print_dismissal_gen);
            self.config_sync.observe_presets(presets_snapshot, now_cfg);
            self.config_sync
                .observe_settings(settings_snapshot, now_cfg);
        }
        acked_gen
    }

    fn on_config_get_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        result: Map<String, Value>,
        reset_omitted: bool,
    ) {
        let rev = result.get("config_rev").and_then(Value::as_u64);
        self.config_sync.note_config_rev(rev);
        let apply_outcome = if let Some(Value::Object(cfg_map)) = result.get("config") {
            if let Ok(mut ctrl) = controller.lock() {
                ctrl.runtime_mut().record_wire_frame_record(wire);
                let guard = ctrl.runtime_mut();
                let (live, apply_res) = guard.apply_config_get_snapshot(
                    cfg_map,
                    rev,
                    reset_omitted,
                    &self.config_sync,
                );
                let local_ws = guard.persisted_workspace_state();
                self.config_sync.on_remote_config_applied(
                    &live,
                    guard.persisted_display_state(),
                    local_ws.clone(),
                );
                if !reset_omitted && guard.has_unsynced_print_dismissals() {
                    self.config_sync
                        .reconcile_unsynced_workspace_after_remote_apply(
                            cfg_map.get("mux.workspace"),
                            &local_ws,
                            guard.print_dismissal_gen(),
                            self.clock_now_ms,
                        );
                }
                self.config_sync
                    .on_remote_presets_applied(guard.persisted_session_presets_state());
                self.config_sync
                    .arm_settings_baseline(guard.persisted_settings_state());
                Some(apply_res.map(|_| ()).map_err(|err| err.to_string()))
            } else {
                None
            }
        } else {
            let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
            Self::flush_deltas(controller, &mut deltas);
            None
        };
        if let Some(res) = apply_outcome {
            match res {
                Ok(()) => {
                    if let Some(r) = rev {
                        self.publish_mux_applied_config(r);
                    }
                }
                Err(err_msg) => {
                    self.publish_mux_config_apply_error(rev, &err_msg);
                }
            }
        }
    }

    fn on_service_discover_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        result: Map<String, Value>,
    ) {
        self.buddy_service_missing = false;
        let print_disc_on = service_entry_is_online(&result, "products", "print", true);
        let reset_print_backoff = print_disc_on && !self.print_online;
        if reset_print_backoff {
            self.print_online = true;
        }
        let mut deltas = vec![
            ControlDelta::RecordWireFrame(wire),
            ControlDelta::ApplyServiceDiscover(result),
        ];
        if reset_print_backoff {
            deltas.push(ControlDelta::ResetPrintShmBackoff);
        }
        Self::flush_deltas(controller, &mut deltas);
    }

    fn handle_resync_required(&mut self, sync_cursor: &mut SyncCursor) -> Result<(), RenderError> {
        sync_cursor.clear_resync();
        self.send_config_get()?;
        self.send_req("service.health", Map::new(), PendingMuxReq::ServiceHealth)?;
        self.send_req(
            "service.component.list",
            Map::new(),
            PendingMuxReq::ComponentList,
        )?;
        let watch_resync = match serde_json::to_value(&StateWatchParams {
            service_id: None,
            key: None,
            host_id: None,
            hub_epoch: None,
            since_seq: None,
        }) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        };
        self.send_req(
            "state.watch",
            watch_resync,
            PendingMuxReq::StateWatchResync,
        )?;
        Ok(())
    }

    fn on_state_watch_resync_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        result: Map<String, Value>,
    ) {
        if let Ok(mut ctrl) = controller.lock() {
            let guard = ctrl.runtime_mut();
            guard.record_wire_frame_record(wire);
            if let Some(entries) = result.get("snapshot").and_then(Value::as_array) {
                guard.workspace_mut().clear_permissions_for_resync();
                for entry in entries {
                    if let Some(obj) = entry.as_object() {
                        match obj.get("service_id").and_then(Value::as_str) {
                            Some("buddy") => {
                                self.buddy_seen = true;
                                self.buddy_online = true;
                            }
                            Some("ptyd") => {
                                self.ptyd_seen = true;
                                self.ptyd_online = true;
                            }
                            Some("print") => {
                                if !self.print_online {
                                    guard.reset_print_shm_backoff();
                                }
                                self.print_online = true;
                            }
                            _ => {}
                        }
                    }
                }
                guard.apply_state_watch_snapshot(entries, true);
            }
        }
    }

    fn send_service_start(&mut self, service_id: &str) -> Result<u64, CtlError> {
        let mut params = Map::new();
        params.insert("service_id".into(), Value::String(service_id.to_owned()));
        self.send_req(
            "service.start",
            params,
            PendingMuxReq::ServiceStart {
                service_id: service_id.to_owned(),
            },
        )
    }

    fn request_plugin_launch(
        &mut self,
        service_id: &str,
        action: Option<&str>,
    ) -> Result<u64, CtlError> {
        if let Some(act) = action.filter(|s| !s.trim().is_empty()) {
            self.send_service_call_empty(
                service_id,
                act,
                PendingMuxReq::PluginLaunch {
                    service_id: service_id.to_owned(),
                },
            )
        } else {
            let mut params = Map::new();
            params.insert("service_id".into(), Value::String(service_id.to_owned()));
            self.send_req(
                "service.start",
                params,
                PendingMuxReq::PluginLaunch {
                    service_id: service_id.to_owned(),
                },
            )
        }
    }

    fn request_external_app_close(&mut self, service_id: &str) -> Result<u64, CtlError> {
        self.send_service_call_empty(service_id, "close", PendingMuxReq::ExternalAppClose)
    }

    fn poll_health_and_log_sub(
        &mut self,
        deltas: &mut Vec<ControlDelta>,
        wire_inspector_open: bool,
        force_owod_refresh: bool,
        is_live_ws: bool,
        active_ui_id: &str,
    ) {
        let now_ms = self.clock_now_ms;
        // Lazy `log.subscribe` / `log.unsubscribe` gated strictly on Wire Inspector visibility.
        if !wire_inspector_open {
            self.backoffs.log_sub_retry_after = None;
        }
        let log_sub_retry_ready = self
            .backoffs
            .log_sub_retry_after
            .is_none_or(|t| now_ms >= t);
        let log_sub_req = match next_wire_log_sub_action(
            wire_inspector_open,
            self.log_subscribed,
            self.inflight.is_in_flight(InflightSlotKey::LogSubscription),
        ) {
            WireLogSubAction::Subscribe if log_sub_retry_ready => {
                Some(("log.subscribe", PendingMuxReq::LogSubscribe))
            }
            WireLogSubAction::Unsubscribe => {
                Some(("log.unsubscribe", PendingMuxReq::LogUnsubscribe))
            }
            _ => None,
        };
        if let Some((method, kind)) = log_sub_req {
            if let Err(err) = self.send_req(method, Map::new(), kind) {
                eprintln!("owo-mux {method} dispatch failed: {err}");
            }
        }

        if force_owod_refresh {
            self.last_health_at = None;
            self.last_auth_at = None;
            self.last_speak_at = None;
            self.backoffs.pty_retry_after = None;
            self.backoffs.shm_retry_after = None;
            self.backoffs.shm.on_handshake_complete();
            deltas.push(ControlDelta::ResetPrintShmBackoff);
            for (method, kind) in [
                ("config.schema", PendingMuxReq::ConfigSchema),
                ("service.component.list", PendingMuxReq::ComponentList),
                ("service.discover", PendingMuxReq::ServiceDiscover),
            ] {
                if let Err(err) = self.send_req(method, Map::new(), kind) {
                    eprintln!("owo-mux refresh {method} failed: {err}");
                }
            }
            if let Err(err) = self.send_config_get() {
                eprintln!("owo-mux refresh config.get failed: {err}");
            }
            if is_live_ws
                && self.ptyd_seen
                && !self.inflight.is_in_flight(InflightSlotKey::PtyFolderList)
            {
                if let Err(err) = self.send_service_call_empty(
                    "ptyd",
                    "folder_list",
                    PendingMuxReq::PtyFolderList,
                ) {
                    eprintln!("owo-mux refresh ptyd.folder_list failed: {err}");
                }
            }
            if is_live_ws
                && self.ptyd_seen
                && !self.inflight.is_in_flight(InflightSlotKey::PtySessionList)
            {
                if let Err(err) = self.send_service_call_empty(
                    "ptyd",
                    "session_list",
                    PendingMuxReq::PtySessionList {
                        requested_active: active_ui_id.to_owned(),
                    },
                ) {
                    eprintln!("owo-mux refresh ptyd.session_list failed: {err}");
                }
            }
            if is_live_ws
                && self.ptyd_seen
                && !self.inflight.is_in_flight(InflightSlotKey::PtyBoxStatus)
            {
                if let Err(err) = self.send_service_call_empty(
                    "ptyd",
                    "box_status",
                    PendingMuxReq::PtyBoxStatus,
                ) {
                    eprintln!("owo-mux refresh ptyd.box_status failed: {err}");
                }
            }
        }

        if !self.inflight.is_in_flight(InflightSlotKey::ServiceHealth)
            && self
                .last_health_at
                .is_none_or(|t| now_ms.saturating_sub(t) >= 2_000)
        {
            match self.send_req("service.health", Map::new(), PendingMuxReq::ServiceHealth) {
                Ok(_) => {
                    self.last_health_at = Some(now_ms);
                }
                Err(err) => eprintln!("owo-mux service.health dispatch failed: {err}"),
            }
        }
    }

    fn on_service_health_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        result: Map<String, Value>,
    ) {
        let mut close_buddy_sid: Option<u32> = None;
        let mut close_print_sid: Option<u32> = None;
        if let Ok(mut ctrl) = controller.lock() {
            let guard = ctrl.runtime_mut();
            guard.record_wire_frame_record(wire);
            let (auth_on, speak_on, ptyd_on, buddy_now_on) =
                guard.apply_service_health_for_bridge(&result);
            let print_now_on = service_entry_is_online(&result, "services", "print", false);
            let prev_auth_online = self.auth_online;
            self.auth_online = auth_on;
            if auth_on && !prev_auth_online {
                guard.workspace_mut().invalidate_remote_poll();
            }
            self.speak_online = speak_on;
            let prev_ptyd_online = self.ptyd_online;
            self.ptyd_online = ptyd_on;
            guard.set_single_owner_online(self.auth_online, self.ptyd_online);
            if ptyd_on {
                if !prev_ptyd_online {
                    self.backoffs.artifact_list_retry_after = None;
                    self.pty_list_checked = false;
                    self.pty_refresh_queued = true;
                    self.backoffs.pty.on_handshake_complete();
                    self.backoffs.pty_retry_after = None;
                }
                self.ptyd_seen = true;
            } else if prev_ptyd_online {
                self.ptyd_seen = false;
                self.pty_list_checked = false;
                let dropped = self.inflight.drop_pty_on_ptyd_offline();
                self.pty_stream_ids.clear();
                guard.on_ptyd_disconnected();
                let offline_deltas = collect_ptyd_offline_deltas(
                    dropped,
                    self.clock_now_ms.saturating_add(1_000),
                );
                if !offline_deltas.is_empty() {
                    guard.apply_control_deltas(offline_deltas);
                }
                self.backoffs.pty.on_handshake_complete();
            }
            if buddy_now_on && !self.buddy_online {
                self.buddy_service_missing = false;
                self.buddy_seen = true;
                self.backoffs.shm.on_handshake_complete();
                self.backoffs.shm_retry_after = None;
            } else if !buddy_now_on && self.buddy_online {
                close_buddy_sid = self.shm_stream_id.take();
                guard.detach_shm();
            }
            self.buddy_online = buddy_now_on;
            if print_now_on && !self.print_online {
                guard.reset_print_shm_backoff();
            } else if !print_now_on && self.print_online {
                close_print_sid = guard.detach_print_shm();
                guard.set_last_print_shm_error(None);
                if close_print_sid.is_some() {
                    guard.notify_host_wake();
                }
            }
            self.print_online = print_now_on;
        }
        if let Some(old_sid) = close_buddy_sid {
            self.send_stream_close(old_sid, "buddy_offline");
        }
        if let Some(old_sid) = close_print_sid {
            self.send_stream_close(old_sid, "print_offline");
        }
    }

    fn dispatch_monitor_action<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        deltas: &mut Vec<ControlDelta>,
        mon_action: MonitorAction,
        active_ui_id: &str,
        active_cwd: &str,
    ) {
        match mon_action {
            MonitorAction::UpdateNow => {
                if let Err(err) =
                    self.send_service_call_empty("updater", "check", PendingMuxReq::UpdaterCheck)
                {
                    eprintln!("owo-mux updater.check dispatch failed: {err}");
                }
            }
            MonitorAction::RestartService { service_id, online } => {
                if online {
                    let mut svc_params = Map::new();
                    svc_params.insert("service_id".into(), Value::String(service_id.clone()));
                    if let Err(err) = self.send_req(
                        "service.stop",
                        svc_params,
                        PendingMuxReq::ServiceStopForRestart {
                            service_id: service_id.clone(),
                        },
                    ) {
                        eprintln!("owo-mux service.stop({service_id}) failed: {err}");
                    }
                } else if let Err(err) = self.send_service_start(&service_id) {
                    eprintln!("owo-mux service.start({service_id}) failed: {err}");
                }
            }
            MonitorAction::RequestPermission {
                service_id,
                permission,
                mode,
            } => {
                let mut params = Map::new();
                params.insert("service_id".into(), Value::String(service_id.clone()));
                params.insert("action".into(), Value::String("request_permission".into()));
                params.insert(
                    "arguments".into(),
                    json!({ "permission": permission, "mode": mode }),
                );
                params.insert("timeout_ms".into(), Value::from(15_000_u64));
                if let Err(err) = self.send_req(
                    "service.call",
                    params,
                    PendingMuxReq::RequestPermission {
                        service_id: service_id.clone(),
                        permission: permission.clone(),
                    },
                ) {
                    eprintln!("owo-mux {service_id}.request_permission dispatch failed: {err}");
                }
                if mode == "open_settings" && self.auth_online {
                    let bundle_id = canonical_bundle_id_for_service(&service_id);
                    if let Err(err) = self.send_auth_perm_call(
                        "perm_guide",
                        json!({
                            "host_id": "local",
                            "bundle_id": bundle_id,
                            "permission": permission,
                        }),
                        PendingMuxReq::AuthPermGuide {
                            bundle_id,
                            permission,
                            open_settings: false,
                            unlock_folder: None,
                        },
                    ) {
                        eprintln!("owo-mux auth.perm_guide dispatch failed: {err}");
                    }
                }
            }
            MonitorAction::RefreshPermissions => {
                let recheck_target =
                    Self::with_controller_lock(controller, deltas, |guard| {
                        let target = guard.take_recheck_tcc_unlock_target(Path::new(active_cwd));
                        if target.is_some() {
                            self.listed_session = None;
                        }
                        target
                    })
                    .flatten();
                // Probe strictly outside `controller.lock()`.
                let probe_outcome = recheck_target.map(|(folder, slug, probe_fn)| {
                    let probe_path = Path::new(active_cwd);
                    (folder, slug, probe_fn(probe_path))
                });
                let report_entries =
                    Self::with_controller_lock(controller, deltas, |guard| {
                        guard.finish_recheck_tcc_probe(
                            active_ui_id,
                            Path::new(active_cwd),
                            probe_outcome,
                        )
                    })
                    .unwrap_or_default();
                if !report_entries.is_empty() {
                    if let Err(err) = self.send_mux_perm_report(report_entries) {
                        eprintln!("owo-mux auth.perm_report dispatch failed: {err}");
                    }
                } else if let Err(err) = self.send_auth_perm_call(
                    "perm_list",
                    json!({ "host_id": "local" }),
                    PendingMuxReq::AuthPermList,
                ) {
                    eprintln!("owo-mux auth.perm_list dispatch failed: {err}");
                }
            }
            MonitorAction::AuditPermissions => {
                if let Err(err) = self.send_auth_perm_call(
                    "perm_audit",
                    json!({ "host_id": "local" }),
                    PendingMuxReq::AuthPermAudit,
                ) {
                    eprintln!("owo-mux auth.perm_audit dispatch failed: {err}");
                }
            }
            MonitorAction::OpenPermissionGuide {
                bundle_id,
                permission,
                open_settings,
            } => {
                if let Err(err) = self.send_auth_perm_call(
                    "perm_guide",
                    json!({
                        "host_id": "local",
                        "bundle_id": bundle_id,
                        "permission": permission,
                    }),
                    PendingMuxReq::AuthPermGuide {
                        bundle_id,
                        permission,
                        open_settings,
                        unlock_folder: None,
                    },
                ) {
                    eprintln!("owo-mux auth.perm_guide dispatch failed: {err}");
                }
            }
            MonitorAction::UnlockFolderScope {
                bundle_id,
                permission,
                folder_label,
            } => {
                let known_offenders: Vec<String> =
                    Self::with_controller_lock(controller, deltas, |guard| {
                        guard.dr_unstable_offenders_for_bundle(&bundle_id)
                    })
                    .unwrap_or_default();
                if !known_offenders.is_empty() {
                    let blocked = build_dr_blocked_unlock_guide(
                        &bundle_id,
                        &permission,
                        &folder_label,
                        &known_offenders,
                    );
                    deltas.push(ControlDelta::SetActivePermissionGuide(blocked));
                } else if let Err(err) = self.send_auth_perm_call(
                    "perm_audit",
                    json!({ "host_id": "local" }),
                    PendingMuxReq::AuthPermAuditForUnlock {
                        bundle_id: bundle_id.clone(),
                        permission: permission.clone(),
                        folder_label: folder_label.clone(),
                    },
                ) {
                    eprintln!("owo-mux auth.perm_audit (unlock) dispatch failed: {err}");
                    let blocked = build_dr_blocked_unlock_guide(
                        &bundle_id,
                        &permission,
                        &folder_label,
                        &[format!("DR audit dispatch failed: {err}")],
                    );
                    deltas.push(ControlDelta::SetActivePermissionGuide(blocked));
                }
            }
            MonitorAction::OpenGuideSettingsUrl => {
                let pending_open = Self::with_controller_lock(controller, deltas, |guard| {
                    guard.pending_settings_url_open()
                })
                .flatten();
                if let Some((mut guide, opener)) = pending_open {
                    open_guide_settings_url_note(opener.as_ref(), &mut guide);
                    deltas.push(ControlDelta::SetActivePermissionGuide(guide));
                }
            }
        }
    }

    fn send_auth_perm_call(
        &mut self,
        action: &str,
        arguments: Value,
        kind: PendingMuxReq,
    ) -> Result<u64, CtlError> {
        let timeout_ms: u64 = if action == "perm_audit" {
            15_000
        } else {
            10_000
        };
        let mut params = Map::new();
        params.insert("service_id".into(), Value::String("auth".into()));
        params.insert("action".into(), Value::String(action.to_owned()));
        params.insert("arguments".into(), arguments);
        params.insert("timeout_ms".into(), Value::from(timeout_ms));
        self.send_req("service.call", params, kind)
    }

    fn send_mux_perm_report(
        &mut self,
        entries: Vec<MuxTccProbeEntry>,
    ) -> Result<u64, CtlError> {
        let perms_json: Vec<Value> = entries
            .into_iter()
            .map(|e| json!({ "permission": e.permission, "status": e.status }))
            .collect();
        self.send_auth_perm_call(
            "perm_report",
            json!({
                "host_id": "local",
                "bundle_id": "dev.owo.mux",
                "permissions": perms_json,
            }),
            PendingMuxReq::AuthPermReport,
        )
    }

    fn bootstrap_mux_permissions(
        &mut self,
        report_entries: Vec<MuxTccProbeEntry>,
        needs_dr_audit_fallback: bool,
    ) {
        if self.auth_online && !self.mux_perms_bootstrapped {
            self.mux_perms_bootstrapped = true;
            if !report_entries.is_empty() {
                if let Err(err) = self.send_mux_perm_report(report_entries) {
                    eprintln!("owo-mux startup auth.perm_report dispatch failed: {err}");
                }
            } else if let Err(err) = self.send_auth_perm_call(
                "perm_list",
                json!({ "host_id": "local" }),
                PendingMuxReq::AuthPermList,
            ) {
                eprintln!("owo-mux startup auth.perm_list dispatch failed: {err}");
            }
        } else if !self.auth_online {
            self.mux_perms_bootstrapped = false;
            self.mux_dr_audit_fallback_sent = false;
        }
        if self.auth_online
            && !self.mux_dr_audit_fallback_sent
            && !self.inflight.is_in_flight(InflightSlotKey::CmdRAudit)
            && needs_dr_audit_fallback
        {
            self.mux_dr_audit_fallback_sent = true;
            if let Err(err) = self.send_auth_perm_call(
                "perm_audit",
                json!({ "host_id": "local" }),
                PendingMuxReq::AuthPermAudit,
            ) {
                eprintln!("owo-mux fallback auth.perm_audit dispatch failed: {err}");
            }
        }
    }

    /// Performs a single user-initiated `read_dir` probe off-lock when explicit `⌘R` hits a
    /// `PermissionUnapproved` protected folder, submitting `auth.perm_report` (`granted` or
    /// `denied`) and syncing the local gate. Never called on background ticks.
    fn try_cmd_r_tcc_unlock<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        active_ui_id: &str,
        effective_ws_cwd: &str,
        folder: TccProtectedFolder,
        folder_probe: &crate::workspace_data_engine::TccFolderProbe,
    ) -> TccGateDecision {
        let Some(slug) = folder.permission_slug() else {
            return TccGateDecision::Paused {
                folder,
                reason: TccGateBlockReason::PermissionUnapproved,
            };
        };
        let probe_path = Path::new(effective_ws_cwd);
        let read_res = folder_probe(probe_path);
        let outcome = if let Ok(mut ctrl) = controller.lock() {
            let guard = ctrl.runtime_mut();
            match read_res {
                Ok(()) => {
                    if guard.unlock_tcc_scope(folder) {
                        guard.workspace_mut().observe_tcc_probe_success(probe_path);
                        guard.trigger_live_refresh();
                        let mut entries = guard.mux_tcc_report_entries();
                        entries.retain(|e| e.permission != slug);
                        entries.push(MuxTccProbeEntry {
                            permission: slug.to_owned(),
                            status: "granted".to_owned(),
                        });
                        Some((true, entries))
                    } else {
                        None
                    }
                }
                Err(err) if is_permission_denied_io_error(&err) => {
                    guard.record_tcc_scope_paused(
                        active_ui_id,
                        probe_path,
                        folder,
                        TccGateBlockReason::EpermLatched,
                    );
                    guard.workspace_mut().record_remote_tcc_pause_key(
                        active_ui_id,
                        effective_ws_cwd,
                        folder,
                        TccGateBlockReason::EpermLatched,
                    );
                    guard.notify_host_wake();
                    let mut entries = guard.mux_tcc_report_entries();
                    entries.retain(|e| e.permission != slug);
                    entries.push(MuxTccProbeEntry {
                        permission: slug.to_owned(),
                        status: "denied".to_owned(),
                    });
                    Some((false, entries))
                }
                Err(_) => None,
            }
        } else {
            None
        };
        if let Some((granted, report_entries)) = outcome {
            if let Err(err) = self.send_mux_perm_report(report_entries) {
                eprintln!("owo-mux cmd+r auth.perm_report dispatch failed: {err}");
            }
            if granted {
                self.listed_session = None;
                return TccGateDecision::Allowed;
            }
            return TccGateDecision::Paused {
                folder,
                reason: TccGateBlockReason::EpermLatched,
            };
        }
        TccGateDecision::Paused {
            folder,
            reason: TccGateBlockReason::PermissionUnapproved,
        }
    }

    fn on_auth_perm_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        kind: PendingMuxReq,
        result: Map<String, Value>,
    ) {
        match kind {
            PendingMuxReq::AuthPermList => {
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ApplyAuthPermissionsPayload(result),
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
            PendingMuxReq::AuthPermReport | PendingMuxReq::AuthPermAudit => {
                let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
                Self::flush_deltas(controller, &mut deltas);
                if let Err(err) = self.send_auth_perm_call(
                    "perm_list",
                    json!({ "host_id": "local" }),
                    PendingMuxReq::AuthPermList,
                ) {
                    eprintln!("owo-mux post-perm auth.perm_list dispatch failed: {err}");
                }
            }
            PendingMuxReq::AuthPermAuditForCmdR { sid, cwd } => {
                let dr_verified = verify_unlock_dr_audit(&result, "dev.owo.mux");
                if let Ok(mut ctrl) = controller.lock() {
                    let guard = ctrl.runtime_mut();
                    guard.record_wire_frame_record(wire);
                    guard.on_cmd_r_audit_ok(&result, dr_verified.is_ok(), sid, cwd);
                }
                if let Err(err) = self.send_auth_perm_call(
                    "perm_list",
                    json!({ "host_id": "local" }),
                    PendingMuxReq::AuthPermList,
                ) {
                    eprintln!("owo-mux post-cmd+r-audit auth.perm_list dispatch failed: {err}");
                }
            }
            PendingMuxReq::AuthPermAuditForUnlock {
                bundle_id,
                permission,
                folder_label,
            } => match verify_unlock_dr_audit(&result, &bundle_id) {
                Err(offenders) => {
                    let blocked = build_dr_blocked_unlock_guide(
                        &bundle_id,
                        &permission,
                        &folder_label,
                        &offenders,
                    );
                    let mut deltas = vec![
                        ControlDelta::RecordWireFrame(wire),
                        ControlDelta::SetActivePermissionGuide(blocked),
                    ];
                    Self::flush_deltas(controller, &mut deltas);
                }
                Ok(()) => {
                    if let Ok(mut ctrl) = controller.lock() {
                        let guard = ctrl.runtime_mut();
                        guard.record_wire_frame_record(wire);
                        guard.merge_auth_permissions_items(&result);
                        guard.workspace_mut().set_tcc_dr_state(TccDrState::Stable);
                    }
                    if let Err(err) = self.send_auth_perm_call(
                        "perm_list",
                        json!({ "host_id": "local" }),
                        PendingMuxReq::AuthPermList,
                    ) {
                        eprintln!(
                            "owo-mux post-unlock-audit auth.perm_list dispatch failed: {err}"
                        );
                    }
                    if let Err(err) = self.send_auth_perm_call(
                        "perm_guide",
                        json!({
                            "host_id": "local",
                            "bundle_id": bundle_id,
                            "permission": permission,
                        }),
                        PendingMuxReq::AuthPermGuide {
                            bundle_id,
                            permission,
                            open_settings: true,
                            unlock_folder: Some(folder_label),
                        },
                    ) {
                        eprintln!("owo-mux auth.perm_guide (unlock) dispatch failed: {err}");
                    }
                }
            },
            PendingMuxReq::AuthPermGuide {
                open_settings,
                unlock_folder,
                ..
            } => {
                let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
                if let Some(mut guide) =
                    parse_perm_guide_response(&result, unlock_folder, false, None)
                {
                    let should_open = open_settings
                        && guide.permission != "code_signing"
                        && guide.dr_stable != Some(false);
                    if should_open {
                        let opener = controller
                            .lock()
                            .ok()
                            .and_then(|c| c.runtime().permission_url_opener());
                        open_guide_settings_url_note(opener.as_ref(), &mut guide);
                    }
                    deltas.push(ControlDelta::SetActivePermissionGuide(guide));
                }
                Self::flush_deltas(controller, &mut deltas);
            }
            _ => {}
        }
    }

    fn on_auth_perm_err<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        deltas: &mut Vec<ControlDelta>,
        method: &str,
        kind: PendingMuxReq,
        error: &ErrorObject,
    ) {
        match kind {
            PendingMuxReq::AuthPermReport => {
                eprintln!(
                    "owo-mux auth.perm_report rejected ({}): {}",
                    error.code, error.message
                );
                if let Err(err) = self.send_auth_perm_call(
                    "perm_list",
                    json!({ "host_id": "local" }),
                    PendingMuxReq::AuthPermList,
                ) {
                    eprintln!("owo-mux fallback auth.perm_list dispatch failed: {err}");
                }
            }
            PendingMuxReq::AuthPermList | PendingMuxReq::AuthPermAudit => {
                eprintln!(
                    "owo-mux auth permission RPC '{method}' rejected ({}): {}",
                    error.code, error.message
                );
            }
            PendingMuxReq::AuthPermAuditForCmdR { .. } => {
                eprintln!(
                    "owo-mux cmd+r auth.perm_audit rejected ({}): {}",
                    error.code, error.message
                );
            }
            PendingMuxReq::AuthPermAuditForUnlock {
                bundle_id,
                permission,
                folder_label,
            } => {
                eprintln!(
                    "owo-mux auth.perm_audit for unlock({bundle_id}, {permission}) rejected ({}): {}",
                    error.code, error.message
                );
                let blocked = build_dr_blocked_unlock_guide(
                    &bundle_id,
                    &permission,
                    &folder_label,
                    &[format!("DR audit failed ({})", error.code)],
                );
                deltas.push(ControlDelta::SetActivePermissionGuide(blocked));
            }
            PendingMuxReq::AuthPermGuide {
                bundle_id,
                permission,
                open_settings,
                unlock_folder,
            } => {
                eprintln!(
                    "owo-mux auth.perm_guide({bundle_id}, {permission}) rejected ({}): {}",
                    error.code, error.message
                );
                let unknown_folder_slug = unlock_folder.is_some()
                    && error.code == ErrorCode::InvalidParams
                    && error.message.contains("unknown permission");
                if let (Some(folder_label), true) = (unlock_folder, unknown_folder_slug) {
                    let mut guide = build_fallback_folder_unlock_guide(
                        &bundle_id,
                        &permission,
                        &folder_label,
                        None,
                    );
                    if open_settings {
                        let opener = controller
                            .lock()
                            .ok()
                            .and_then(|c| c.runtime().permission_url_opener());
                        open_guide_settings_url_note(opener.as_ref(), &mut guide);
                    }
                    deltas.push(ControlDelta::SetActivePermissionGuide(guide));
                } else {
                    let err_guide = build_perm_guide_error_state(
                        &bundle_id,
                        &permission,
                        &format!("{}: {}", error.code, error.message),
                    );
                    deltas.push(ControlDelta::SetActivePermissionGuide(err_guide));
                }
            }
            _ => {}
        }
    }

    fn poll_workspace_projection<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        deltas: &mut Vec<ControlDelta>,
        workspace_refresh: Option<(String, String)>,
        workspace_refresh_all: bool,
        workspace_refresh_gate: Option<WorkspaceRefreshGateSnapshot>,
        uncached_session_cwds: Option<crate::runtime_bridge::OffLockSessionCwdBatch>,
    ) {
        let mut urgent_refresh: Option<(String, PathBuf)> = None;
        let mut urgent_tcc_pause = None;
        if let Some((ref_sid, ref_cwd)) = workspace_refresh {
            let (mut ws_tcc_decision, snap_probe, snap_gate, snap_folder_probe) =
                match workspace_refresh_gate {
                    Some(g) => (g.decision, Some(g.probe), Some(g.gate), Some(g.folder_probe)),
                    None => (fail_closed_mux_gate_decision(Path::new(&ref_cwd)), None, None, None),
                };
            let mut unlocked_tcc = false;
            match ws_tcc_decision {
                TccGateDecision::Paused {
                    folder,
                    reason: TccGateBlockReason::PermissionUnapproved,
                } => {
                    if let Some(ref folder_probe) = snap_folder_probe {
                        ws_tcc_decision = self.try_cmd_r_tcc_unlock(
                            controller,
                            &ref_sid,
                            &ref_cwd,
                            folder,
                            folder_probe,
                        );
                        unlocked_tcc = matches!(ws_tcc_decision, TccGateDecision::Allowed);
                    }
                }
                TccGateDecision::Paused {
                    folder: _,
                    reason: TccGateBlockReason::DrUnaudited,
                } if !self.inflight.is_in_flight(InflightSlotKey::CmdRAudit) => {
                    if let Err(err) = self.send_auth_perm_call(
                        "perm_audit",
                        json!({ "host_id": "local" }),
                        PendingMuxReq::AuthPermAuditForCmdR {
                            sid: ref_sid.clone(),
                            cwd: ref_cwd.clone(),
                        },
                    ) {
                        eprintln!("owo-mux cmd+r auth.perm_audit dispatch failed: {err}");
                    }
                }
                _ => {}
            }
            match ws_tcc_decision {
                TccGateDecision::Allowed => {
                    // Resolve strictly OUTSIDE `controller.lock()`; refresh gate if just unlocked.
                    let probe_and_gate = if unlocked_tcc {
                        controller.lock().ok().map(|c| {
                            let g = c.runtime();
                            (Arc::clone(g.workspace().probe()), g.tcc_gate().clone())
                        })
                    } else {
                        snap_probe.zip(snap_gate)
                    };
                    if let Some((probe, gate)) = probe_and_gate {
                        if let Some(resolved_root) = resolve_allowed_workspace_root_with_probe(
                            probe.as_ref(),
                            &gate,
                            Path::new(&ref_cwd),
                        ) {
                            urgent_refresh = Some((ref_sid, resolved_root));
                        }
                    }
                }
                TccGateDecision::Paused { folder, reason } => {
                    urgent_tcc_pause = Some((ref_sid, ref_cwd, folder, reason));
                }
            }
        }

        // Resolve any uncached session CWDs strictly OUTSIDE `controller.lock()` (CAS epoch-guarded).
        let resolved_session_cwds = uncached_session_cwds.map(|batch| ResolvedSessionCwdBatch {
            epoch: batch.epoch,
            resolved: resolve_session_cwds_off_lock(batch.probe.as_ref(), &batch.gate, &batch.cwds),
        });

        // Always run `plan_remote_poll_step` on live-workspace turns even when `!auth_online` or
        // `WorkspacePoll` is in flight so open/close TCC pause transitions surface and clear immediately.
        let dispatch_plan = Self::with_controller_lock(controller, deltas, |guard| {
            guard.plan_remote_poll_step(
                resolved_session_cwds,
                urgent_refresh,
                urgent_tcc_pause,
                workspace_refresh_all,
                self.auth_online,
                self.inflight.is_in_flight(InflightSlotKey::WorkspacePoll),
            )
        })
        .flatten();
        if let Some(plan) = dispatch_plan {
            let action = if plan.is_refresh {
                "workspace_refresh"
            } else {
                "workspace_status"
            };
            let mut args = Map::new();
            args.insert("cwd".into(), Value::String(plan.cwd.clone()));
            let req_sid = plan.sid.clone();
            let req_cwd = PathBuf::from(&plan.cwd);
            if let Err(err) = self.send_service_call(
                "auth",
                action,
                args,
                PendingMuxReq::Workspace {
                    sid: plan.sid,
                    cwd: plan.cwd,
                    is_refresh: plan.is_refresh,
                    is_explicit: plan.is_explicit,
                },
            ) {
                deltas.push(ControlDelta::OnRemotePollDispatchFailed {
                    sid: req_sid,
                    cwd: req_cwd,
                    is_refresh: plan.is_refresh,
                    is_explicit: plan.is_explicit,
                });
                eprintln!("owo-mux auth.{action} dispatch failed: {err}");
            }
        }
    }

    fn on_workspace_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        sid: String,
        cwd: String,
        is_refresh: bool,
        result: Map<String, Value>,
    ) {
        let needs_auto_prime_probe = !is_refresh
            && result.get("tcc_paused") != Some(&Value::Bool(true))
            && result.get("refreshing") != Some(&Value::Bool(true))
            && result.get("failed") != Some(&Value::Bool(true))
            && result.get("stale") == Some(&Value::Bool(true));
        // Probe ticket-source / canonical path strictly OUTSIDE `controller.lock()`.
        let maybe_probe_and_gate = if needs_auto_prime_probe {
            controller.lock().ok().map(|ctrl| {
                let guard = ctrl.runtime();
                (Arc::clone(guard.workspace().probe()), guard.tcc_gate().clone())
            })
        } else {
            None
        };
        let auto_prime_key = maybe_probe_and_gate.and_then(|(probe, gate)| {
            resolve_auto_prime_key_off_lock(probe.as_ref(), &gate, &result, Path::new(&cwd))
        });
        let mut deltas = vec![
            ControlDelta::RecordWireFrame(wire),
            ControlDelta::ApplyWorkspacePollReply {
                sid,
                cwd: PathBuf::from(cwd),
                result,
                auto_prime_key,
            },
        ];
        Self::flush_deltas(controller, &mut deltas);
    }

    fn request_auth_shell_action(
        &mut self,
        action: &AuthShellAction,
    ) -> Result<u64, CtlError> {
        let (action_name, args) = encode_auth_shell_action(action);
        let kind = match action {
            AuthShellAction::Switch { .. } => PendingMuxReq::AuthSwitch,
            AuthShellAction::SwitchConfirm { .. } => PendingMuxReq::AuthSwitchConfirm,
            AuthShellAction::Login { .. } => PendingMuxReq::AuthLogin,
            AuthShellAction::Logout { .. } => PendingMuxReq::AuthLogout,
            AuthShellAction::Probe { .. } => PendingMuxReq::AuthProbe,
        };
        self.send_service_call("auth", action_name, args, kind)
    }

    fn refresh_auth_list_if_idle(&mut self, context: &str) {
        if !self.inflight.is_in_flight(InflightSlotKey::AuthList) {
            match self.send_service_call_empty("auth", "list", PendingMuxReq::AuthList) {
                Ok(_) => {
                    self.last_auth_at = Some(self.clock_now_ms);
                }
                Err(err) => eprintln!("owo-mux auth.list ({context}) failed: {err}"),
            }
        }
    }

    fn on_auth_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        kind: PendingMuxReq,
        result: Map<String, Value>,
    ) {
        let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
        let refresh_after = match kind {
            PendingMuxReq::AuthList => {
                deltas.push(ControlDelta::ApplyAuthList(result));
                None
            }
            PendingMuxReq::AuthSwitch => {
                deltas.push(ControlDelta::ApplyAuthSwitchResult(result));
                Some("after switch")
            }
            PendingMuxReq::AuthSwitchConfirm => {
                deltas.push(ControlDelta::ApplyAuthSwitchConfirmResult(result));
                Some("after switch_confirm")
            }
            PendingMuxReq::AuthLogin | PendingMuxReq::AuthLogout | PendingMuxReq::AuthProbe => {
                Some("after auth action")
            }
            _ => None,
        };
        Self::flush_deltas(controller, &mut deltas);
        if let Some(ctx) = refresh_after {
            self.refresh_auth_list_if_idle(ctx);
        }
    }

    fn poll_auth_and_speak(&mut self, is_live_ws: bool) {
        let now_ms = self.clock_now_ms;
        if is_live_ws
            && self.auth_online
            && !self.inflight.is_in_flight(InflightSlotKey::AuthList)
            && self
                .last_auth_at
                .is_none_or(|t| now_ms.saturating_sub(t) >= 15_000)
        {
            match self.send_service_call_empty("auth", "list", PendingMuxReq::AuthList) {
                Ok(_) => {
                    self.last_auth_at = Some(now_ms);
                }
                Err(err) => eprintln!("owo-mux auth.list dispatch failed: {err}"),
            }
        }
        if is_live_ws
            && self.speak_online
            && !self.inflight.is_in_flight(InflightSlotKey::SpeakDictationList)
            && self
                .last_speak_at
                .is_none_or(|t| now_ms.saturating_sub(t) >= 10_000)
        {
            match self.send_service_call_empty(
                "speak",
                "dictation_list",
                PendingMuxReq::SpeakDictationList,
            ) {
                Ok(_) => {
                    self.last_speak_at = Some(now_ms);
                }
                Err(err) => eprintln!("owo-mux speak.dictation_list dispatch failed: {err}"),
            }
        }
    }

    fn dispatch_speak_action(&mut self, speak_action: SpeakShellAction) {
        let action_name = match speak_action {
            SpeakShellAction::DictationToggle => "dictation_toggle",
            SpeakShellAction::MeetingStart => "meeting_start",
            SpeakShellAction::MeetingStop => "meeting_stop",
        };
        if let Err(err) = self.send_service_call_empty(
            "speak",
            action_name,
            PendingMuxReq::SpeakAction {
                action: action_name,
            },
        ) {
            eprintln!("owo-mux speak.{action_name} dispatch failed: {err}");
        }
    }

    fn dispatch_calc_action(
        &mut self,
        deltas: &mut Vec<ControlDelta>,
        calc_action: CalcShellAction,
    ) {
        match calc_action {
            CalcShellAction::TabGet { wb_id, tab_id } => {
                let mut args = Map::new();
                args.insert("wb_id".into(), Value::String(wb_id.clone()));
                args.insert("tab_id".into(), Value::String(tab_id));
                if let Err(err) = self.send_service_call(
                    "calc",
                    "tab_get",
                    args,
                    PendingMuxReq::CalcTabGet { wb_id },
                ) {
                    eprintln!("owo-mux calc.tab_get dispatch failed: {err}");
                }
            }
            CalcShellAction::TabEdit {
                wb_id,
                tab_id,
                text,
                expected_tab_rev,
                client_edit_seq,
                idempotency_key,
            } => {
                let mut args = Map::new();
                args.insert("wb_id".into(), Value::String(wb_id.clone()));
                args.insert("tab_id".into(), Value::String(tab_id.clone()));
                args.insert("text".into(), Value::String(text));
                args.insert("expected_tab_rev".into(), Value::from(expected_tab_rev));
                if let Err(err) = self.send_service_call_with_idempotency(
                    "calc",
                    "tab_edit",
                    args,
                    Some(idempotency_key),
                    PendingMuxReq::CalcTabEdit {
                        wb_id: wb_id.clone(),
                        tab_id: tab_id.clone(),
                        client_edit_seq,
                    },
                ) {
                    eprintln!("owo-mux calc.tab_edit dispatch failed: {err}");
                    deltas.push(ControlDelta::ApplyCalcTabEdit {
                        wb_id,
                        tab_id,
                        client_edit_seq,
                        result: Err((ErrorCode::Unavailable, err.to_string())),
                    });
                }
            }
        }
    }

    pub(crate) fn request_shm_stream(&mut self, spec: ShmStreamSpec<'_>) -> Result<u64, CtlError> {
        let open = StreamOpenParams {
            service_id: spec.service_id.to_owned(),
            purpose: spec.purpose.to_owned(),
            transports: vec![StreamTransport::Shm],
            fd_kind: Some(StreamFdKind::Shm),
            max_bytes: Some(u64::from(spec.max_bytes)),
            host_id: None,
            extra: spec.extra,
        };
        let map = match serde_json::to_value(&open) {
            Ok(Value::Object(m)) => m,
            _ => {
                return Err(CtlError::InvalidParams(
                    "serialize stream.open params failed".into(),
                ));
            }
        };
        self.send_req("stream.open", map, spec.kind)
    }

    pub(crate) fn on_buddy_state_delta(&mut self, removed: bool) {
        if removed {
            self.buddy_online = false;
        } else {
            self.buddy_seen = true;
            if !self.buddy_online {
                self.buddy_online = true;
                self.backoffs.shm.on_handshake_complete();
                self.backoffs.shm_retry_after = None;
            }
        }
    }

    fn reconcile_buddy_shm(
        &mut self,
        deltas: &mut Vec<ControlDelta>,
        show_habitat: bool,
        buddy_enabled: bool,
        shm_attached: bool,
    ) -> Result<(), RenderError> {
        let want_buddy_shm = show_habitat && buddy_enabled;
        if !want_buddy_shm {
            if let Some(old_sid) = self.shm_stream_id.take() {
                self.send_stream_close(old_sid, "buddy_inactive");
            }
            if shm_attached {
                deltas.push(ControlDelta::DetachBuddyShm);
            } else {
                deltas.push(ControlDelta::SetLastShmError(None));
            }
            self.backoffs.shm.on_handshake_complete();
            self.backoffs.shm_retry_after = None;
            return Ok(());
        }
        let retry_ready = self
            .backoffs
            .shm_retry_after
            .is_none_or(|t| self.clock_now_ms >= t);
        if !shm_attached
            && !self.inflight.is_in_flight(InflightSlotKey::BuddyShmOpen)
            && retry_ready
        {
            if let Some(old_sid) = self.shm_stream_id.take() {
                self.send_stream_close(old_sid, "shm_reattach");
            }
            self.request_shm_stream(ShmStreamSpec {
                service_id: "buddy",
                purpose: "slot_canvas",
                max_bytes: DEFAULT_SHM_REQUEST_BYTES,
                extra: Map::new(),
                kind: PendingMuxReq::StreamOpenBuddyShm,
            })?;
        }
        Ok(())
    }

    fn on_buddy_shm_open_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        result: &Map<String, Value>,
    ) {
        let attach_res: Result<u32, (Option<u32>, String)> =
            match self.recv_typed_stream_open_fd(result, StreamFdKind::Shm) {
                Ok((sid, fd)) => match controller.lock() {
                    Ok(mut ctrl) => {
                        let guard = ctrl.runtime_mut();
                        guard.record_wire_frame_record(wire);
                        let res = match fd {
                            ReceivedStreamFd::Os(os_fd) => guard
                                .attach_shm_fd(&os_fd)
                                .map(|()| sid)
                                .map_err(|err| {
                                    (
                                        Some(sid),
                                        format!("attach_shm_fd(stream_id={sid}) failed: {err}"),
                                    )
                                }),
                            #[cfg(test)]
                            ReceivedStreamFd::Mock(handle) => {
                                handle.mark_attached();
                                Ok(sid)
                            }
                        };
                        match &res {
                            Ok(_) => guard.set_last_shm_error(None),
                            Err((_, msg)) => guard.set_last_shm_error(Some(msg.clone())),
                        }
                        res
                    }
                    Err(_) => Err((
                        Some(sid),
                        format!(
                            "mux controller lock poisoned during attach_shm_fd(stream_id={sid})"
                        ),
                    )),
                },
                Err((close_sid, err_msg)) => {
                    let mut deltas = vec![
                        ControlDelta::RecordWireFrame(wire),
                        ControlDelta::SetLastShmError(Some(err_msg.clone())),
                    ];
                    Self::flush_deltas(controller, &mut deltas);
                    Err((close_sid, err_msg))
                }
            };
        match attach_res {
            Ok(sid) => {
                if let Some(old_sid) = self.shm_stream_id.replace(sid) {
                    if old_sid != sid {
                        self.send_stream_close(old_sid, "shm_replaced");
                    }
                }
                self.backoffs.shm.on_handshake_complete();
                self.backoffs.shm_retry_after = None;
            }
            Err((close_sid, err_msg)) => {
                eprintln!("owo-mux buddy shm attach failed: {err_msg}");
                if let Some(sid) = close_sid {
                    self.send_stream_close(sid, "shm_attach_failed");
                }
                self.shm_stream_id = None;
                self.backoffs.on_shm_failure(self.clock_now_ms);
            }
        }
    }

    fn on_buddy_shm_open_err(&mut self, deltas: &mut Vec<ControlDelta>, error: &ErrorObject) {
        let err_msg = format!("stream.open rejected ({}): {}", error.code, error.message);
        eprintln!("owo-mux buddy shm attach failed: {err_msg}");
        self.backoffs.on_shm_failure(self.clock_now_ms);
        deltas.push(ControlDelta::SetLastShmError(Some(err_msg)));
    }

    fn reconcile_print_shm<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        deltas: &mut Vec<ControlDelta>,
        active_print_device: Option<&str>,
        mut print_shm_attached: bool,
        attached_print_device: Option<&str>,
        mut print_shm_retry_ready: bool,
    ) -> Result<(), RenderError> {
        let want_print_device = if self.print_online {
            active_print_device
        } else {
            None
        };
        let target_changed = self.last_want_print_device.as_deref() != want_print_device;
        if target_changed {
            self.last_want_print_device = want_print_device.map(ToOwned::to_owned);
        }
        match want_print_device {
            None => {
                if target_changed || print_shm_attached || attached_print_device.is_some() {
                    let close_reason = if active_print_device.is_some() {
                        "print_offline"
                    } else {
                        "print_inactive"
                    };
                    let close_sid = Self::with_controller_lock(controller, deltas, |guard| {
                        let sid = guard.detach_print_shm();
                        if sid.is_some() || print_shm_attached {
                            guard.notify_host_wake();
                        }
                        guard.reset_print_shm_backoff();
                        guard.set_last_print_shm_error(None);
                        sid
                    })
                    .flatten();
                    if let Some(old_sid) = close_sid {
                        self.send_stream_close(old_sid, close_reason);
                    }
                }
            }
            Some(target_dev) => {
                if target_changed
                    || (attached_print_device != Some(target_dev)
                        && (print_shm_attached || attached_print_device.is_some()))
                {
                    let close_sid = Self::with_controller_lock(controller, deltas, |guard| {
                        let sid = if guard.print_shm_device_id() != Some(target_dev) {
                            let s = guard.detach_print_shm();
                            if s.is_some() {
                                guard.notify_host_wake();
                            }
                            s
                        } else {
                            None
                        };
                        guard.reset_print_shm_backoff();
                        guard.set_last_print_shm_error(None);
                        sid
                    })
                    .flatten();
                    if let Some(old_sid) = close_sid {
                        self.send_stream_close(old_sid, "print_device_switched");
                    }
                    if attached_print_device != Some(target_dev) {
                        print_shm_attached = false;
                    }
                    print_shm_retry_ready = true;
                }
                if !print_shm_attached
                    && !self.inflight.is_in_flight(InflightSlotKey::PrintShmOpen)
                    && print_shm_retry_ready
                {
                    let mut extra = Map::new();
                    extra.insert("device_id".into(), Value::String(target_dev.to_owned()));
                    self.request_shm_stream(ShmStreamSpec {
                        service_id: "print",
                        purpose: "print_camera",
                        max_bytes: PRINT_CAMERA_SHM_REQUEST_BYTES,
                        extra,
                        kind: PendingMuxReq::StreamOpenPrintShm {
                            device_id: target_dev.to_owned(),
                        },
                    })?;
                }
            }
        }
        Ok(())
    }

    fn on_print_shm_open_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        device_id: String,
        result: &Map<String, Value>,
    ) {
        match self.recv_typed_stream_open_fd(result, StreamFdKind::Shm) {
            Ok((sid, fd)) => {
                let (close_after, attach_err) = match controller.lock() {
                    Ok(mut ctrl) => {
                        let guard = ctrl.runtime_mut();
                        guard.record_wire_frame_record(wire);
                        match fd {
                            ReceivedStreamFd::Os(os_fd) => {
                                guard.try_attach_print_shm(self.print_online, &device_id, &os_fd, sid)
                            }
                            #[cfg(test)]
                            ReceivedStreamFd::Mock(handle) => {
                                match guard.check_print_shm_attach_eligible(
                                    self.print_online,
                                    &device_id,
                                ) {
                                    Ok(()) => {
                                        handle.mark_attached();
                                        guard.notify_host_wake();
                                        (None, None)
                                    }
                                    Err(reason) => (Some((sid, reason)), None),
                                }
                            }
                        }
                    }
                    Err(_) => (
                        Some((sid, "print_shm_attach_failed")),
                        Some(format!(
                            "mux controller lock poisoned during attach_print_shm_fd(stream_id={sid})"
                        )),
                    ),
                };
                if attach_err.is_some() {
                    eprintln!("owo-mux print shm attach failed (stream_id={sid})");
                }
                if let Some((csid, reason)) = close_after {
                    self.send_stream_close(csid, reason);
                }
            }
            Err((close_sid, err_msg)) => {
                eprintln!("owo-mux print shm attach failed (stream_id={close_sid:?})");
                if let Some(sid) = close_sid {
                    self.send_stream_close(sid, "print_shm_attach_failed");
                }
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::RecordPrintShmFailureIfActive { device_id, err_msg },
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
        }
    }

    fn on_print_shm_open_err(
        &mut self,
        deltas: &mut Vec<ControlDelta>,
        device_id: String,
        error: &ErrorObject,
    ) {
        eprintln!(
            "owo-mux print shm stream.open rejected (code={})",
            error.code
        );
        let err_msg = format!(
            "print stream.open rejected ({}): {}",
            error.code, error.message
        );
        deltas.push(ControlDelta::RecordPrintShmFailureIfActive { device_id, err_msg });
    }

    fn emit_mux_buddy_event(&mut self, event: &MuxBuddyEvent) -> Result<(), CtlError> {
        let emit = encode_mux_buddy_event(event);
        let params = match serde_json::to_value(&emit) {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                return Err(CtlError::InvalidFrame(
                    "events.emit params must be object".into(),
                ));
            }
            Err(err) => {
                return Err(CtlError::InvalidFrame(format!(
                    "serialize events.emit: {err}"
                )));
            }
        };
        self.transport.send_frame(&Envelope::Notify {
            method: "events.emit".to_owned(),
            seq: None,
            ts_ms: None,
            params,
        })
    }

    pub(crate) fn request_buddy_shell_action(
        &mut self,
        action: &BuddyShellAction,
    ) -> Result<u64, CtlError> {
        let (action_name, args) = encode_buddy_shell_action(action);
        let kind = match action {
            BuddyShellAction::Ask { request_id, .. } => PendingMuxReq::BuddyAsk {
                request_id: *request_id,
            },
            _ => PendingMuxReq::BuddyAction,
        };
        self.send_service_call("buddy", action_name, args, kind)
    }

    fn reconcile_buddy_cold_start(
        &mut self,
        show_habitat: bool,
        buddy_enabled: bool,
        force_owod_refresh: bool,
        helper_thinking_request_id: Option<u64>,
        remaining_effects: &[ControlEffect],
        preset_edit_pending: bool,
    ) {
        let now_cfg = self.clock_now_ms;
        if force_owod_refresh {
            self.buddy_service_missing = false;
        }
        self.deferred_buddy_asks.retain(|(action, _)| {
            !matches!(
                action,
                BuddyShellAction::Ask { request_id, .. }
                    if helper_thinking_request_id != Some(*request_id)
            )
        });

        let has_pending_buddy_ask = self
            .deferred_buddy_asks
            .iter()
            .any(|(_, deadline)| now_cfg < *deadline)
            || remaining_effects
                .iter()
                .any(|e| matches!(e, ControlEffect::Buddy(BuddyShellAction::Ask { .. })));
        let wants_buddy_start = ((show_habitat && buddy_enabled) || has_pending_buddy_ask)
            && !self.buddy_online
            && !self.buddy_service_missing;
        if wants_buddy_start
            && (self
                .config_sync
                .pending_entries
                .contains_key("display.biome")
                || self
                    .config_sync
                    .pending_entries
                    .contains_key("buddy.enabled"))
        {
            self.config_writer
                .flush_now_async(&mut self.config_sync, now_cfg, preset_edit_pending);
        } else {
            self.config_writer
                .flush_if_due(&mut self.config_sync, now_cfg, preset_edit_pending);
        }
        let entered_buddy_need = !self.prev_wants_buddy_start && wants_buddy_start;
        self.prev_wants_buddy_start = wants_buddy_start;
        if wants_buddy_start {
            if entered_buddy_need {
                self.backoffs.buddy_start.on_handshake_complete();
                self.backoffs.buddy_start_retry_after = None;
            }
            let start_due = !self
                .inflight
                .is_in_flight(InflightSlotKey::BuddyServiceStart)
                && self
                    .backoffs
                    .buddy_start_retry_after
                    .is_none_or(|t| now_cfg >= t);
            if start_due {
                match self.send_service_start("buddy") {
                    Ok(_) => {
                        self.backoffs.on_buddy_start_failure(now_cfg);
                    }
                    Err(err) => {
                        self.backoffs.on_buddy_start_failure(now_cfg);
                        eprintln!("owo-mux service.start(buddy) dispatch failed: {err}");
                    }
                }
            }
        } else {
            self.backoffs.buddy_start.on_handshake_complete();
            self.backoffs.buddy_start_retry_after = None;
        }
    }

    fn flush_deferred_buddy_asks(&mut self, deltas: &mut Vec<ControlDelta>) {
        if self.deferred_buddy_asks.is_empty() {
            return;
        }
        let now_ms = self.clock_now_ms;
        let mut still_waiting = Vec::new();
        let mut ready = Vec::new();
        for (action, deadline) in self.deferred_buddy_asks.drain(..) {
            if self.buddy_online || now_ms >= deadline {
                ready.push(action);
            } else {
                still_waiting.push((action, deadline));
            }
        }
        self.deferred_buddy_asks = still_waiting;
        for buddy_action in ready {
            self.dispatch_buddy_action(deltas, buddy_action);
        }
    }

    fn dispatch_buddy_action(
        &mut self,
        deltas: &mut Vec<ControlDelta>,
        buddy_action: BuddyShellAction,
    ) {
        if let Err(err) = self.request_buddy_shell_action(&buddy_action) {
            eprintln!("owo-mux buddy RPC dispatch failed: {err}");
            if let BuddyShellAction::Ask { request_id, .. } = buddy_action {
                deltas.push(ControlDelta::ApplyBuddyAskOutcome {
                    request_id,
                    result: Err(format!("Buddy request failed: {err}")),
                    sync_side_effects: false,
                    wake: true,
                });
            }
        }
    }

    fn fail_deferred_buddy_asks_into(&mut self, deltas: &mut Vec<ControlDelta>, reason: &str) {
        for (action, _) in std::mem::take(&mut self.deferred_buddy_asks) {
            if let BuddyShellAction::Ask { request_id, .. } = action {
                deltas.push(ControlDelta::ApplyBuddyAskOutcome {
                    request_id,
                    result: Err(reason.to_owned()),
                    sync_side_effects: false,
                    wake: true,
                });
            }
        }
    }

    fn dispatch_helper_approval(
        &mut self,
        deltas: &mut Vec<ControlDelta>,
        approval_act: crate::shell::HelperApprovalAction,
    ) -> Result<(), RenderError> {
        let mut arguments = Map::new();
        arguments.insert("op".into(), json!("approve"));
        arguments.insert("id".into(), json!(approval_act.turn_id));
        arguments.insert("approval_id".into(), json!(approval_act.approval_id));
        arguments.insert("decision".into(), json!(approval_act.decision.as_str()));
        if let Some(val) = approval_act.value {
            arguments.insert("value".into(), json!(val));
        }
        let approval_id = approval_act.approval_id;
        if let Err(err) = self.send_service_call(
            "ptyd",
            "helper",
            arguments,
            PendingMuxReq::HelperApprove {
                approval_id: approval_id.clone(),
                decision: approval_act.decision.as_str().to_owned(),
            },
        ) {
            deltas.push(ControlDelta::ApplyHelperApprovalOutcome {
                approval_id,
                result: Err(format!("approval dispatch failed: {err}")),
            });
            return Err(RenderError::Ctl(err));
        }
        Ok(())
    }

    fn send_pty_session_create_args(
        &mut self,
        args: Map<String, Value>,
        kind: PendingMuxReq,
    ) -> Result<u64, CtlError> {
        self.send_service_call("ptyd", "session_create", args, kind)
    }

    fn request_pty_session_create(
        &mut self,
        spec: PtyCreateSpec<'_>,
    ) -> Result<u64, CtlError> {
        let mut args = Map::new();
        args.insert("title".into(), Value::String(spec.title.to_owned()));
        if let Some(fid) = spec.folder_id.filter(|s| !s.is_empty()) {
            args.insert("folder_id".into(), Value::String(fid.to_owned()));
        }
        let is_remote = matches!(spec.transport, Some("ssh" | "ssm"));
        if let Some(host_id) = spec.host_id.filter(|s| !s.is_empty()) {
            args.insert("host_id".into(), Value::String(host_id.to_owned()));
        }
        if let Some(transport) = spec.transport.filter(|s| !s.is_empty()) {
            args.insert("transport".into(), Value::String(transport.to_owned()));
        }
        if let Some(target) = spec.ssh_target.filter(|s| !s.is_empty()) {
            args.insert("ssh_target".into(), Value::String(target.to_owned()));
        }
        if let Some(agent) = spec.agent.filter(|s| !s.is_empty() && *s != "shell") {
            args.insert("provider".into(), Value::String(agent.to_owned()));
        }
        if let Some(id) = spec.preset_id {
            args.insert("preset_id".into(), Value::String(id.to_owned()));
        } else if !is_remote {
            let program = spec
                .program
                .filter(|s| !s.is_empty())
                .map_or_else(default_user_shell, str::to_owned);
            args.insert("program".into(), Value::String(program));
            if !spec.args.is_empty() {
                args.insert(
                    "args".into(),
                    Value::Array(spec.args.iter().map(|a| Value::String(a.clone())).collect()),
                );
            }
        }
        if let Some(dir) = spec.cwd.filter(|s| !s.is_empty()) {
            args.insert("cwd".into(), Value::String(dir.to_owned()));
        }
        args.insert("cols".into(), Value::from(spec.cols.max(20)));
        args.insert("rows".into(), Value::from(spec.rows.max(6)));
        args.insert("spawn_pty".into(), Value::Bool(true));

        let explicit_sid = spec.session_id.filter(|s| !s.is_empty());
        let retry_args =
            (explicit_sid.is_some() && spec.preset_id.is_none()).then(|| Box::new(args.clone()));
        if let Some(sid) = explicit_sid {
            args.insert("session_id".into(), Value::String(sid.to_owned()));
        }

        self.send_pty_session_create_args(
            args,
            PendingMuxReq::PtySessionCreate {
                ui_session_id: spec.ui_session_id.to_owned(),
                is_auto_bootstrap: spec.is_auto_bootstrap,
                retry_args,
            },
        )
    }

    fn request_pty_stream_open(
        &mut self,
        ui_session_id: &str,
        pty_session_id: &str,
        is_contextual: bool,
    ) -> Result<u64, CtlError> {
        self.request_pty_stream_open_with_framing(
            ui_session_id,
            pty_session_id,
            true,
            is_contextual,
        )
    }

    fn request_pty_stream_open_with_framing(
        &mut self,
        ui_session_id: &str,
        pty_session_id: &str,
        framed: bool,
        is_contextual: bool,
    ) -> Result<u64, CtlError> {
        let purpose = if framed {
            format!("pty-framed.{pty_session_id}")
        } else {
            format!("pty.{pty_session_id}")
        };
        let open = StreamOpenParams {
            service_id: "ptyd".to_owned(),
            purpose,
            transports: vec![StreamTransport::Fd],
            fd_kind: Some(StreamFdKind::Socket),
            max_bytes: None,
            host_id: None,
            extra: Map::new(),
        };
        let map = match serde_json::to_value(&open) {
            Ok(Value::Object(m)) => m,
            _ => {
                return Err(CtlError::InvalidParams(
                    "serialize pty stream.open params failed".into(),
                ));
            }
        };
        self.send_req(
            "stream.open",
            map,
            PendingMuxReq::PtyStreamOpen {
                ui_session_id: ui_session_id.to_owned(),
                pty_session_id: pty_session_id.to_owned(),
                framed,
                is_contextual,
            },
        )
    }

    fn request_pty_session_resize(
        &mut self,
        session_id: &str,
        dims: (u16, u16),
        metrics: TerminalCellMetrics,
    ) -> Result<u64, CtlError> {
        let clamped_cols = dims.0.max(20);
        let clamped_rows = dims.1.max(6);
        let (xpixel, ypixel) = terminal_pixel_dims_with_metrics(clamped_cols, clamped_rows, metrics);
        let mut args = Map::new();
        args.insert("session_id".into(), Value::String(session_id.to_owned()));
        args.insert("cols".into(), Value::from(clamped_cols));
        args.insert("rows".into(), Value::from(clamped_rows));
        args.insert("xpixel".into(), Value::from(xpixel));
        args.insert("ypixel".into(), Value::from(ypixel));
        self.send_service_call("ptyd", "session_resize", args, PendingMuxReq::PtySessionResize)
    }

    fn request_pty_session_close(&mut self, session_id: &str) -> Result<u64, CtlError> {
        let mut args = Map::new();
        args.insert("session_id".into(), Value::String(session_id.to_owned()));
        self.send_service_call("ptyd", "session_close", args, PendingMuxReq::PtySessionClose)
    }

    fn request_pty_session_send(
        &mut self,
        session_id: &str,
        data: &str,
    ) -> Result<u64, CtlError> {
        let mut args = Map::new();
        args.insert("session_id".into(), Value::String(session_id.to_owned()));
        args.insert("data".into(), Value::String(data.to_owned()));
        self.send_service_call("ptyd", "session_send", args, PendingMuxReq::PtySessionSend)
    }

    fn request_pty_session_rename(
        &mut self,
        session_id: &str,
        title: &str,
    ) -> Result<u64, CtlError> {
        let mut args = Map::new();
        args.insert("session_id".into(), Value::String(session_id.to_owned()));
        args.insert("title".into(), Value::String(title.to_owned()));
        self.send_service_call("ptyd", "session_rename", args, PendingMuxReq::PtySessionRename)
    }

    fn request_pty_session_set_cwd(
        &mut self,
        ui_session_id: &str,
        pty_session_id: &str,
        cwd: &str,
    ) -> Result<u64, CtlError> {
        let mut args = Map::new();
        args.insert(
            "session_id".into(),
            Value::String(pty_session_id.to_owned()),
        );
        args.insert("cwd".into(), Value::String(cwd.to_owned()));
        self.send_service_call(
            "ptyd",
            "session_set_cwd",
            args,
            PendingMuxReq::PtySessionSetCwd {
                session: ui_session_id.to_owned(),
                cwd: cwd.to_owned(),
            },
        )
    }

    fn request_pty_session_move(
        &mut self,
        session_id: &str,
        folder_id: Option<&str>,
    ) -> Result<u64, CtlError> {
        let mut args = Map::new();
        args.insert("session_id".into(), Value::String(session_id.to_owned()));
        args.insert(
            "folder_id".into(),
            folder_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map_or(Value::Null, |fid| Value::String(fid.to_owned())),
        );
        self.send_service_call("ptyd", "session_move", args, PendingMuxReq::PtySessionMove)
    }

    fn request_pty_folder_create(
        &mut self,
        folder_id: &str,
        name: &str,
        sort_order: i64,
    ) -> Result<u64, CtlError> {
        let mut args = Map::new();
        args.insert("folder_id".into(), Value::String(folder_id.to_owned()));
        args.insert("name".into(), Value::String(name.to_owned()));
        args.insert("sort_order".into(), Value::from(sort_order));
        self.send_service_call("ptyd", "folder_create", args, PendingMuxReq::PtyFolderCreate)
    }

    fn request_pty_folder_rename(
        &mut self,
        folder_id: &str,
        name: &str,
    ) -> Result<u64, CtlError> {
        let mut args = Map::new();
        args.insert("folder_id".into(), Value::String(folder_id.to_owned()));
        args.insert("name".into(), Value::String(name.to_owned()));
        self.send_service_call("ptyd", "folder_rename", args, PendingMuxReq::PtyFolderRename)
    }

    fn request_pty_folder_delete(&mut self, folder_id: &str) -> Result<u64, CtlError> {
        let mut args = Map::new();
        args.insert("folder_id".into(), Value::String(folder_id.to_owned()));
        self.send_service_call("ptyd", "folder_delete", args, PendingMuxReq::PtyFolderDelete)
    }

    fn request_pty_reconnect(
        &mut self,
        ui_session_id: &str,
        pty_session_id: Option<String>,
        host_id: &str,
    ) -> Result<u64, CtlError> {
        let mut args = Map::new();
        args.insert("host_id".into(), Value::String(host_id.to_owned()));
        self.send_service_call(
            "ptyd",
            "reconnect",
            args,
            PendingMuxReq::PtyReconnect {
                ui_session_id: ui_session_id.to_owned(),
                pty_session_id,
                host_id: host_id.to_owned(),
            },
        )
    }

    fn request_pty_file_push(
        &mut self,
        spec: PtyFilePushSpec<'_>,
    ) -> Result<u64, CtlError> {
        let mut args = Map::new();
        args.insert("host_id".into(), Value::String(spec.host_id.to_owned()));
        args.insert(
            "local_path".into(),
            Value::String(spec.local_path.to_owned()),
        );
        if let Some(target) = spec.ssh_target {
            args.insert("ssh_target".into(), Value::String(target.to_owned()));
        }
        self.send_service_call(
            "ptyd",
            "file_push",
            args,
            PendingMuxReq::PtyFilePush {
                ui_session_id: spec.ui_session_id.to_owned(),
            },
        )
    }

    fn request_pty_artifact_pull(
        &mut self,
        artifact: &ArtifactRef,
        ssh_target: Option<&str>,
    ) -> Result<u64, CtlError> {
        let art_val = serde_json::to_value(artifact).map_err(|err| {
            CtlError::InvalidParams(format!("serialize artifact_pull failed: {err}"))
        })?;
        let mut args = Map::new();
        args.insert("artifact".into(), art_val);
        if let Some(target) = ssh_target {
            args.insert("ssh_target".into(), Value::String(target.to_owned()));
        }
        self.send_service_call(
            "ptyd",
            "artifact_pull",
            args,
            PendingMuxReq::PtyArtifactPull {
                artifact_id: artifact.artifact_id.clone(),
            },
        )
    }

    fn reconcile_artifacts(
        &mut self,
        input: ArtifactReconcileInput<'_>,
        artifact_opens: VecDeque<(String, PathBuf)>,
    ) -> Result<(), RenderError> {
        let ArtifactReconcileInput {
            active_ui_id,
            active_cwd,
            live_pty_id,
            show_files,
            force_owod_refresh,
            ptyd_refresh_requested,
            remaining_effects,
        } = input;
        let target = live_pty_id
            .filter(|_| show_files)
            .map(|id| (active_ui_id.to_owned(), id.to_owned(), active_cwd.to_owned()));
        let active_cwd_sync_pending = self.inflight.has_in_flight_set_cwd(active_ui_id)
            || remaining_effects.iter().any(|effect| {
                matches!(
                    effect,
                    ControlEffect::Pty(PtyShellAction::SetSessionCwd { session_id, .. })
                        if session_id == active_ui_id
                )
            });
        if target.is_none() {
            self.listed_session = None;
            self.backoffs.artifact_list_retry_after = None;
        } else if let Some((session, id, cwd)) = &target {
            let explicit = force_owod_refresh || ptyd_refresh_requested;
            if explicit && self.inflight.is_in_flight(InflightSlotKey::ArtifactList) {
                self.listed_session = None;
            }
            let retry_ready = explicit
                || self
                    .backoffs
                    .artifact_list_retry_after
                    .is_none_or(|at| self.clock_now_ms >= at);
            if !active_cwd_sync_pending
                && !self.inflight.is_in_flight(InflightSlotKey::ArtifactList)
                && retry_ready
                && (self.listed_session.as_ref() != target.as_ref() || explicit)
            {
                let mut args = Map::new();
                args.insert("session_id".into(), Value::String(id.clone()));
                self.send_service_call(
                    "ptyd",
                    "artifact_list",
                    args,
                    PendingMuxReq::ArtifactList {
                        session: session.clone(),
                        pty: id.clone(),
                        cwd: cwd.clone(),
                    },
                )?;
                self.backoffs.artifact_list_retry_after = None;
            }
        }
        for (session, path) in artifact_opens {
            let mut args = Map::new();
            args.insert("path".into(), json!(path));
            self.send_service_call(
                "ptyd",
                "artifact_open",
                args,
                PendingMuxReq::ArtifactOpen { session, path },
            )?;
        }
        Ok(())
    }

    fn on_artifact_list_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        session: String,
        pty: String,
        cwd: String,
        result: Map<String, Value>,
    ) {
        if result.get("session_id").and_then(Value::as_str) != Some(pty.as_str()) {
            self.backoffs.artifact_list_retry_after =
                Some(self.clock_now_ms.saturating_add(2_000));
            eprintln!("Discarding artifact list with a mismatched PTY session");
            let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
            Self::flush_deltas(controller, &mut deltas);
            return;
        }
        match serde_json::from_value::<Vec<ArtifactEntry>>(
            result.get("files").cloned().unwrap_or_default(),
        ) {
            Ok(files) => {
                if let Ok(mut ctrl) = controller.lock() {
                    let guard = ctrl.runtime_mut();
                    guard.record_wire_frame_record(wire);
                    if guard.apply_artifact_list_outcome(&session, &pty, &cwd, Ok((&result, files))) {
                        self.listed_session = Some((session, pty, cwd));
                    }
                }
            }
            Err(err) => {
                self.backoffs.artifact_list_retry_after =
                    Some(self.clock_now_ms.saturating_add(2_000));
                eprintln!("Malformed artifact list: {err}");
                let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
                Self::flush_deltas(controller, &mut deltas);
            }
        }
    }

    fn reconcile_presets_and_agents(
        &mut self,
        deltas: &mut Vec<ControlDelta>,
        force_owod_refresh: bool,
        ptyd_refresh_requested: bool,
        preset_edit_failed: &mut bool,
    ) -> bool {
        let refresh_presets = self.ptyd_seen
            && (!self.preset_sync.loaded || force_owod_refresh || ptyd_refresh_requested);
        for edit_args in std::mem::take(&mut self.config_sync.preset_edits) {
            self.preset_sync.queue.push_back((edit_args, true));
        }
        if refresh_presets
            && !self.inflight.is_in_flight(InflightSlotKey::PtyPresetSync)
            && self.preset_sync.queue.is_empty()
        {
            self.preset_sync
                .queue
                .push_back((json!({"op": "list"}), false));
        }
        if !self.inflight.is_in_flight(InflightSlotKey::PtyPresetSync) {
            if let Some((arguments, is_edit)) = self.preset_sync.queue.pop_front() {
                let mut params = Map::new();
                params.insert("service_id".into(), json!("ptyd"));
                params.insert("action".into(), json!("preset"));
                params.insert("arguments".into(), arguments);
                if let Err(err) = self.send_req(
                    "service.call",
                    params,
                    PendingMuxReq::PtyPresetSync { is_edit },
                ) {
                    if is_edit {
                        *preset_edit_failed = true;
                    }
                    self.preset_sync.rollback_failed_into_deltas(
                        deltas,
                        &mut self.config_sync,
                        &mut self.pty_refresh_queued,
                        &mut self.bootstrapped_initial_pty,
                        is_edit,
                        &err.to_string(),
                    );
                    eprintln!("owo-mux preset sync dispatch failed: {err}");
                }
            }
        }

        let now_ms = self.clock_now_ms;
        let agent_sync_ready = self
            .backoffs
            .agent_sync_retry_after
            .is_none_or(|deadline| now_ms >= deadline);
        let refresh_agents = self.ptyd_seen
            && (!self.agents_loaded || force_owod_refresh || ptyd_refresh_requested);
        if refresh_agents
            && !self.inflight.is_in_flight(InflightSlotKey::PtyAgentSync)
            && agent_sync_ready
        {
            let mut params = Map::new();
            params.insert("service_id".into(), json!("ptyd"));
            params.insert("action".into(), json!("agent"));
            params.insert("arguments".into(), json!({"op": "list"}));
            match self.send_req("service.call", params, PendingMuxReq::PtyAgentSync) {
                Ok(_) => {
                    self.backoffs.agent_sync_retry_after = None;
                }
                Err(err) => {
                    self.backoffs.agent_sync_retry_after = Some(now_ms.saturating_add(5_000));
                    deltas.push(ControlDelta::ReloadAgentRegistryFromOwoHome);
                    eprintln!("owo-mux agent sync dispatch failed: {err}");
                }
            }
        }
        self.inflight.is_preset_edit_in_flight() || self.preset_sync.has_queued_edits()
    }

    fn on_pty_preset_sync_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        is_edit: bool,
        result: Map<String, Value>,
    ) {
        let parsed_entries: Result<Vec<CustomSessionPreset>, String> = result
            .get("presets")
            .ok_or_else(|| "missing ptyd preset catalog".to_owned())
            .and_then(|v| serde_json::from_value(v.clone()).map_err(|e| e.to_string()));
        match parsed_entries {
            Ok(entries) => {
                if !self.preset_sync.has_queued_edits() {
                    if let Ok(mut ctrl) = controller.lock() {
                        let guard = ctrl.runtime_mut();
                        guard.record_wire_frame_record(wire);
                        // Do not overwrite a newer UI edit made during the RPC.
                        let current = guard.persisted_session_presets_state();
                        if self.config_sync.last_presets.as_ref() == Some(&current) {
                            guard.apply_synced_presets(
                                entries,
                                self.startup_default_preset.as_deref(),
                                !self.preset_sync.loaded && !is_edit,
                            );
                            self.config_sync
                                .on_remote_presets_applied(guard.persisted_session_presets_state());
                        }
                        guard.notify_host_wake();
                    }
                    self.preset_sync.loaded = true;
                } else {
                    let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
                    Self::flush_deltas(controller, &mut deltas);
                }
            }
            Err(err_msg) => {
                let mut deltas = vec![ControlDelta::RecordWireFrame(wire)];
                self.preset_sync.rollback_failed_into_deltas(
                    &mut deltas,
                    &mut self.config_sync,
                    &mut self.pty_refresh_queued,
                    &mut self.bootstrapped_initial_pty,
                    is_edit,
                    &err_msg,
                );
                Self::flush_deltas(controller, &mut deltas);
                eprintln!("owo-mux preset sync: {err_msg}");
            }
        }
    }

    fn on_pty_agent_sync_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        result: Map<String, Value>,
    ) {
        let parsed_agents: Result<Vec<AgentManifest>, String> = result
            .get("agents")
            .and_then(Value::as_array)
            .ok_or_else(|| "missing ptyd agent catalog".to_owned())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| serde_json::from_value::<AgentManifest>(item.clone()).ok())
                    .collect()
            });
        match parsed_agents {
            Ok(manifests) => {
                let registry = AgentRegistry::from_manifests(manifests);
                if let Ok(mut ctrl) = controller.lock() {
                    let guard = ctrl.runtime_mut();
                    guard.record_wire_frame_record(wire);
                    let current = guard.persisted_session_presets_state();
                    let allow_default = !self.agents_loaded
                        && self.config_sync.last_presets.as_ref() == Some(&current);
                    if let Some(effective_default) = guard.apply_synced_agents(
                        registry,
                        self.startup_default_preset.as_deref(),
                        allow_default,
                    ) {
                        self.config_sync
                            .on_remote_presets_applied(guard.persisted_session_presets_state());
                        if let Some(last_settings) = self.config_sync.last_settings.as_mut() {
                            last_settings.insert(
                                "mux.default_session_preset".to_owned(),
                                Value::String(effective_default),
                            );
                        }
                    }
                    guard.notify_host_wake();
                }
                self.agents_loaded = true;
            }
            Err(err_msg) => {
                self.agents_loaded = true;
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::ReloadAgentRegistryFromOwoHome,
                ];
                Self::flush_deltas(controller, &mut deltas);
                eprintln!("owo-mux agent sync: {err_msg}");
            }
        }
    }

    fn update_pty_attach_and_lists(
        &mut self,
        is_live_ws: bool,
        active_ui_id: &str,
        ptyd_refresh_requested: bool,
        pty_attached: bool,
    ) -> bool {
        if ptyd_refresh_requested {
            self.backoffs.pty_retry_after = None;
            self.pty_refresh_queued = true;
        }
        let pty_retry_ready = self
            .backoffs
            .pty_retry_after
            .is_none_or(|t| self.clock_now_ms >= t);
        if pty_attached {
            if self
                .pty_attached_since
                .is_some_and(|t| self.clock_now_ms.saturating_sub(t) >= 1_500)
            {
                self.backoffs.pty.on_handshake_complete();
                self.pty_attached_since = None;
            }
        } else {
            self.pty_attached_since = None;
        }
        if self.pty_refresh_queued
            && self.ptyd_seen
            && pty_retry_ready
            && !self.inflight.is_in_flight(InflightSlotKey::PtySessionList)
            && !self.inflight.is_in_flight(InflightSlotKey::PtyFolderList)
        {
            self.pty_refresh_queued = false;
            if let Err(err) =
                self.send_service_call_empty("ptyd", "folder_list", PendingMuxReq::PtyFolderList)
            {
                eprintln!("owo-mux ptyd.folder_list failed: {err}");
            }
            if let Err(err) = self.send_service_call_empty(
                "ptyd",
                "session_list",
                PendingMuxReq::PtySessionList {
                    requested_active: active_ui_id.to_owned(),
                },
            ) {
                eprintln!("owo-mux ptyd.session_list failed: {err}");
            }
            if !self.inflight.is_in_flight(InflightSlotKey::PtyBoxStatus) {
                if let Err(err) =
                    self.send_service_call_empty("ptyd", "box_status", PendingMuxReq::PtyBoxStatus)
                {
                    eprintln!("owo-mux ptyd.box_status failed: {err}");
                }
            }
        }
        if is_live_ws
            && self.ptyd_seen
            && !self.box_status_checked
            && !self.inflight.is_in_flight(InflightSlotKey::PtyBoxStatus)
        {
            if let Err(err) =
                self.send_service_call_empty("ptyd", "box_status", PendingMuxReq::PtyBoxStatus)
            {
                eprintln!("owo-mux initial ptyd.box_status failed: {err}");
            }
        }
        pty_retry_ready
    }

    fn reconcile_pty_auto_bootstrap(
        &mut self,
        deltas: &mut Vec<ControlDelta>,
        input: PtyBootstrapInput<'_>,
    ) {
        let PtyBootstrapInput {
            remaining_effects,
            is_live_ws,
            active_ui_id,
            active_cwd,
            pty_attached,
            active_pty_detached,
            active_is_non_pty,
            live_pty_id,
            cols,
            rows,
            pty_retry_ready,
        } = input;
        let has_explicit_create = remaining_effects.iter().any(|effect| {
            matches!(effect, ControlEffect::Pty(PtyShellAction::CreateSession { .. }))
        });
        if has_explicit_create
            || !self.ptyd_seen
            || pty_attached
            || active_pty_detached
            || self.inflight.is_pty_bootstrap_in_flight()
            || !pty_retry_ready
        {
            return;
        }
        let bootstrap_res = if is_live_ws && !self.pty_list_checked {
            if !self.inflight.is_in_flight(InflightSlotKey::PtySessionList) {
                if !self.inflight.is_in_flight(InflightSlotKey::PtyFolderList) {
                    if let Err(err) = self.send_service_call_empty(
                        "ptyd",
                        "folder_list",
                        PendingMuxReq::PtyFolderList,
                    ) {
                        eprintln!("owo-mux bootstrap ptyd.folder_list failed: {err}");
                    }
                }
                Some(self.send_service_call_empty(
                    "ptyd",
                    "session_list",
                    PendingMuxReq::PtySessionList {
                        requested_active: active_ui_id.to_owned(),
                    },
                ))
            } else {
                None
            }
        } else if active_is_non_pty {
            None
        } else if let Some(sid) = live_pty_id {
            Some(self.request_pty_stream_open(active_ui_id, sid, false))
        } else if !is_live_ws || !self.bootstrapped_initial_pty {
            Some(self.request_pty_session_create(PtyCreateSpec {
                preset_id: None,
                ui_session_id: active_ui_id,
                session_id: None,
                is_auto_bootstrap: true,
                title: "zsh",
                folder_id: None,
                cols,
                rows,
                cwd: if is_live_ws { Some(active_cwd) } else { None },
                host_id: None,
                transport: None,
                ssh_target: None,
                agent: None,
                program: None,
                args: &[],
            }))
        } else {
            None
        };
        if let Some(Err(err)) = bootstrap_res {
            eprintln!("owo-mux pty bootstrap request failed: {err}");
            deltas.push(ControlDelta::SetLastPtydError(Some(err.to_string())));
            self.backoffs.pty_retry_after = Some(self.clock_now_ms.saturating_add(2_000));
        }
    }

    fn dispatch_pty_action(
        &mut self,
        deltas: &mut Vec<ControlDelta>,
        action: PtyShellAction,
        ctx: &PtyDispatchContext<'_>,
    ) {
        let &PtyDispatchContext {
            pty_map_snapshot,
            non_pty_session_ids,
            contextual_session_ids,
            remote_host_by_session,
            terminal_cell_metrics,
            live_pty_id,
            active_cwd,
            is_live_ws,
            cols,
            rows,
            force_owod_refresh,
            preset_edit_pending,
            preset_edit_failed,
        } = ctx;
        match action {
            PtyShellAction::CreateSession {
                preset_id,
                session_id,
                title,
                folder_id,
                cols,
                rows,
                cwd,
                host_id,
                transport,
                ssh_target,
                agent,
                program,
                args,
            } => {
                if preset_edit_failed && preset_id.is_some() {
                    self.bootstrapped_initial_pty = true;
                    deltas.push(ControlDelta::RollbackFailedPresetSync {
                        dropped: vec![PtyShellAction::CreateSession {
                            preset_id,
                            session_id,
                            title,
                            folder_id,
                            cols,
                            rows,
                            cwd,
                            host_id,
                            transport,
                            ssh_target,
                            agent,
                            program,
                            args,
                        }],
                        err_msg: "Preset sync failed.".to_owned(),
                    });
                    return;
                }
                if preset_edit_pending && preset_id.is_some() {
                    self.preset_sync
                        .deferred_creates
                        .push(PtyShellAction::CreateSession {
                            preset_id,
                            session_id,
                            title,
                            folder_id,
                            cols,
                            rows,
                            cwd,
                            host_id,
                            transport,
                            ssh_target,
                            agent,
                            program,
                            args,
                        });
                    return;
                }
                match self.request_pty_session_create(PtyCreateSpec {
                    preset_id: preset_id.as_deref(),
                    ui_session_id: &session_id,
                    session_id: Some(&session_id),
                    is_auto_bootstrap: false,
                    title: &title,
                    folder_id: folder_id.as_deref(),
                    cols,
                    rows,
                    cwd: cwd.as_deref(),
                    host_id: host_id.as_deref(),
                    transport: transport.as_deref(),
                    ssh_target: ssh_target.as_deref(),
                    agent: agent.as_deref(),
                    program: program.as_deref(),
                    args: &args,
                }) {
                    Ok(_) => {
                        self.bootstrapped_initial_pty = true;
                    }
                    Err(err) => eprintln!("owo-mux pty session_create failed: {err}"),
                }
            }
            PtyShellAction::RenameSession { session_id, title } => {
                let target_pty = pty_map_snapshot
                    .get(&session_id)
                    .map_or(session_id.as_str(), String::as_str);
                if let Err(err) = self.request_pty_session_rename(target_pty, &title) {
                    eprintln!("owo-mux pty session_rename failed: {err}");
                }
            }
            PtyShellAction::MoveSession {
                session_id,
                folder_id,
            } => {
                let target_pty = pty_map_snapshot
                    .get(&session_id)
                    .map_or(session_id.as_str(), String::as_str);
                if let Err(err) = self.request_pty_session_move(target_pty, folder_id.as_deref()) {
                    eprintln!("owo-mux pty session_move failed: {err}");
                }
            }
            PtyShellAction::SetSessionCwd { session_id, cwd } => {
                let target_pty = pty_map_snapshot
                    .get(&session_id)
                    .map_or(session_id.as_str(), String::as_str);
                if let Err(err) = self.request_pty_session_set_cwd(&session_id, target_pty, &cwd) {
                    eprintln!("owo-mux pty session_set_cwd failed: {err}");
                }
            }
            PtyShellAction::CreateFolder {
                folder_id,
                name,
                sort_order,
            } => {
                if let Err(err) = self.request_pty_folder_create(&folder_id, &name, sort_order) {
                    eprintln!("owo-mux pty folder_create failed: {err}");
                }
            }
            PtyShellAction::RenameFolder { folder_id, name } => {
                if let Err(err) = self.request_pty_folder_rename(&folder_id, &name) {
                    eprintln!("owo-mux pty folder_rename failed: {err}");
                }
            }
            PtyShellAction::DeleteFolder { folder_id } => {
                if let Err(err) = self.request_pty_folder_delete(&folder_id) {
                    eprintln!("owo-mux pty folder_delete failed: {err}");
                }
            }
            PtyShellAction::ResizeSession {
                session_id,
                cols,
                rows,
            } => {
                let prefix_non_pty = session_id
                    .starts_with(crate::print_view::PRINT_SESSION_ID_PREFIX)
                    || session_id.starts_with("external:");
                let is_non_pty = prefix_non_pty || non_pty_session_ids.contains(&session_id);
                let is_contextual = contextual_session_ids.contains(&session_id);
                let target_pty = if is_non_pty {
                    None
                } else if let Some(mapped) = pty_map_snapshot.get(&session_id) {
                    Some(mapped.as_str())
                } else if is_contextual {
                    Some(session_id.as_str())
                } else {
                    live_pty_id
                };
                if let Some(sid) = target_pty {
                    if force_owod_refresh {
                        // XNU skips SIGWINCH when TIOCSWINSZ dims are unchanged; 1-col bounce forces full-screen TUI redraw.
                        let bounce_cols = if cols > 1 {
                            cols - 1
                        } else {
                            cols.saturating_add(1)
                        };
                        let _ = self.request_pty_session_resize(
                            sid,
                            (bounce_cols, rows),
                            terminal_cell_metrics,
                        );
                    }
                    if let Err(err) =
                        self.request_pty_session_resize(sid, (cols, rows), terminal_cell_metrics)
                    {
                        eprintln!("owo-mux pty session_resize failed: {err}");
                    }
                }
            }
            PtyShellAction::ReconnectActive { session_id } => {
                if session_id.starts_with(crate::print_view::PRINT_SESSION_ID_PREFIX)
                    || non_pty_session_ids.contains(&session_id)
                {
                    return;
                }
                let res = if let Some(host_id) = remote_host_by_session.get(&session_id) {
                    self.request_pty_reconnect(
                        &session_id,
                        pty_map_snapshot.get(&session_id).cloned(),
                        host_id,
                    )
                } else if let Some(pty_sid) = pty_map_snapshot.get(&session_id) {
                    self.request_pty_stream_open(&session_id, pty_sid, false)
                } else {
                    self.request_pty_session_create(PtyCreateSpec {
                        preset_id: None,
                        ui_session_id: &session_id,
                        session_id: if session_id.is_empty() {
                            None
                        } else {
                            Some(session_id.as_str())
                        },
                        is_auto_bootstrap: false,
                        title: "zsh",
                        folder_id: None,
                        cols,
                        rows,
                        cwd: if is_live_ws { Some(active_cwd) } else { None },
                        host_id: None,
                        transport: None,
                        ssh_target: None,
                        agent: None,
                        program: None,
                        args: &[],
                    })
                };
                if let Err(err) = res {
                    eprintln!("owo-mux pty reconnect failed: {err}");
                }
            }
            PtyShellAction::FilePush {
                session_id,
                host_id,
                ssh_target,
                local_path,
            } => {
                if let Err(err) = self.request_pty_file_push(PtyFilePushSpec {
                    ui_session_id: &session_id,
                    host_id: &host_id,
                    ssh_target: ssh_target.as_deref(),
                    local_path: &local_path,
                }) {
                    eprintln!("owo-mux pty file_push failed: {err}");
                }
            }
            PtyShellAction::ArtifactPull {
                artifact,
                ssh_target,
            } => {
                if let Err(err) =
                    self.request_pty_artifact_pull(&artifact, ssh_target.as_deref())
                {
                    eprintln!("owo-mux pty artifact_pull failed: {err}");
                }
            }
            PtyShellAction::CloseSession { session_id } => {
                if session_id.starts_with(crate::print_view::PRINT_SESSION_ID_PREFIX)
                    || session_id.starts_with(crate::calc_view::CALC_SESSION_ID_PREFIX)
                    || non_pty_session_ids.contains(&session_id)
                {
                    return;
                }
                self.preset_sync.deferred_creates.retain(|deferred| {
                    !matches!(
                        deferred,
                        PtyShellAction::CreateSession {
                            session_id: deferred_sid,
                            ..
                        } if *deferred_sid == session_id
                    )
                });
                self.inflight.remove_set_cwds_for(&session_id);
                if let Some(old_sid) = self.pty_stream_ids.remove(&session_id) {
                    self.send_stream_close(old_sid, "session_closed");
                }
                let target_pty = pty_map_snapshot
                    .get(&session_id)
                    .map_or(session_id.as_str(), String::as_str);
                if let Err(err) = self.request_pty_session_close(target_pty) {
                    eprintln!("owo-mux pty session_close failed: {err}");
                }
                deltas.push(ControlDelta::RemoveClosedPtyMapping {
                    ui_session_id: session_id.clone(),
                    target_pty: target_pty.to_owned(),
                });
            }
            PtyShellAction::CloseExternalApp { service_id } => {
                if let Err(err) = self.request_external_app_close(&service_id) {
                    eprintln!("owo-mux external app close '{service_id}' failed: {err}");
                }
            }
            PtyShellAction::SendInput { session_id, data } => {
                let target_pty = pty_map_snapshot
                    .get(&session_id)
                    .map_or(session_id.as_str(), String::as_str);
                if let Err(err) = self.request_pty_session_send(target_pty, &data) {
                    eprintln!("owo-mux pty session_send failed: {err}");
                }
            }
            PtyShellAction::LaunchPlugin { service_id, action } => {
                if let Err(err) = self.request_plugin_launch(&service_id, action.as_deref()) {
                    eprintln!("owo-mux plugin launch '{service_id}' failed: {err}");
                }
            }
            PtyShellAction::EnsureContextual {
                context_key,
                title,
                briefing,
                agent,
                effort,
                cols,
                rows,
                cwd,
            } => {
                let mut args = Map::new();
                args.insert("title".into(), Value::String(title));
                args.insert("session_role".into(), Value::String("contextual".into()));
                args.insert("context_key".into(), Value::String(context_key.clone()));
                if let Some(agent) = agent {
                    args.insert("context_agent".into(), Value::String(agent));
                }
                if let Some(effort) = effort {
                    args.insert("context_effort".into(), Value::String(effort));
                }
                args.insert("briefing".into(), Value::String(briefing));
                args.insert("cols".into(), Value::from(cols.max(8)));
                args.insert("rows".into(), Value::from(rows.max(4)));
                args.insert("spawn_pty".into(), Value::Bool(true));
                if let Some(cwd) = cwd.filter(|s| !s.is_empty()) {
                    args.insert("cwd".into(), Value::String(cwd));
                }
                if let Err(err) = self.send_service_call(
                    "ptyd",
                    "session_create",
                    args,
                    PendingMuxReq::PtyContextualCreate {
                        context_key: context_key.clone(),
                    },
                ) {
                    deltas.push(ControlDelta::FailContextualEnsure {
                        context_key,
                        retry_after_ms: self.clock_now_ms.saturating_add(5_000),
                        err_msg: err.to_string(),
                    });
                    eprintln!("owo-mux contextual session_create failed: {err}");
                }
            }
            PtyShellAction::ResetContextual {
                context_key,
                session_id,
            } => {
                if let Some(old_stream_id) = self.pty_stream_ids.remove(&session_id) {
                    self.send_stream_close(old_stream_id, "contextual_reset");
                }
                deltas.push(ControlDelta::ClearContextualPty {
                    context_key: Some(context_key),
                    session_id: session_id.clone(),
                });
                if let Err(err) = self.request_pty_session_close(&session_id) {
                    eprintln!("owo-mux contextual session_close failed: {err}");
                }
                self.pty_refresh_queued = true;
            }
            PtyShellAction::PromoteContextual { session_id, title } => {
                let mut args = Map::new();
                args.insert("session_id".into(), Value::String(session_id.clone()));
                args.insert("title".into(), Value::String(title));
                args.insert("session_role".into(), Value::String("primary".into()));
                args.insert("spawn_pty".into(), Value::Bool(false));
                if let Err(err) = self.send_service_call(
                    "ptyd",
                    "session_create",
                    args,
                    PendingMuxReq::PtyContextualPromote { session_id },
                ) {
                    eprintln!("owo-mux contextual promote failed: {err}");
                }
            }
        }
    }

    fn on_pty_session_list_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        requested_active: String,
        result: Map<String, Value>,
    ) {
        let first_list = !self.pty_list_checked;
        self.pty_list_checked = true;
        let clear_if_empty = self.bootstrapped_initial_pty;
        let in_flight_set_cwds = self.inflight.in_flight_set_cwds();
        let (had_live, attach_active) = if let Ok(mut ctrl) = controller.lock() {
            let guard = ctrl.runtime_mut();
            guard.record_wire_frame_record(wire);
            let can_attach = self
                .backoffs
                .pty_retry_after
                .is_none_or(|t| self.clock_now_ms >= t);
            let arm_ws = first_list && self.config_sync.last_workspace.is_none();
            let Some((had_live, ws_baseline, attach)) = guard.apply_ptyd_session_list_reply(
                &requested_active,
                &result,
                clear_if_empty,
                &in_flight_set_cwds,
                arm_ws,
                can_attach,
            ) else {
                self.pty_list_checked = !first_list;
                self.pty_refresh_queued = true;
                return;
            };
            if let Some(ws) = ws_baseline {
                self.config_sync.arm_workspace_baseline_and_seed(
                    ws,
                    guard.has_unsynced_print_dismissals(),
                    self.startup_remote_workspace.as_ref(),
                    guard.print_dismissal_gen(),
                    self.clock_now_ms,
                );
            }
            (had_live, attach)
        } else {
            (false, None)
        };
        if had_live {
            self.bootstrapped_initial_pty = true;
        }
        let mut list_args = Map::new();
        list_args.insert("role".into(), Value::String("contextual".into()));
        if let Err(err) = self.send_service_call(
            "ptyd",
            "session_list",
            list_args,
            PendingMuxReq::PtyContextualList,
        ) {
            eprintln!("owo-mux contextual session_list failed: {err}");
        }
        if let Some(sid) = attach_active {
            if let Err(err) = self.request_pty_stream_open(&sid, &sid, false) {
                eprintln!("owo-mux session_list stream.open failed: {err}");
                let mut deltas = vec![ControlDelta::SetLastPtydError(Some(err.to_string()))];
                Self::flush_deltas(controller, &mut deltas);
                self.backoffs.pty_retry_after = Some(self.clock_now_ms.saturating_add(1_000));
            }
        }
    }

    fn on_pty_session_create_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        ui_session_id: String,
        is_auto_bootstrap: bool,
        result: Map<String, Value>,
    ) {
        let created_id = result
            .get("session")
            .and_then(|s| s.get("session_id"))
            .or_else(|| result.get("session_id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let Some(sid) = created_id else {
            let mut deltas = vec![
                ControlDelta::RecordWireFrame(wire),
                ControlDelta::SetLastPtydError(Some(
                    "session_create returned no session_id".to_owned(),
                )),
            ];
            Self::flush_deltas(controller, &mut deltas);
            self.backoffs.pty_retry_after = Some(self.clock_now_ms.saturating_add(1_000));
            return;
        };
        self.bootstrapped_initial_pty = true;
        let target_ui_id = if let Ok(mut ctrl) = controller.lock() {
            let guard = ctrl.runtime_mut();
            guard.record_wire_frame_record(wire);
            let (resolved_ui, queue_refresh, rekeyed) = guard.resolve_created_pty_session(
                &ui_session_id,
                &sid,
                is_auto_bootstrap,
                &result,
            );
            if rekeyed {
                self.inflight.rekey_set_cwds(&ui_session_id, &sid);
            }
            if queue_refresh {
                self.pty_refresh_queued = true;
            }
            resolved_ui
        } else {
            ui_session_id
        };
        if let Err(err) = self.request_pty_stream_open(&target_ui_id, &sid, false) {
            eprintln!("owo-mux pty stream.open after create failed: {err}");
            let mut deltas = vec![ControlDelta::SetLastPtydError(Some(err.to_string()))];
            Self::flush_deltas(controller, &mut deltas);
            self.backoffs.pty_retry_after = Some(self.clock_now_ms.saturating_add(1_000));
        }
    }

    fn on_pty_session_create_err(
        &mut self,
        deltas: &mut Vec<ControlDelta>,
        method: &str,
        ui_session_id: String,
        is_auto_bootstrap: bool,
        retry_args: Option<Box<Map<String, Value>>>,
        error: &ErrorObject,
    ) {
        if error.code == ErrorCode::Conflict {
            if let Some(retry) = retry_args {
                eprintln!(
                    "owo-mux pty session_create CONFLICT ({}); retrying without session_id",
                    error.message
                );
                if let Err(err) = self.send_pty_session_create_args(
                    *retry,
                    PendingMuxReq::PtySessionCreate {
                        ui_session_id,
                        is_auto_bootstrap,
                        retry_args: None,
                    },
                ) {
                    eprintln!("owo-mux pty session_create CONFLICT retry failed: {err}");
                    deltas.push(ControlDelta::SetLastPtydError(Some(err.to_string())));
                    self.backoffs.pty_retry_after = Some(self.clock_now_ms.saturating_add(2_000));
                }
                return;
            }
        }
        self.backoffs.pty_retry_after = Some(self.clock_now_ms.saturating_add(2_000));
        deltas.push(ControlDelta::SetLastPtydError(Some(format!(
            "{}: {}",
            error.code, error.message
        ))));
        eprintln!(
            "owo-mux pty '{method}' failed ({}): {}",
            error.code, error.message
        );
    }

    fn on_pty_stream_open_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        ui_session_id: String,
        pty_session_id: String,
        framed: bool,
        result: &Map<String, Value>,
    ) {
        let mut attached = false;
        let mut attached_key: Option<String> = None;
        let close_sid: Option<u32>;

        match self.recv_typed_stream_open_fd(result, StreamFdKind::Socket) {
            Ok((sid, fd)) => {
                close_sid = Some(sid);
                let key = if ui_session_id.is_empty() {
                    pty_session_id.clone()
                } else {
                    ui_session_id.clone()
                };
                match fd {
                    ReceivedStreamFd::Os(os_fd) => {
                        // Drain initial header/scrollback bytes strictly off-lock so replay
                        // feeds through `FeedMode::Replay` with zero lock stall.
                        let prepared = prepare_pty_stream_off_lock(os_fd);
                        match controller.lock() {
                            Ok(mut ctrl) => {
                                let guard = ctrl.runtime_mut();
                                guard.record_wire_frame_record(wire);
                                match guard.attach_prepared_pty_stream(
                                    &ui_session_id,
                                    pty_session_id,
                                    prepared,
                                    framed,
                                ) {
                                    Ok(true) => {
                                        attached = true;
                                        attached_key = Some(key);
                                        guard.set_last_ptyd_error(None);
                                    }
                                    Ok(false) => {
                                        // Stale session closed while opening.
                                    }
                                    Err(err) => {
                                        eprintln!(
                                            "owo-mux attach_live_pty_for_session(stream_id={sid}, framed={framed}) failed: {err}"
                                        );
                                        guard.set_last_ptyd_error(Some(err.to_string()));
                                    }
                                }
                            }
                            Err(_) => {
                                eprintln!(
                                    "owo-mux controller lock poisoned during pty attach(stream_id={sid})"
                                );
                            }
                        }
                    }
                    #[cfg(test)]
                    ReceivedStreamFd::Mock(handle) => {
                        if let Ok(mut ctrl) = controller.lock() {
                            let guard = ctrl.runtime_mut();
                            guard.record_wire_frame_record(wire);
                            if guard
                                .check_pty_stream_attach_eligible(&ui_session_id, &pty_session_id)
                            {
                                handle.mark_attached();
                                attached = true;
                                attached_key = Some(key);
                                guard.set_last_ptyd_error(None);
                            }
                        }
                    }
                }
            }
            Err((csid, err_msg)) => {
                close_sid = csid;
                let mut deltas = vec![
                    ControlDelta::RecordWireFrame(wire),
                    ControlDelta::SetLastPtydError(Some(err_msg)),
                ];
                Self::flush_deltas(controller, &mut deltas);
            }
        }

        if attached {
            if let (Some(key), Some(sid)) = (attached_key, close_sid) {
                if let Some(old_sid) = self.pty_stream_ids.insert(key, sid) {
                    if old_sid != sid {
                        self.send_stream_close(old_sid, "pty_stream_replaced");
                    }
                }
            }
            self.pty_attached_since = Some(self.clock_now_ms);
            self.backoffs.pty_retry_after = None;
        } else {
            if let Some(sid) = close_sid {
                self.send_stream_close(sid, "pty_attach_failed");
            }
            self.backoffs.on_pty_failure(self.clock_now_ms);
            self.pty_list_checked = false;
            self.pty_refresh_queued = true;
        }
    }

    fn on_pty_stream_open_err(
        &mut self,
        deltas: &mut Vec<ControlDelta>,
        method: &str,
        ctx: PtyStreamOpenErrCtx,
        error: &ErrorObject,
    ) {
        let PtyStreamOpenErrCtx {
            ui_session_id,
            pty_session_id,
            framed,
            is_contextual,
        } = ctx;
        if framed {
            let msg_low = error.message.to_ascii_lowercase();
            if error.code == ErrorCode::Unavailable
                || msg_low.contains("not found")
                || msg_low.contains("unknown session")
            {
                self.backoffs.on_pty_failure(self.clock_now_ms);
                self.pty_list_checked = false;
                self.pty_refresh_queued = true;
                deltas.push(ControlDelta::SetLastPtydError(Some(format!(
                    "{}: {}",
                    error.code, error.message
                ))));
            } else {
                // Legacy `owo-ptyd` fallback: retry once with raw `pty.<session_id>`.
                eprintln!(
                    "owo-mux pty-framed stream.open rejected ({}): {}; retrying legacy pty.<id>",
                    error.code, error.message
                );
                if let Err(err) = self.request_pty_stream_open_with_framing(
                    &ui_session_id,
                    &pty_session_id,
                    false,
                    is_contextual,
                ) {
                    self.backoffs.on_pty_failure(self.clock_now_ms);
                    deltas.push(ControlDelta::SetLastPtydError(Some(err.to_string())));
                    eprintln!("owo-mux legacy pty stream.open retry failed: {err}");
                }
            }
        } else {
            self.backoffs.on_pty_failure(self.clock_now_ms);
            self.pty_list_checked = false;
            self.pty_refresh_queued = true;
            deltas.push(ControlDelta::SetLastPtydError(Some(format!(
                "{}: {}",
                error.code, error.message
            ))));
            eprintln!(
                "owo-mux pty '{method}' failed ({}): {}",
                error.code, error.message
            );
        }
    }

    fn on_pty_contextual_create_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        context_key: String,
        result: Map<String, Value>,
    ) {
        let created_id = result
            .get("session")
            .and_then(|s| s.get("session_id"))
            .or_else(|| result.get("session_id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let Some(sid) = created_id else {
            let mut deltas = vec![
                ControlDelta::RecordWireFrame(wire),
                ControlDelta::FailContextualEnsure {
                    context_key,
                    retry_after_ms: self.clock_now_ms.saturating_add(5_000),
                    err_msg: "contextual session_create returned no session_id".to_owned(),
                },
            ];
            Self::flush_deltas(controller, &mut deltas);
            return;
        };
        let agent_pill = result
            .get("session")
            .and_then(format_contextual_agent_pill);
        if let Ok(mut ctrl) = controller.lock() {
            let guard = ctrl.runtime_mut();
            guard.record_wire_frame_record(wire);
            let _ = guard.bind_contextual_pty_and_check_open(
                &context_key,
                &sid,
                agent_pill.as_deref(),
                true,
            );
        }
        if let Err(err) = self.request_pty_stream_open(&sid, &sid, true) {
            eprintln!("owo-mux contextual stream.open failed: {err}");
        }
    }

    fn on_pty_contextual_list_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        result: Map<String, Value>,
    ) {
        let mut to_open = Vec::new();
        if let Ok(mut ctrl) = controller.lock() {
            let guard = ctrl.runtime_mut();
            guard.record_wire_frame_record(wire);
            if let Some(sessions) = result.get("sessions").and_then(Value::as_array) {
                for item in sessions {
                    if item.get("live").and_then(Value::as_bool) == Some(false) {
                        continue;
                    }
                    let rec = item.get("session").unwrap_or(item);
                    let Some(sid) = rec.get("session_id").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(key) = rec.get("context_key").and_then(Value::as_str) else {
                        continue;
                    };
                    let agent_pill = format_contextual_agent_pill(rec);
                    let open_in_flight = self.inflight.has_pty_stream_open_for(sid);
                    if guard.bind_contextual_pty_and_check_open(
                        key,
                        sid,
                        agent_pill.as_deref(),
                        open_in_flight,
                    ) {
                        to_open.push(sid.to_owned());
                    }
                }
            }
        }
        for sid in to_open {
            if let Err(err) = self.request_pty_stream_open(&sid, &sid, true) {
                eprintln!("owo-mux contextual reattach stream.open failed: {err}");
            }
        }
    }

    fn on_pty_reconnect_ok<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        wire: WireFrameRecord,
        ui_session_id: String,
        pty_session_id: Option<String>,
        host_id: String,
        result: Map<String, Value>,
    ) {
        let link_state = controller
            .lock()
            .ok()
            .map(|mut ctrl| {
                let guard = ctrl.runtime_mut();
                guard.record_wire_frame_record(wire);
                guard.apply_ptyd_reconnect_result(&ui_session_id, &host_id, &result)
            })
            .unwrap_or(SessionLinkState::Disconnected);
        if link_state == SessionLinkState::Connected {
            let target_pty = pty_session_id.as_deref().unwrap_or(ui_session_id.as_str());
            if let Err(err) = self.request_pty_stream_open(&ui_session_id, target_pty, false) {
                eprintln!("owo-mux reconnect stream.open failed: {err}");
            }
        }
    }

    fn handle_notify<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        method: String,
        params: Map<String, Value>,
    ) -> Result<Option<ConnectedMuxExit>, RenderError> {
        if method == "hub.draining" {
            return Ok(Some(ConnectedMuxExit::HubDraining {
                reconnect_after_ms: parse_hub_draining_reconnect_ms(&params),
            }));
        } else if method == "log.record" {
            let mut deltas = vec![ControlDelta::IngestLogRecord(params)];
            Self::flush_deltas(controller, &mut deltas);
        } else if method == "stream.close" {
            let closed_id = params
                .get("stream_id")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let detach_buddy = closed_id.is_none() || closed_id == self.shm_stream_id;
            if detach_buddy {
                self.shm_stream_id = None;
            }
            let mut closed_sessions = Vec::new();
            if let Some(cid) = closed_id {
                closed_sessions = self
                    .pty_stream_ids
                    .iter()
                    .filter(|&(_, &sid)| sid == cid)
                    .map(|(ui_id, _)| ui_id.clone())
                    .collect();
                self.pty_stream_ids.retain(|_, sid| *sid != cid);
                if !closed_sessions.is_empty() {
                    let is_attach_failure = reason.contains("attach_failed")
                        || reason.contains("not_found")
                        || reason.contains("closed");
                    self.backoffs.on_pty_failure(self.clock_now_ms);
                    if is_attach_failure {
                        self.pty_list_checked = false;
                        self.pty_refresh_queued = true;
                    }
                }
            }
            if let Ok(mut ctrl) = controller.lock() {
                let guard = ctrl.runtime_mut();
                if detach_buddy {
                    guard.detach_shm();
                }
                if (closed_id.is_none() || closed_id == guard.print_shm_stream_id())
                    && guard.detach_print_shm().is_some()
                {
                    guard.record_print_shm_failure(format!(
                        "print camera SHM stream closed ({reason})"
                    ));
                    guard.notify_host_wake();
                }
                if !closed_sessions.is_empty() {
                    guard.detach_closed_pty_streams(&closed_sessions);
                }
            }
        } else if method == "state.delta" {
            let svc_id = params.get("service_id").and_then(Value::as_str);
            let key = params
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let removed = params
                .get("removed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let payload = params.get("payload").and_then(Value::as_object).cloned();
            if svc_id == Some("buddy") {
                self.on_buddy_state_delta(removed);
            }
            let mut ptyd_online_edge = None;
            let mut ptyd_offline_deltas = Vec::new();
            if svc_id == Some("ptyd") {
                if !removed {
                    self.ptyd_seen = true;
                    self.ptyd_online = true;
                    self.backoffs.artifact_list_retry_after = None;
                    ptyd_online_edge = Some(true);
                } else if key == "overview" {
                    self.ptyd_online = false;
                    self.ptyd_seen = false;
                    self.pty_list_checked = false;
                    let dropped = self.inflight.drop_pty_on_ptyd_offline();
                    self.pty_stream_ids.clear();
                    self.backoffs.pty.on_handshake_complete();
                    ptyd_online_edge = Some(false);
                    ptyd_offline_deltas = collect_ptyd_offline_deltas(
                        dropped,
                        self.clock_now_ms.saturating_add(1_000),
                    );
                }
            }
            let invalidate_workspace_poll =
                svc_id == Some("auth") && !key.ends_with(".applied_config") && !removed;
            let mut print_went_online = false;
            if svc_id == Some("print") && !removed && !self.print_online {
                self.print_online = true;
                print_went_online = true;
            }
            let wire_bytes = serde_json::to_vec(&params).map_or(0, |buf| buf.len());
            let mut deltas = vec![
                ControlDelta::ApplyStateDelta {
                    service_id: svc_id.map(ToOwned::to_owned),
                    key: key.to_owned(),
                    removed,
                    payload,
                    invalidate_workspace_poll,
                    print_went_online,
                    ptyd_online_edge,
                },
                ControlDelta::RecordWireFrame(WireFrameRecord {
                    src: svc_id.unwrap_or("owod").to_owned(),
                    dst: "owo-mux".to_owned(),
                    label: "state.delta".to_owned(),
                    latency_us: 0,
                    bytes: wire_bytes,
                    payload: json!({ "service_id": svc_id, "key": key, "removed": removed }),
                }),
                ControlDelta::NotifyHostWake,
            ];
            deltas.extend(ptyd_offline_deltas);
            Self::flush_deltas(controller, &mut deltas);
        } else if matches!(
            method.as_str(),
            "event.emit" | "events.emit" | "events.event"
        ) {
            let topic = params
                .get("topic")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let payload = params.get("payload").and_then(Value::as_object);
            let needs_cfg = if topic == "config.changed"
                && self.config_sync.should_suppress_echo(payload)
            {
                if let Some(rev) = payload
                    .and_then(|p| p.get("config_rev"))
                    .and_then(Value::as_u64)
                {
                    self.config_sync.note_config_rev(Some(rev));
                    self.publish_mux_applied_config(rev);
                }
                false
            } else if let (Some(p), Ok(mut ctrl)) = (payload, controller.lock()) {
                let guard = ctrl.runtime_mut();
                let event_payload = Value::Object(p.clone());
                let wire_bytes = serde_json::to_vec(&params).map_or_else(
                    |_| serde_json::to_vec(&event_payload).map_or(0, |buf| buf.len()),
                    |buf| buf.len(),
                );
                guard.record_wire_frame_record(WireFrameRecord {
                    src: "owod".to_owned(),
                    dst: "owo-mux".to_owned(),
                    label: topic.to_owned(),
                    latency_us: 0,
                    bytes: wire_bytes,
                    payload: event_payload,
                });
                guard.apply_event(topic, p)
            } else {
                topic == "config.changed"
            };
            if needs_cfg {
                self.send_config_get()?;
            }
        } else if method.ends_with(".job.progress") {
            let mut deltas = vec![ControlDelta::ApplyJobProgress { method, params }];
            Self::flush_deltas(controller, &mut deltas);
        }
        Ok(None)
    }

    fn handle_inbound_req<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        id: u64,
        method: String,
        params: Map<String, Value>,
    ) -> Result<(), RenderError> {
        if method == "service.call" {
            let call = match ForwardedServiceCall::from_params_map(params) {
                Ok(c) => c,
                Err(err) => {
                    self.transport.send_frame(&Envelope::ResErr {
                        id,
                        error: err.to_error_object(),
                    })?;
                    return Ok(());
                }
            };
            let now_ms = self.clock_now_ms;
            let socket_path = &self.socket_path;
            let mut executed = false;
            let outcome = self.idempotency.run_call(&call, now_ms, |c| {
                executed = true;
                let res = if c.action == "caffeine" {
                    set_caffeine(socket_path, controller, Some(&c.arguments))
                } else {
                    handle_mux_service_call(
                        controller,
                        &c.action,
                        Some(&c.arguments),
                        c.deadline_unix_ms,
                    )
                };
                res.map_err(|(code, msg)| ErrorObject::new(code, msg))
            });
            match outcome {
                Ok(result) => {
                    if executed {
                        if let Ok(ctrl) = controller.lock() {
                            ctrl.runtime().notify_host_wake();
                        }
                    }
                    self.transport.send_frame(&Envelope::ResOk { id, result })?;
                }
                Err(error) => {
                    self.transport.send_frame(&Envelope::ResErr { id, error })?;
                }
            }
        } else {
            self.transport.send_frame(&Envelope::ResErr {
                id,
                error: ErrorObject::new(
                    ErrorCode::MethodNotFound,
                    format!("owo-mux does not handle direct method '{method}'"),
                ),
            })?;
        }
        Ok(())
    }
}

/// Redacts raw Calc sheet contents (`source_text`, `lines`, `vars`, `kpi`) before recording
/// an inbound RPC reply into [`crate::monitor_wire::MonitorWireState`] (`PROG-081`), matching
/// `owo-log.db` metadata-only redaction while leaving non-Calc RPC wire inspection unchanged.
fn redacted_wire_payload(kind: &PendingMuxReq, result: &Map<String, Value>) -> Value {
    if !matches!(
        kind,
        PendingMuxReq::CalcTabGet { .. } | PendingMuxReq::CalcTabEdit { .. }
    ) {
        return Value::Object(result.clone());
    }
    let mut meta = Map::new();
    for key in [
        "wb_id",
        "tab_id",
        "tab_rev",
        "eval_rev",
        "workbook_rev",
        "error_count",
        "content_trust",
    ] {
        if let Some(val) = result.get(key) {
            meta.insert(key.to_owned(), val.clone());
        }
    }
    if let Some(src) = result.get("source_text").and_then(Value::as_str) {
        meta.insert("source_bytes".to_owned(), Value::from(src.len() as u64));
    }
    meta.insert("redacted".to_owned(), Value::Bool(true));
    Value::Object(meta)
}

/// Thin production [`MuxControlTransport`] adapter wrapping an `owod.sock` Unix domain socket.
pub(crate) struct UnixControlTransport {
    stream: std::os::unix::net::UnixStream,
    max_frame_bytes: usize,
}

impl UnixControlTransport {
    pub(crate) const fn new(
        stream: std::os::unix::net::UnixStream,
        max_frame_bytes: usize,
    ) -> Self {
        Self {
            stream,
            max_frame_bytes,
        }
    }
}

impl MuxControlTransport for UnixControlTransport {
    fn send_frame(&mut self, env: &Envelope) -> Result<(), CtlError> {
        owo_ctl::write_frame(&mut self.stream, env, self.max_frame_bytes)
    }

    fn recv_frame(&mut self) -> Result<Envelope, CtlError> {
        owo_ctl::read_frame(&mut self.stream, self.max_frame_bytes)
    }

    fn wait_readable(&self, timeout: Duration) -> Result<TransportReadiness, CtlError> {
        use std::os::fd::AsRawFd as _;
        let ready = owo_ctl::wait_ready(
            self.stream.as_raw_fd(),
            owo_ctl::PollInterest::Readable,
            timeout,
        )?;
        Ok(TransportReadiness {
            readable: ready.readable,
            hangup: ready.hangup,
        })
    }

    fn recv_stream_fd(
        &mut self,
        kind: StreamFdKind,
    ) -> Result<(usize, [u8; 4], ReceivedStreamFd), CtlError> {
        use std::os::fd::AsRawFd as _;
        let mut tag = [0u8; 4];
        let (n, fd) = owo_ctl::recv_stream_fd(self.stream.as_raw_fd(), &mut tag, kind)?;
        Ok((n, tag, ReceivedStreamFd::Os(fd)))
    }
}

// Field order matches intended drop order (`control_guard` before `session` before transport).
struct ConnectedSessionHandshake<R: MuxRenderTarget, C: Clock, B: AudioOutputBackend> {
    control_guard: SessionControlGuard<R, C, B>,
    session: MuxControlSession<UnixControlTransport>,
}

impl MuxControlSession<UnixControlTransport> {
    fn handshake_unix<
        R: MuxRenderTarget,
        C: LiveClockCatchUp + Send + Sync + 'static,
        B: AudioOutputBackend,
    >(
        socket_path: &Path,
        hub: ConnectedMuxHub,
        controller: &Arc<Mutex<MuxController<R, C, B>>>,
        sync_cursor_out: &mut SyncCursor,
    ) -> Result<ConnectedSessionHandshake<R, C, B>, RenderError> {
        let ConnectedMuxHub {
            mut session,
            max_frame_bytes,
            pid,
        } = hub;

        let cfg_res = session.call_buffering("config.get", Map::new())?;
        let startup_cfg = match cfg_res.get("config") {
            Some(Value::Object(cfg_map)) => Some(cfg_map.clone()),
            _ => None,
        };
        let startup_cfg_rev = cfg_res.get("config_rev").and_then(Value::as_u64);
        let startup_schema = session.call_buffering("config.schema", Map::new()).ok();
        let startup_components = session
            .call_buffering("service.component.list", Map::new())
            .ok();
        let startup_discover = session.call_buffering("service.discover", Map::new()).ok();

        let hello_epoch = session.hello.hub_epoch;
        let since_seq = session.cursor.since_seq_for_epoch(hello_epoch);
        let ev_sub = EventSubscribeParams {
            topics: vec![
                "config.changed".to_owned(),
                "buddy.audio.cmd".to_owned(),
                "buddy.pack.updated".to_owned(),
                "speak.*".to_owned(),
                "ptyd.*".to_owned(),
                "artifact.*".to_owned(),
                "artifacts.*".to_owned(),
            ],
            hub_epoch: since_seq.and(hello_epoch),
            since_seq,
            extra: Map::new(),
        };
        let ev_map = match serde_json::to_value(&ev_sub) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        };
        let _ = session.call_buffering("events.subscribe", ev_map)?;

        let mut watch_targets: Vec<String> = [
            "hw", "speak", "buddy", "print", "osrs", "ptyd", "auth", "stats", "updater", "mux",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        if let Some(discover) = startup_discover.as_ref() {
            if let Some(products) = discover.get("products").and_then(Value::as_array) {
                for product in products {
                    if let Some(service_id) = product.get("service_id").and_then(Value::as_str) {
                        if !watch_targets.iter().any(|id| id == service_id) {
                            watch_targets.push(service_id.to_owned());
                        }
                    }
                }
            }
        }
        if let Some(components) = startup_components.as_ref() {
            if let Some(list) = components.get("components").and_then(Value::as_array) {
                for component in list {
                    if let Some(service_id) = component.get("service_id").and_then(Value::as_str) {
                        if !watch_targets.iter().any(|id| id == service_id) {
                            watch_targets.push(service_id.to_owned());
                        }
                    }
                }
            }
        }
        let mut watch_res = Map::new();
        // Hub keeps at most 32 additive filters per connection. Past that, one wildcard
        // watch keeps Mux live instead of failing startup with ResourceExhausted.
        let watch_filters: Vec<Option<String>> = if watch_targets.len() > 32 {
            vec![None]
        } else {
            watch_targets.iter().cloned().map(Some).collect()
        };
        for (idx, service_id) in watch_filters.iter().enumerate() {
            let watch_map = match serde_json::to_value(&StateWatchParams {
                service_id: service_id.clone(),
                key: None,
                host_id: None,
                hub_epoch: if idx == 0 {
                    since_seq.and(hello_epoch)
                } else {
                    None
                },
                since_seq: if idx == 0 { since_seq } else { None },
            }) {
                Ok(Value::Object(m)) => m,
                _ => Map::new(),
            };
            let next = session.call_buffering("state.watch", watch_map)?;
            if idx == 0 {
                watch_res = next;
            } else if let Some(entries) = next.get("snapshot").and_then(Value::as_array) {
                let snapshot = watch_res
                    .entry("snapshot".to_owned())
                    .or_insert_with(|| Value::Array(Vec::new()));
                if let Some(existing) = snapshot.as_array_mut() {
                    existing.extend(entries.iter().cloned());
                }
            }
        }
        session.cursor.clear_resync();
        let mut buddy_seen = false;
        let mut ptyd_seen = false;
        let mut print_online = startup_discover
            .as_ref()
            .is_some_and(|d| service_entry_is_online(d, "products", "print", true));
        if let Some(entries) = watch_res.get("snapshot").and_then(Value::as_array) {
            for entry in entries {
                if let Some(obj) = entry.as_object() {
                    let svc_id = obj.get("service_id").and_then(Value::as_str);
                    if svc_id == Some("buddy") {
                        buddy_seen = true;
                    }
                    if svc_id == Some("ptyd") {
                        ptyd_seen = true;
                    }
                    if svc_id == Some("print") {
                        print_online = true;
                    }
                }
            }
        }

        let mut config_sync = ConfigSyncState::new();
        config_sync.note_config_rev(startup_cfg_rev.or(Some(session.hello.snapshot.config_rev)));
        let mut config_writer = ConfigWriterWorker::spawn(
            socket_path.to_owned(),
            config_sync.origin_client_id.clone(),
            Arc::clone(&config_sync.known_config_rev),
        )
        .map_err(|e| RenderError::CommandExecution(format!("config writer spawn failed: {e}")))?;
        let startup_clock = {
            let mut ctrl = controller.lock().map_err(|_| {
                RenderError::CommandExecution("mux controller lock poisoned".into())
            })?;
            let guard = ctrl.runtime_mut();
            guard.catch_up_live_clock();
            if let Some(ref schema_map) = startup_schema {
                let _ = guard.apply_config_schema(schema_map);
            }
            if let Some(ref comp_map) = startup_components {
                let _ = guard.apply_component_list(comp_map);
            }
            if let Some(ref disc_map) = startup_discover {
                let _ = guard.apply_service_discover(disc_map);
            }
            let startup_overrides =
                DisplayStartupOverrides::from_pre_startup(&guard.persisted_display_state());
            if let Some(ref cfg_map) = startup_cfg {
                let effective_cfg = startup_overrides.filter_startup_cfg(cfg_map);
                if let Err(err) = guard.apply_config_map_with_rev(&effective_cfg, startup_cfg_rev) {
                    eprintln!("owo-mux startup config apply warning: {err}");
                }
            }
            if startup_cfg.is_some() && !guard.persisted_workspace_applied() {
                guard.mark_startup_workspace_absent();
            }
            let (display_snap, ws_snap, presets_snap, settings_snap) =
                guard.snapshot_persisted_config(ptyd_seen, false);
            config_sync.arm_display_baseline_and_seed(
                display_snap,
                startup_cfg.as_ref(),
                startup_overrides,
                guard.now_ms(),
            );
            if let Some(ws) = ws_snap {
                config_sync.arm_workspace_baseline_and_seed(
                    ws,
                    guard.has_unsynced_print_dismissals(),
                    startup_cfg.as_ref().and_then(|c| c.get("mux.workspace")),
                    guard.print_dismissal_gen(),
                    guard.now_ms(),
                );
            }
            config_sync.arm_presets_baseline(presets_snap);
            config_sync.arm_settings_baseline(settings_snap);
            guard.clock_arc()
        };

        // Flush startup display seed before registering so later Control writes do not race the debounce.
        startup_clock.catch_up_live();
        config_writer.flush_pending_blocking(&mut config_sync, startup_clock.as_ref());
        if let Some(acked_gen) = config_sync.take_acked_print_dismissal_gen() {
            if let Ok(mut ctrl) = controller.lock() {
                ctrl.runtime_mut().ack_print_dismissal_overrides(acked_gen);
            }
        }

        let reg = RegisterParams {
            service_id: MUX_SERVICE_ID.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid,
            host_id: None,
            capabilities: vec!["commands".into(), "state".into(), "events".into()],
            abilities: build_mux_ability_manifest(),
            extra: Map::new(),
        };
        let reg_map = match serde_json::to_value(&reg) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        };
        let _ = session.call_buffering("service.register", reg_map)?;
        *sync_cursor_out = session.cursor.clone();
        sync_cursor_out.clear_resync();
        let buffered_envelopes: VecDeque<Envelope> =
            std::mem::take(&mut session.buffered_frames).into();
        let stream = session.client.into_inner();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .map_err(|err| CtlError::io("set_read_timeout", err))?;
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|err| CtlError::io("set_write_timeout", err))?;

        let applied_rev = config_sync
            .known_config_rev
            .load(Ordering::Acquire)
            .max(startup_cfg_rev.unwrap_or(0));

        let initial_clock_ms = startup_clock.now_ms();
        // Client and service connections must be distinct.
        let selection_lifetime = Arc::new(());
        let sender = start_session_client(
            socket_path.to_owned(),
            Arc::downgrade(&selection_lifetime),
            startup_clock,
        )?;
        {
            let mut ctrl = controller
                .lock()
                .map_err(|_| RenderError::CommandExecution("Mux controller unavailable".into()))?;
            ctrl.runtime_mut().connect_session_control(sender);
        }
        let session_control_guard = SessionControlGuard::new(
            Arc::clone(controller),
            selection_lifetime,
        );
        // Apply startup snapshot only after selection client is live.
        if let Some(entries) = watch_res.get("snapshot").and_then(Value::as_array) {
            let mut ctrl = controller.lock().map_err(|_| {
                RenderError::CommandExecution("mux controller lock poisoned".into())
            })?;
            let guard = ctrl.runtime_mut();
            guard.catch_up_live_clock();
            guard.workspace_mut().clear_permissions_for_resync();
            guard.apply_state_watch_snapshot(entries, false);
        }

        let transport = UnixControlTransport::new(stream, max_frame_bytes);
        let mut control_session = Self::new_with_writer(
            transport,
            socket_path.to_owned(),
            pid,
            config_sync,
            config_writer,
        );
        control_session.clock_now_ms = initial_clock_ms;
        control_session.publish_mux_applied_config(applied_rev);
        control_session.startup_default_preset = startup_cfg
            .as_ref()
            .and_then(|cfg| cfg.get("mux.default_session_preset"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        control_session.startup_remote_workspace = startup_cfg
            .as_ref()
            .and_then(|cfg| cfg.get("mux.workspace").cloned());
        control_session.buffered_envelopes = buffered_envelopes;
        control_session.buddy_seen = buddy_seen;
        control_session.buddy_online = buddy_seen;
        control_session.ptyd_seen = ptyd_seen;
        control_session.ptyd_online = ptyd_seen;
        control_session.print_online = print_online;
        Ok(ConnectedSessionHandshake {
            control_guard: session_control_guard,
            session: control_session,
        })
    }

    /// Runs one full connected Unix-socket control session from handshake through clean shutdown
    /// or disconnect, preserving `idempotency_slot` and `sync_cursor_out` across reconnects.
    pub(crate) fn run_unix_connected_session<
        R: MuxRenderTarget,
        C: LiveClockCatchUp + Send + Sync + 'static,
        B: AudioOutputBackend,
    >(
        socket_path: &Path,
        hub: ConnectedMuxHub,
        controller: Arc<Mutex<MuxController<R, C, B>>>,
        shutdown: Arc<AtomicBool>,
        sync_cursor_out: &mut SyncCursor,
        idempotency_slot: &mut IdempotencyTable,
    ) -> Result<ConnectedMuxExit, RenderError> {
        // Bind `session_control_guard` last so it drops first (before transport and session).
        let ConnectedSessionHandshake {
            mut session,
            control_guard: mut session_control_guard,
        } = Self::handshake_unix(socket_path, hub, &controller, sync_cursor_out)?;
        std::mem::swap(&mut session.idempotency, idempotency_slot);

        let result = session.run_connected_loop(&controller, shutdown.as_ref(), sync_cursor_out);
        if matches!(result, Ok(ConnectedMuxExit::ShutdownSignal)) {
            session_control_guard.mark_clean_shutdown();
        }
        session.on_disconnect(&controller, "Hub connection closed before Buddy replied");
        std::mem::swap(&mut session.idempotency, idempotency_slot);
        result
    }
}

#[cfg(test)]
pub(crate) use tests::FakeControlTransport;

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicU64;

    use owo_ctl::{
        read_frame, send_stream_fd, write_frame, InjectBatchParams, InjectEvent, ShmRegion,
        MAX_FRAME_BYTES,
    };

    use crate::audio_queue::MockAudioBackend;
    use crate::clock::ManualClock;
    use crate::raster::SceneRasterTarget;
    use crate::runtime_bridge::MuxRuntime;
    use crate::shell::{
        BoringShell, HelperApprovalAction, HelperApprovalDecision, HelperApprovalMethod,
        HelperPendingApproval,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    enum FakeFdPayload {
        Mock(u64),
        Os(OwnedFd),
    }

    pub(crate) struct FakeStreamFdItem {
        expected_kind: StreamFdKind,
        n: usize,
        tag: [u8; 4],
        payload: FakeFdPayload,
    }

    /// Pure in-memory [`MuxControlTransport`] adapter with zero OS sockets, tracking every sent
    /// envelope and every received/attached/dropped mock descriptor for leak-free assertions.
    pub(crate) struct FakeControlTransport {
        pub(crate) sent_frames: Vec<Envelope>,
        pub(crate) inbound_frames: VecDeque<Envelope>,
        stream_fds: VecDeque<FakeStreamFdItem>,
        fail_next_send: Option<CtlError>,
        pub(crate) hangup: bool,
        attached_fd_ids: Arc<Mutex<Vec<u64>>>,
        dropped_fd_ids: Arc<Mutex<Vec<u64>>>,
    }

    impl FakeControlTransport {
        pub(crate) fn new() -> Self {
            Self {
                sent_frames: Vec::new(),
                inbound_frames: VecDeque::new(),
                stream_fds: VecDeque::new(),
                fail_next_send: None,
                hangup: false,
                attached_fd_ids: Arc::new(Mutex::new(Vec::new())),
                dropped_fd_ids: Arc::new(Mutex::new(Vec::new())),
            }
        }

        pub(crate) fn push_inbound(&mut self, env: Envelope) {
            self.inbound_frames.push_back(env);
        }

        pub(crate) fn push_stream_fd(&mut self, expected_kind: StreamFdKind, tag: u32, id: u64) {
            self.push_stream_fd_raw(expected_kind, 4, tag.to_be_bytes(), id);
        }

        pub(crate) fn push_stream_fd_raw(
            &mut self,
            expected_kind: StreamFdKind,
            n: usize,
            tag: [u8; 4],
            id: u64,
        ) {
            self.stream_fds.push_back(FakeStreamFdItem {
                expected_kind,
                n,
                tag,
                payload: FakeFdPayload::Mock(id),
            });
        }

        pub(crate) fn push_os_stream_fd(
            &mut self,
            expected_kind: StreamFdKind,
            tag: u32,
            fd: OwnedFd,
        ) {
            self.stream_fds.push_back(FakeStreamFdItem {
                expected_kind,
                n: 4,
                tag: tag.to_be_bytes(),
                payload: FakeFdPayload::Os(fd),
            });
        }

        pub(crate) fn fail_next_send(&mut self, err: CtlError) {
            self.fail_next_send = Some(err);
        }

        pub(crate) fn take_sent(&mut self) -> Vec<Envelope> {
            std::mem::take(&mut self.sent_frames)
        }

        pub(crate) fn attached_fd_ids(&self) -> Vec<u64> {
            self.attached_fd_ids
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default()
        }

        pub(crate) fn dropped_fd_ids(&self) -> Vec<u64> {
            self.dropped_fd_ids
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default()
        }

        pub(crate) fn remaining_queued_fds(&self) -> usize {
            self.stream_fds.len()
        }
    }

    impl MuxControlTransport for FakeControlTransport {
        fn send_frame(&mut self, env: &Envelope) -> Result<(), CtlError> {
            if let Some(err) = self.fail_next_send.take() {
                return Err(err);
            }
            self.sent_frames.push(env.clone());
            Ok(())
        }

        fn recv_frame(&mut self) -> Result<Envelope, CtlError> {
            self.inbound_frames.pop_front().ok_or_else(|| {
                CtlError::io(
                    "fake_recv_frame",
                    io::Error::new(io::ErrorKind::UnexpectedEof, "fake transport eof"),
                )
            })
        }

        fn wait_readable(&self, _timeout: Duration) -> Result<TransportReadiness, CtlError> {
            if !self.inbound_frames.is_empty() {
                Ok(TransportReadiness {
                    readable: true,
                    hangup: false,
                })
            } else {
                Ok(TransportReadiness {
                    readable: false,
                    hangup: self.hangup,
                })
            }
        }

        fn recv_stream_fd(
            &mut self,
            kind: StreamFdKind,
        ) -> Result<(usize, [u8; 4], ReceivedStreamFd), CtlError> {
            let item = self.stream_fds.pop_front().ok_or_else(|| {
                CtlError::io(
                    "fake_recv_stream_fd",
                    io::Error::new(io::ErrorKind::UnexpectedEof, "no queued fake fd"),
                )
            })?;
            if item.expected_kind != kind {
                return Err(CtlError::InvalidFrame(format!(
                    "fake fd kind mismatch: expected {:?}, got {:?}",
                    item.expected_kind, kind
                )));
            }
            let fd = match item.payload {
                FakeFdPayload::Mock(id) => ReceivedStreamFd::Mock(MockFdHandle::new(
                    id,
                    Arc::clone(&self.attached_fd_ids),
                    Arc::clone(&self.dropped_fd_ids),
                )),
                FakeFdPayload::Os(os_fd) => ReceivedStreamFd::Os(os_fd),
            };
            Ok((item.n, item.tag, fd))
        }
    }

    fn select_print_tile(
        rt: &Arc<Mutex<MuxController<SceneRasterTarget, ManualClock, MockAudioBackend>>>,
        device_id: &str,
    ) -> TestResult {
        let mut ctrl = rt.lock().map_err(|_| "lock")?;
        let guard = ctrl.runtime_mut();
        let pv_payload = json!({
            "device_id": device_id,
            "device_name": format!("Printer {device_id}"),
            "state": "printing",
            "stage": "Printing",
            "progress_pct": 50
        });
        let pv = crate::print_view::PrintViewState::from_state_payload(
            pv_payload.as_object().ok_or("pv obj")?,
        )
        .ok_or("valid pv")?;
        guard.shell_mut().surfaces_mut().insert_print_view(pv);
        let tile_id = format!("print:{device_id}");
        guard.shell_mut().left_rail_mut().upsert_surface_tile(
            crate::surface_registry::print_tile_from_rail_args(
                &tile_id,
                &format!("Printer {device_id}"),
                "printing",
            ),
        );
        assert!(guard.shell_mut().select_session(&tile_id));
        Ok(())
    }

    fn prime_helper_buddy_ask(
        rt: &Arc<Mutex<MuxController<SceneRasterTarget, ManualClock, MockAudioBackend>>>,
        open_modal: bool,
    ) -> TestResult<u64> {
        let mut ctrl = rt.lock().map_err(|_| "lock")?;
        let guard = ctrl.runtime_mut();
        let clock = guard.clock_arc();
        let mut events = Vec::new();
        if open_modal {
            events.push(InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 2,
            });
        }
        events.push(InjectEvent::Text {
            text: "status check".into(),
        });
        events.push(InjectEvent::KeyTap {
            key: "enter".into(),
            modifiers: Vec::new(),
            count: 1,
        });
        let submit = InjectBatchParams {
            events,
            ..InjectBatchParams::default()
        };
        let _ = guard.shell_mut().inject_batch(&submit, clock.as_ref())?;
        let _ = guard.lock_outbox().buddy_actions.drain(..);
        let req_id = guard
            .shell()
            .helper_thinking_request_id()
            .ok_or("expected helper thinking request_id after submitting prompt")?;
        Ok(req_id)
    }

    fn live_controller(
        clock: ManualClock,
    ) -> TestResult<Arc<Mutex<MuxController<SceneRasterTarget, ManualClock, MockAudioBackend>>>>
    {
        Ok(Arc::new(Mutex::new(MuxController::new(
            MuxRuntime::new_live_with_probe(
                clock,
                SceneRasterTarget::new()?,
                MockAudioBackend::new(),
                Some(PathBuf::from("/sim/ws")),
                Arc::new(crate::host_probe::FakeHostProbe::new()),
            )?,
        ))))
    }

    fn in_memory_session() -> MuxControlSession<FakeControlTransport> {
        let (mut session, _rx) = MuxControlSession::new_for_test(
            FakeControlTransport::new(),
            PathBuf::from("/sim/owod.sock"),
        );
        session.clock_now_ms = 1_000;
        session
    }

    fn make_entry(kind: PendingMuxReq, sent_at_ms: u64) -> InflightEntry {
        InflightEntry {
            kind,
            method: "service.call".into(),
            dst: "ptyd".into(),
            sent_at_ms,
            req_bytes: 32,
        }
    }

    fn decode_last_req(
        session: &mut MuxControlSession<FakeControlTransport>,
    ) -> TestResult<(u64, String, Map<String, Value>)> {
        let sent = session.transport.take_sent();
        let last = sent.into_iter().last().ok_or("no sent frame")?;
        match last {
            Envelope::Req { id, method, params } => Ok((id, method, params)),
            other => Err(format!("expected Req envelope, got {other:?}").into()),
        }
    }

    fn decode_last_notify(
        session: &mut MuxControlSession<FakeControlTransport>,
    ) -> TestResult<(String, Map<String, Value>)> {
        let sent = session.transport.take_sent();
        let last = sent.into_iter().last().ok_or("no sent notify")?;
        match last {
            Envelope::Notify { method, params, .. } => Ok((method, params)),
            other => Err(format!("expected Notify envelope, got {other:?}").into()),
        }
    }

    fn assert_ptyd_req(
        session: &mut MuxControlSession<FakeControlTransport>,
        expected_action: &str,
    ) -> TestResult<(u64, Map<String, Value>)> {
        let (id, method, params) = decode_last_req(session)?;
        assert_eq!(method, "service.call");
        assert_eq!(params.get("service_id"), Some(&json!("ptyd")));
        assert_eq!(params.get("action"), Some(&json!(expected_action)));
        let args = params
            .get("arguments")
            .and_then(Value::as_object)
            .cloned()
            .ok_or("missing service.call arguments")?;
        Ok((id, args))
    }

    static SHM_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct ShmTestDir(PathBuf);

    impl ShmTestDir {
        fn new(prefix: &str) -> TestResult<Self> {
            use std::os::unix::fs::PermissionsExt as _;
            let seq = SHM_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
            std::fs::create_dir(&dir)?;
            let guard = Self(dir);
            std::fs::set_permissions(&guard.0, std::fs::Permissions::from_mode(0o700))?;
            Ok(guard)
        }
    }

    impl Drop for ShmTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // -----------------------------------------------------------------------
    // (a) Owned InflightTracker: zero wedged flags on ResOk, ResErr, send fail,
    //     timeout sweep, ptyd offline, and disconnect
    // -----------------------------------------------------------------------

    #[test]
    fn inflight_tracker_releases_every_slot_on_ok_err_send_fail_timeout_and_disconnect()
    -> TestResult {
        let rt = live_controller(ManualClock::new(1_000))?;
        let mut session = in_memory_session();
        let mut cursor = SyncCursor::new();

        // 1. Failed transport write NEVER inserts or wedges a single-flight slot.
        session.transport.fail_next_send(CtlError::io(
            "fail_write",
            io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"),
        ));
        let send_err = session.send_req("service.health", Map::new(), PendingMuxReq::ServiceHealth);
        assert!(send_err.is_err());
        assert!(!session.inflight.is_in_flight(InflightSlotKey::ServiceHealth));
        assert!(session.inflight.is_empty());

        // 2. Every single-flight InflightSlotKey releases cleanly on ResOk and ResErr.
        let all_slot_kinds: Vec<(InflightSlotKey, fn() -> PendingMuxReq)> = vec![
            (InflightSlotKey::LogSubscription, || PendingMuxReq::LogSubscribe),
            (InflightSlotKey::BuddyShmOpen, || PendingMuxReq::StreamOpenBuddyShm),
            (InflightSlotKey::PrintShmOpen, || PendingMuxReq::StreamOpenPrintShm {
                device_id: "h2c".into(),
            }),
            (InflightSlotKey::ServiceHealth, || PendingMuxReq::ServiceHealth),
            (InflightSlotKey::WorkspacePoll, || PendingMuxReq::Workspace {
                sid: "s1".into(),
                cwd: "/sim/ws".into(),
                is_refresh: false,
                is_explicit: false,
            }),
            (InflightSlotKey::ArtifactList, || PendingMuxReq::ArtifactList {
                session: "s1".into(),
                pty: "p1".into(),
                cwd: "/sim/ws".into(),
            }),
            (InflightSlotKey::AuthList, || PendingMuxReq::AuthList),
            (InflightSlotKey::SpeakDictationList, || {
                PendingMuxReq::SpeakDictationList
            }),
            (InflightSlotKey::PtySessionList, || PendingMuxReq::PtySessionList {
                requested_active: "s1".into(),
            }),
            (InflightSlotKey::PtyFolderList, || PendingMuxReq::PtyFolderList),
            (InflightSlotKey::PtyBoxStatus, || PendingMuxReq::PtyBoxStatus),
            (InflightSlotKey::PtyPresetSync, || PendingMuxReq::PtyPresetSync {
                is_edit: true,
            }),
            (InflightSlotKey::PtyAgentSync, || PendingMuxReq::PtyAgentSync),
            (InflightSlotKey::BuddyServiceStart, || PendingMuxReq::ServiceStart {
                service_id: "buddy".into(),
            }),
            (InflightSlotKey::CmdRAudit, || PendingMuxReq::AuthPermAuditForCmdR {
                sid: "s1".into(),
                cwd: "/sim/ws".into(),
            }),
        ];

        for (key, make_kind) in &all_slot_kinds {
            // ResErr release
            let id = session.send_req("service.call", Map::new(), make_kind())?;
            assert!(
                session.inflight.is_in_flight(*key),
                "slot {key:?} must be active while in flight"
            );
            let _ = session.handle_inbound_envelope(
                &rt,
                &mut cursor,
                Envelope::ResErr {
                    id,
                    error: ErrorObject::new(ErrorCode::Unavailable, "test err"),
                },
            )?;
            assert!(
                !session.inflight.is_in_flight(*key),
                "slot {key:?} must release automatically on ResErr"
            );

            // Timeout sweep release
            let id2 = session.send_req("service.call", Map::new(), make_kind())?;
            assert!(session.inflight.is_in_flight(*key));
            let now = session.clock_now_ms + PENDING_RPC_TIMEOUT_MS;
            let (_sweep, _preset, count, _kinds) =
                session.sweep_expired_pending(now, PENDING_RPC_TIMEOUT_MS);
            assert!(count >= 1);
            assert!(
                !session.inflight.is_in_flight(*key) && !session.inflight.contains_id(id2),
                "slot {key:?} must release automatically on timeout sweep"
            );
        }

        // 3. ResOk release across ALL 15 single-flight InflightSlotKey variants (including
        //    BuddyShmOpen and PrintShmOpen with queued mock FDs on a selected print tile).
        select_print_tile(&rt, "h2c")?;
        session.print_online = true;
        let mut mock_fd_seq = 100_u64;
        for (key, make_kind) in &all_slot_kinds {
            let id = session.send_req("service.call", Map::new(), make_kind())?;
            assert!(
                session.inflight.is_in_flight(*key),
                "slot {key:?} must be active before ResOk"
            );
            let result = match key {
                InflightSlotKey::BuddyShmOpen | InflightSlotKey::PrintShmOpen => {
                    mock_fd_seq += 1;
                    let sid = u32::try_from(mock_fd_seq).unwrap_or(101);
                    session.transport.push_stream_fd(StreamFdKind::Shm, sid, mock_fd_seq);
                    json!({"stream_id": sid, "transport": "shm", "fd_kind": "shm"})
                        .as_object()
                        .cloned()
                        .ok_or("shm obj")?
                }
                _ => Map::new(),
            };
            let _ = session.handle_inbound_envelope(&rt, &mut cursor, Envelope::ResOk { id, result })?;
            assert!(
                !session.inflight.is_in_flight(*key),
                "slot {key:?} must release automatically on ResOk"
            );
        }
        let _ = session.transport.take_sent();

        // 4. PtySessionSetCwd: expiring older request for same session NEVER clobbers newer cwd.
        session.clock_now_ms = 1_000;
        let _old_s1 = session.request_pty_session_set_cwd("s1", "p1", "/tmp/old")?;
        let _old_s2 = session.request_pty_session_set_cwd("s2", "p2", "/tmp/stale")?;
        session.clock_now_ms = 19_000;
        let _new_s2 = session.request_pty_session_set_cwd("s2", "p2", "/tmp/newer")?;
        let cwds_before = session.inflight.in_flight_set_cwds();
        assert_eq!(cwds_before.get("s1").map(String::as_str), Some("/tmp/old"));
        assert_eq!(cwds_before.get("s2").map(String::as_str), Some("/tmp/newer"));
        let _ = session.sweep_expired_pending(21_000, PENDING_RPC_TIMEOUT_MS);
        let cwds_after = session.inflight.in_flight_set_cwds();
        assert!(!cwds_after.contains_key("s1"));
        assert_eq!(
            cwds_after.get("s2").map(String::as_str),
            Some("/tmp/newer"),
            "newer set_cwd entry must survive older stale sweep"
        );

        // 5. Disconnect releases EVERY remaining slot in one place and fails primed + deferred BuddyAsk in rt.
        let active_ask_id = prime_helper_buddy_ask(&rt, true)?;
        assert!(rt.lock().map_err(|_| "lock")?.runtime().shell().is_helper_thinking());
        session.clock_now_ms = 21_000;
        let _ = session.send_req("log.subscribe", Map::new(), PendingMuxReq::LogSubscribe)?;
        let _ = session.send_req("stream.open", Map::new(), PendingMuxReq::StreamOpenBuddyShm)?;
        let _ = session.send_req(
            "service.call",
            Map::new(),
            PendingMuxReq::BuddyAsk {
                request_id: active_ask_id,
            },
        )?;
        assert!(session.inflight.is_in_flight(InflightSlotKey::LogSubscription));
        assert!(session.inflight.is_in_flight(InflightSlotKey::BuddyShmOpen));
        assert!(!session.inflight.is_empty());

        session.on_disconnect(&rt, "disconnected");
        assert!(session.inflight.is_empty());
        assert!(!session.inflight.is_in_flight(InflightSlotKey::LogSubscription));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::BuddyShmOpen));
        assert!(!session.inflight.is_pty_bootstrap_in_flight());
        assert!(!session.inflight.is_preset_edit_in_flight());
        assert!(
            !rt.lock().map_err(|_| "lock")?.runtime().shell().is_helper_thinking(),
            "on_disconnect must fail active in-flight BuddyAsk in MuxRuntime"
        );

        // Also verify deferred_buddy_asks fails primed BuddyAsk on disconnect.
        let deferred_ask_id = prime_helper_buddy_ask(&rt, false)?;
        session.deferred_buddy_asks.push((
            BuddyShellAction::Ask {
                request_id: deferred_ask_id,
                prompt: "deferred".into(),
                workspace_context: json!({}),
            },
            26_000,
        ));
        session.on_disconnect(&rt, "disconnected");
        assert!(session.deferred_buddy_asks.is_empty());
        assert!(
            !rt.lock().map_err(|_| "lock")?.runtime().shell().is_helper_thinking(),
            "on_disconnect must fail deferred BuddyAsk in MuxRuntime"
        );
        Ok(())
    }

    #[test]
    fn manual_clock_sweeps_all_pending_variants_without_sleep() -> TestResult {
        use std::time::Instant;

        let clock = ManualClock::new(1_000);
        let mut session = in_memory_session();
        let sent_at = clock.now_ms();
        let variants = [
            PendingMuxReq::LogSubscribe,
            PendingMuxReq::AuthPermList,
            PendingMuxReq::UpdaterCheck,
            PendingMuxReq::SpeakAction { action: "speak" },
            PendingMuxReq::RequestPermission {
                service_id: "mux".into(),
                permission: "microphone".into(),
            },
            PendingMuxReq::AuthPermReport,
            PendingMuxReq::AuthPermAudit,
            PendingMuxReq::StateWatchResync,
            PendingMuxReq::ConfigSchema,
            PendingMuxReq::ComponentList,
            PendingMuxReq::AuthList,
            PendingMuxReq::SpeakDictationList,
            PendingMuxReq::ServiceHealth,
            PendingMuxReq::StreamOpenBuddyShm,
            PendingMuxReq::StreamOpenPrintShm {
                device_id: "x1c-01".into(),
            },
            PendingMuxReq::Workspace {
                sid: "s1".into(),
                cwd: "/sim/ws".into(),
                is_refresh: false,
                is_explicit: false,
            },
            PendingMuxReq::ArtifactList {
                session: "s1".into(),
                pty: "p1".into(),
                cwd: "/sim/ws".into(),
            },
            PendingMuxReq::PtySessionList {
                requested_active: "s1".into(),
            },
            PendingMuxReq::PtyFolderList,
            PendingMuxReq::PtyBoxStatus,
            PendingMuxReq::BuddyAsk { request_id: 9001 },
            PendingMuxReq::PtyPresetSync { is_edit: true },
            PendingMuxReq::PtyAgentSync,
            PendingMuxReq::ServiceStart {
                service_id: "buddy".into(),
            },
        ];
        for (idx, kind) in variants.into_iter().enumerate() {
            session
                .inflight
                .insert(idx as u64 + 1, make_entry(kind, sent_at));
        }
        // Keep one fresh non-buddy ServiceStart alive to verify selective expiry.
        session.inflight.insert(
            999,
            make_entry(
                PendingMuxReq::ServiceStart {
                    service_id: "ptyd".into(),
                },
                sent_at + 12_000,
            ),
        );
        assert!(session.inflight.is_in_flight(InflightSlotKey::AuthList));
        assert!(session.inflight.is_in_flight(InflightSlotKey::BuddyServiceStart));
        assert!(session.inflight.is_preset_edit_in_flight());

        let wall_start = Instant::now();
        clock.advance_ms(PENDING_RPC_TIMEOUT_MS);
        let now = clock.now_ms();
        let (sweep, preset_sync, timeout_count, timed_out_kinds) =
            session.sweep_expired_pending(now, PENDING_RPC_TIMEOUT_MS);
        let elapsed = wall_start.elapsed();
        assert!(
            elapsed.as_millis() < 50,
            "ManualClock timeout sweep must finish in <50ms wall time, got {elapsed:?}"
        );
        assert_eq!(timeout_count, 24);
        assert_eq!(session.inflight.len(), 1);
        assert!(session.inflight.contains_id(999));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::LogSubscription));
        assert_eq!(session.backoffs.log_sub_retry_after, Some(now + 2_000));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::AuthList));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::SpeakDictationList));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::ServiceHealth));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::BuddyShmOpen));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::PrintShmOpen));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::ArtifactList));
        assert_eq!(
            session.backoffs.artifact_list_retry_after,
            Some(now + 2_000)
        );
        assert!(!session.inflight.is_in_flight(InflightSlotKey::PtySessionList));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::PtyFolderList));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::PtyBoxStatus));
        assert!(!session.inflight.is_pty_bootstrap_in_flight());
        assert_eq!(session.backoffs.pty_retry_after, Some(now + 2_000));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::PtyAgentSync));
        assert_eq!(session.backoffs.agent_sync_retry_after, Some(now + 5_000));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::BuddyServiceStart));
        assert!(!session.inflight.is_preset_edit_in_flight());
        assert_eq!(preset_sync, Some(true));
        assert_eq!(sweep.buddy_asks, vec![9001]);
        assert!(sweep.shm_timeout_err.is_some());
        let first_shm_retry = session
            .backoffs
            .shm_retry_after
            .ok_or("missing first shm_retry_after")?;
        assert!(first_shm_retry > now);
        assert_eq!(session.backoffs.shm.attempt(), 1);
        assert_eq!(
            sweep.print_shm_timeout.as_ref().map(|(d, _)| d.as_str()),
            Some("x1c-01")
        );
        assert_eq!(sweep.workspace_timeouts, vec![("/sim/ws".to_owned(), false)]);
        assert!(timed_out_kinds.contains(&"AuthPermList"));
        assert!(timed_out_kinds.contains(&"UpdaterCheck"));
        assert!(timed_out_kinds.contains(&"SpeakAction"));
        assert!(timed_out_kinds.contains(&"RequestPermission"));

        // Second consecutive SHM timeout advances attempt to 2 and pushes retry_after > now2.
        let now2 = now + 30_000;
        session.inflight.insert(
            37,
            make_entry(PendingMuxReq::StreamOpenBuddyShm, sent_at + 30_000),
        );
        let (sweep2, _, _, _) = session.sweep_expired_pending(now2, PENDING_RPC_TIMEOUT_MS);
        assert!(sweep2.shm_timeout_err.is_some());
        assert_eq!(session.backoffs.shm.attempt(), 2);
        assert!(
            session
                .backoffs
                .shm_retry_after
                .is_some_and(|t| t > now2)
        );

        // Sweep each PTY bootstrap & contextual variant individually so none can mask another.
        let pty_variants = [
            PendingMuxReq::PtySessionCreate {
                ui_session_id: "u1".into(),
                is_auto_bootstrap: false,
                retry_args: None,
            },
            PendingMuxReq::PtyStreamOpen {
                ui_session_id: "u1".into(),
                pty_session_id: "p1".into(),
                framed: true,
                is_contextual: false,
            },
            PendingMuxReq::PtyReconnect {
                ui_session_id: "u1".into(),
                pty_session_id: None,
                host_id: "box-1".into(),
            },
            PendingMuxReq::PtyContextualCreate {
                context_key: "print:h2c".into(),
            },
        ];
        for (idx, kind) in pty_variants.into_iter().enumerate() {
            let is_ctx = matches!(kind, PendingMuxReq::PtyContextualCreate { .. });
            session
                .inflight
                .insert(41 + (idx as u64) * 2, make_entry(kind, sent_at));
            session.backoffs.pty_retry_after = None;
            let (s, _, _, _) = session.sweep_expired_pending(now2, PENDING_RPC_TIMEOUT_MS);
            assert!(!session.inflight.is_pty_bootstrap_in_flight());
            assert_eq!(session.backoffs.pty_retry_after, Some(now2 + 2_000));
            if is_ctx {
                assert_eq!(s.contextual_ensure_timeouts.len(), 1);
                assert_eq!(s.contextual_ensure_timeouts[0].0, "print:h2c");
                assert_eq!(s.contextual_ensure_timeouts[0].1, now2 + 5_000);
            }
        }

        // Verify LogUnsubscribe, PtyPresetSync { is_edit: false }, and non-buddy ServiceStart not
        // clearing an active fresh BuddyServiceStart.
        session
            .inflight
            .insert(51, make_entry(PendingMuxReq::LogUnsubscribe, sent_at));
        session.inflight.insert(
            53,
            make_entry(PendingMuxReq::PtyPresetSync { is_edit: false }, sent_at),
        );
        session.inflight.insert(
            55,
            make_entry(
                PendingMuxReq::ServiceStart {
                    service_id: "ptyd".into(),
                },
                sent_at,
            ),
        );
        session.inflight.insert(
            57,
            make_entry(
                PendingMuxReq::ServiceStart {
                    service_id: "buddy".into(),
                },
                now2 - 1_000,
            ),
        );
        session.backoffs.log_sub_retry_after = None;
        let (_s3, preset_sync_list, _, _) =
            session.sweep_expired_pending(now2, PENDING_RPC_TIMEOUT_MS);
        assert!(!session.inflight.is_in_flight(InflightSlotKey::LogSubscription));
        assert_eq!(session.backoffs.log_sub_retry_after, Some(now2 + 2_000));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::PtyPresetSync));
        assert_eq!(preset_sync_list, Some(false));
        assert!(
            session.inflight.is_in_flight(InflightSlotKey::BuddyServiceStart),
            "non-buddy ServiceStart timeout must NEVER release fresh BuddyServiceStart slot"
        );
        Ok(())
    }

    // -----------------------------------------------------------------------
    // (b) Pure in-memory SCM_RIGHTS handoff, mismatch, late drain & tile switch
    // -----------------------------------------------------------------------

    #[test]
    fn in_memory_scm_rights_handoff_mismatch_zero_id_late_and_tile_switch_leak_zero_fds()
    -> TestResult {
        let rt = live_controller(ManualClock::new(20_000))?;
        let mut session = in_memory_session();
        session.print_online = true;
        let mut cursor = SyncCursor::new();

        // 1. Buddy SHM happy attach (mock FD #1).
        let buddy_ok_id = session.request_shm_stream(ShmStreamSpec {
            service_id: "buddy",
            purpose: "slot_canvas",
            max_bytes: DEFAULT_SHM_REQUEST_BYTES,
            extra: Map::new(),
            kind: PendingMuxReq::StreamOpenBuddyShm,
        })?;
        assert!(session.inflight.is_in_flight(InflightSlotKey::BuddyShmOpen));
        session.transport.push_stream_fd(StreamFdKind::Shm, 12, 1);
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: buddy_ok_id,
                result: json!({"stream_id": 12, "transport": "shm", "fd_kind": "shm"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert!(!session.inflight.is_in_flight(InflightSlotKey::BuddyShmOpen));
        assert_eq!(session.shm_stream_id, Some(12));
        assert_eq!(session.transport.attached_fd_ids(), vec![1]);
        assert_eq!(session.transport.dropped_fd_ids(), vec![1]);
        let _ = session.transport.take_sent();

        // 2. Buddy SHM tag mismatch (mock FD #2) -> drained + dropped, NOT attached, stream.close(14).
        let buddy_bad_id = session.request_shm_stream(ShmStreamSpec {
            service_id: "buddy",
            purpose: "slot_canvas",
            max_bytes: DEFAULT_SHM_REQUEST_BYTES,
            extra: Map::new(),
            kind: PendingMuxReq::StreamOpenBuddyShm,
        })?;
        session.transport.push_stream_fd(StreamFdKind::Shm, 99, 2);
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: buddy_bad_id,
                result: json!({"stream_id": 14, "transport": "shm", "fd_kind": "shm"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert!(!session.inflight.is_in_flight(InflightSlotKey::BuddyShmOpen));
        assert!(!session.transport.attached_fd_ids().contains(&2));
        assert!(session.transport.dropped_fd_ids().contains(&2));
        assert!(session.transport.take_sent().iter().any(|e| matches!(
            e,
            Envelope::Notify { method, params, .. }
                if method == METHOD_STREAM_CLOSE
                    && params.get("stream_id") == Some(&json!(14))
                    && params.get("reason") == Some(&json!("shm_attach_failed"))
        )));

        // 3. Print SHM unexpected transport == "fd" (mock FD #3) -> drained + dropped + stream.close(15).
        let print_wrong_id = session.send_req(
            "stream.open",
            Map::new(),
            PendingMuxReq::StreamOpenPrintShm {
                device_id: "dev-a".into(),
            },
        )?;
        session.transport.push_stream_fd(StreamFdKind::Socket, 15, 3);
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: print_wrong_id,
                result: json!({"stream_id": 15, "transport": "fd", "fd_kind": "socket"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert!(!session.inflight.is_in_flight(InflightSlotKey::PrintShmOpen));
        assert!(!session.transport.attached_fd_ids().contains(&3));
        assert!(session.transport.dropped_fd_ids().contains(&3));
        assert!(session.transport.take_sent().iter().any(|e| matches!(
            e,
            Envelope::Notify { method, params, .. }
                if method == METHOD_STREAM_CLOSE
                    && params.get("stream_id") == Some(&json!(15))
                    && params.get("reason") == Some(&json!("print_shm_attach_failed"))
        )));

        // 4. Print SHM: select `print:dev-a` -> happy attach (FD #4), then switch away to
        //    `print:dev-b` -> stale reply for `dev-a` rejected with `print_tile_changed` (FD #9).
        select_print_tile(&rt, "dev-a")?;
        let print_ok_id = session.send_req(
            "stream.open",
            Map::new(),
            PendingMuxReq::StreamOpenPrintShm {
                device_id: "dev-a".into(),
            },
        )?;
        session.transport.push_stream_fd(StreamFdKind::Shm, 16, 4);
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: print_ok_id,
                result: json!({"stream_id": 16, "transport": "shm", "fd_kind": "shm"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert!(session.transport.attached_fd_ids().contains(&4));
        assert!(
            !session.transport.take_sent().iter().any(|e| matches!(
                e,
                Envelope::Notify { method, .. } if method == METHOD_STREAM_CLOSE
            )),
            "happy print SHM attach on selected print:dev-a must not emit stream.close"
        );

        select_print_tile(&rt, "dev-b")?;
        let print_switch_id = session.send_req(
            "stream.open",
            Map::new(),
            PendingMuxReq::StreamOpenPrintShm {
                device_id: "dev-a".into(),
            },
        )?;
        session.transport.push_stream_fd(StreamFdKind::Shm, 17, 9);
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: print_switch_id,
                result: json!({"stream_id": 17, "transport": "shm", "fd_kind": "shm"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert!(!session.transport.attached_fd_ids().contains(&9));
        assert!(session.transport.dropped_fd_ids().contains(&9));
        assert!(session.transport.take_sent().iter().any(|e| matches!(
            e,
            Envelope::Notify { method, params, .. }
                if method == METHOD_STREAM_CLOSE
                    && params.get("stream_id") == Some(&json!(17))
                    && params.get("reason") == Some(&json!("print_tile_changed"))
        )));

        // 4b. Short tag read (n != 4) on SHM -> dropped + stream.close(shm_attach_failed).
        let short_shm_id = session.send_req(
            "stream.open",
            Map::new(),
            PendingMuxReq::StreamOpenBuddyShm,
        )?;
        session
            .transport
            .push_stream_fd_raw(StreamFdKind::Shm, 2, 18_u32.to_be_bytes(), 10);
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: short_shm_id,
                result: json!({"stream_id": 18, "transport": "shm", "fd_kind": "shm"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert!(!session.transport.attached_fd_ids().contains(&10));
        assert!(session.transport.dropped_fd_ids().contains(&10));
        assert!(session.transport.take_sent().iter().any(|e| matches!(
            e,
            Envelope::Notify { method, params, .. }
                if method == METHOD_STREAM_CLOSE
                    && params.get("stream_id") == Some(&json!(18))
                    && params.get("reason") == Some(&json!("shm_attach_failed"))
        )));

        // 5. PTY stream.open: unexpected shm (FD #5), contradictory fd_kind=="shm" (FD #11),
        //    short tag n!=4 (FD #12), stream_id==0 (FD #6), stale closed session (FD #13),
        //    and happy attach on an active live session (FD #7).
        let live_sid = rt
            .lock()
            .map_err(|_| "lock")?
            .runtime()
            .shell()
            .left_rail()
            .sessions()
            .first()
            .map(|s| s.id.clone())
            .ok_or("expected initial live session")?;
        let pty_wrong_id = session.request_pty_stream_open(&live_sid, &live_sid, false)?;
        session.transport.push_stream_fd(StreamFdKind::Shm, 21, 5);
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: pty_wrong_id,
                result: json!({"stream_id": 21, "transport": "shm"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert!(!session.transport.attached_fd_ids().contains(&5));
        assert!(session.transport.dropped_fd_ids().contains(&5));
        assert!(session.transport.take_sent().iter().any(|e| matches!(
            e,
            Envelope::Notify { method, params, .. }
                if method == METHOD_STREAM_CLOSE
                    && params.get("stream_id") == Some(&json!(21))
                    && params.get("reason") == Some(&json!("pty_attach_failed"))
        )));

        let pty_bad_kind_id = session.request_pty_stream_open(&live_sid, &live_sid, false)?;
        session.transport.push_stream_fd(StreamFdKind::Socket, 23, 11);
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: pty_bad_kind_id,
                result: json!({"stream_id": 23, "transport": "fd", "fd_kind": "shm"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert!(!session.transport.attached_fd_ids().contains(&11));
        assert!(session.transport.dropped_fd_ids().contains(&11));
        assert!(session.transport.take_sent().iter().any(|e| matches!(
            e,
            Envelope::Notify { method, params, .. }
                if method == METHOD_STREAM_CLOSE
                    && params.get("stream_id") == Some(&json!(23))
                    && params.get("reason") == Some(&json!("pty_attach_failed"))
        )));

        let pty_short_tag_id = session.request_pty_stream_open(&live_sid, &live_sid, false)?;
        session
            .transport
            .push_stream_fd_raw(StreamFdKind::Socket, 3, 24_u32.to_be_bytes(), 12);
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: pty_short_tag_id,
                result: json!({"stream_id": 24, "transport": "fd", "fd_kind": "socket"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert!(!session.transport.attached_fd_ids().contains(&12));
        assert!(session.transport.dropped_fd_ids().contains(&12));
        assert!(session.transport.take_sent().iter().any(|e| matches!(
            e,
            Envelope::Notify { method, params, .. }
                if method == METHOD_STREAM_CLOSE
                    && params.get("stream_id") == Some(&json!(24))
                    && params.get("reason") == Some(&json!("pty_attach_failed"))
        )));

        let pty_zero_id = session.request_pty_stream_open(&live_sid, &live_sid, false)?;
        session.transport.push_stream_fd(StreamFdKind::Socket, 0, 6);
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: pty_zero_id,
                result: json!({"stream_id": 0, "transport": "fd"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert!(!session.transport.attached_fd_ids().contains(&6));
        assert!(session.transport.dropped_fd_ids().contains(&6));
        assert!(
            !session.transport.take_sent().iter().any(|e| matches!(
                e,
                Envelope::Notify { method, .. } if method == METHOD_STREAM_CLOSE
            )),
            "stream_id == 0 must never emit stream.close(0)"
        );

        // Stale UI session closed while stream.open was in flight -> dropped + stream.close(pty_attach_failed).
        let pty_stale_id =
            session.request_pty_stream_open("closed-session-id", "closed-session-id", false)?;
        session.transport.push_stream_fd(StreamFdKind::Socket, 25, 13);
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: pty_stale_id,
                result: json!({"stream_id": 25, "transport": "fd", "fd_kind": "socket"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert!(!session.transport.attached_fd_ids().contains(&13));
        assert!(session.transport.dropped_fd_ids().contains(&13));
        assert!(session.transport.take_sent().iter().any(|e| matches!(
            e,
            Envelope::Notify { method, params, .. }
                if method == METHOD_STREAM_CLOSE
                    && params.get("stream_id") == Some(&json!(25))
                    && params.get("reason") == Some(&json!("pty_attach_failed"))
        )));

        let pty_ok_id = session.request_pty_stream_open(&live_sid, &live_sid, false)?;
        session.transport.push_stream_fd(StreamFdKind::Socket, 22, 7);
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: pty_ok_id,
                result: json!({"stream_id": 22, "transport": "fd"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert_eq!(session.pty_stream_ids.get(&live_sid), Some(&22));
        assert!(session.transport.attached_fd_ids().contains(&7));
        assert!(session.transport.dropped_fd_ids().contains(&7));
        let _ = session.transport.take_sent();

        // 6. Late reply after timeout sweep drains FD #8 and emits stream.close(late_timeout).
        session.transport.push_stream_fd(StreamFdKind::Socket, 88, 8);
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: 999_999,
                result: json!({"stream_id": 88, "transport": "fd"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert!(!session.transport.attached_fd_ids().contains(&8));
        assert!(session.transport.dropped_fd_ids().contains(&8));
        assert_eq!(session.transport.remaining_queued_fds(), 0);
        assert!(session.transport.take_sent().iter().any(|e| matches!(
            e,
            Envelope::Notify { method, params, .. }
                if method == METHOD_STREAM_CLOSE
                    && params.get("stream_id") == Some(&json!(88))
                    && params.get("reason") == Some(&json!("late_timeout"))
        )));
        Ok(())
    }

    // -----------------------------------------------------------------------
    // (c) Lost-reply contract: no blind retries on timed-out / errored mutations
    // -----------------------------------------------------------------------

    #[test]
    fn lost_reply_contract_clears_slots_without_blind_retries_and_allows_proven_non_execution_retry()
    -> TestResult {
        let rt = live_controller(ManualClock::new(10_000))?;
        let mut session = in_memory_session();
        session.clock_now_ms = 10_000;
        let mut cursor = SyncCursor::new();

        // 1. Timed-out non-idempotent mutations release slots, emit typed deltas, and send 0 blind retries.
        let create_id = session.request_pty_session_create(PtyCreateSpec {
            preset_id: None,
            ui_session_id: "u-1",
            session_id: Some("u-1"),
            is_auto_bootstrap: false,
            title: "Work",
            folder_id: None,
            cols: 80,
            rows: 24,
            cwd: Some("/sim/ws"),
            host_id: None,
            transport: None,
            ssh_target: None,
            agent: None,
            program: Some("/bin/zsh"),
            args: &[],
        })?;
        let close_id = session.request_pty_session_close("u-1")?;
        let preset_id = session.send_service_call(
            "ptyd",
            "preset",
            Map::from_iter([("op".into(), json!("upsert"))]),
            PendingMuxReq::PtyPresetSync { is_edit: true },
        )?;
        let ask_id = session.request_buddy_shell_action(&BuddyShellAction::Ask {
            request_id: 55,
            prompt: "hi".into(),
            workspace_context: json!({}),
        })?;
        let _ = session.transport.take_sent();

        let (sweep, preset_expired, count, _) =
            session.sweep_expired_pending(10_000 + PENDING_RPC_TIMEOUT_MS, PENDING_RPC_TIMEOUT_MS);
        assert_eq!(count, 4);
        assert_eq!(preset_expired, Some(true));
        assert_eq!(sweep.buddy_asks, vec![55]);
        for id in [create_id, close_id, preset_id, ask_id] {
            assert!(!session.inflight.contains_id(id));
        }
        assert!(
            session.transport.take_sent().is_empty(),
            "lost-reply timeout sweep must NEVER blindly retry non-idempotent mutations"
        );

        // 2. Proven non-execution Conflict on PtySessionCreate with retry_args retries once without session_id.
        let conflict_id = session.request_pty_session_create(PtyCreateSpec {
            preset_id: None,
            ui_session_id: "u-2",
            session_id: Some("dup-id"),
            is_auto_bootstrap: false,
            title: "Work",
            folder_id: None,
            cols: 80,
            rows: 24,
            cwd: None,
            host_id: None,
            transport: None,
            ssh_target: None,
            agent: None,
            program: Some("/bin/zsh"),
            args: &[],
        })?;
        let _ = session.transport.take_sent();
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResErr {
                id: conflict_id,
                error: ErrorObject::new(ErrorCode::Conflict, "session_id exists"),
            },
        )?;
        let (retry_id, retry_args) = assert_ptyd_req(&mut session, "session_create")?;
        assert!(!retry_args.contains_key("session_id"));
        assert!(session.inflight.contains_id(retry_id));

        // Second Conflict has retry_args == None -> stops retrying cleanly (bounded!).
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResErr {
                id: retry_id,
                error: ErrorObject::new(ErrorCode::Conflict, "still conflict"),
            },
        )?;
        assert!(session.transport.take_sent().is_empty());
        assert!(!session.inflight.is_pty_bootstrap_in_flight());

        // 3. Framed PtyStreamOpen rejected (non-Unavailable) retries once with legacy `pty.<id>`.
        let open_id = session.request_pty_stream_open("u-2", "p-2", false)?;
        let _ = session.transport.take_sent();
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResErr {
                id: open_id,
                error: ErrorObject::new(ErrorCode::InvalidParams, "unsupported purpose pty-framed"),
            },
        )?;
        let (legacy_id, method, params) = decode_last_req(&mut session)?;
        assert_eq!(method, "stream.open");
        assert_eq!(params.get("purpose"), Some(&json!("pty.p-2")));
        // Legacy rejection stops retrying cleanly and releases bootstrap slot.
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResErr {
                id: legacy_id,
                error: ErrorObject::new(ErrorCode::InvalidParams, "rejected"),
            },
        )?;
        assert!(session.transport.take_sent().is_empty());
        assert!(!session.inflight.is_pty_bootstrap_in_flight());
        Ok(())
    }

    // -----------------------------------------------------------------------
    // (d) Pillar 5 helper approval timeout unlocks retry without clearing card
    // -----------------------------------------------------------------------

    #[test]
    fn pillar5_helper_approve_timeout_sweep_unlocks_retry_without_clearing_card() -> TestResult {
        let approval_id = "apr_0123456789abcdef0123456789abcdef";
        let fresh_id = "apr_fedcba9876543210fedcba9876543210";
        let base = 1_000_u64;
        let now = base + 16_000;

        let clock = ManualClock::new(1_000);
        let mut shell = BoringShell::new();
        let open_modal = InjectBatchParams {
            events: vec![InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 2,
            }],
            ..InjectBatchParams::default()
        };
        assert!(shell.inject_batch(&open_modal, &clock)?.helper_modal_open);
        shell.set_helper_pending_approval(Some(HelperPendingApproval {
            turn_id: 7,
            approval_id: approval_id.into(),
            method: HelperApprovalMethod::Confirm,
            title: "Approve write".into(),
            message: "Allow tool execution?".into(),
            options: Vec::new(),
            placeholder: None,
            prefill: None,
            expires_unix_ms: None,
        }));
        let _ = shell.build_scene(1_440, 900, 1.0, 1_000)?;
        let allow_click = InjectBatchParams {
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("helper_approval_allow".into()),
                meta: false,
            }],
            ..InjectBatchParams::default()
        };
        let _ = shell.inject_batch(&allow_click, &clock)?;
        assert_eq!(
            shell.take_helper_approval_actions(),
            vec![HelperApprovalAction {
                turn_id: 7,
                approval_id: approval_id.into(),
                decision: HelperApprovalDecision::Allow,
                value: None,
            }]
        );
        let _ = shell.inject_batch(&allow_click, &clock)?;
        assert!(shell.take_helper_approval_actions().is_empty());

        let mut session = in_memory_session();
        session.inflight.insert(
            101,
            make_entry(
                PendingMuxReq::HelperApprove {
                    approval_id: approval_id.into(),
                    decision: "allow".into(),
                },
                base,
            ),
        );
        session.inflight.insert(
            103,
            make_entry(
                PendingMuxReq::HelperApprove {
                    approval_id: fresh_id.into(),
                    decision: "deny".into(),
                },
                base + 13_000,
            ),
        );

        let (sweep, _, _, _) = session.sweep_expired_pending(now, PENDING_RPC_TIMEOUT_MS);
        assert_eq!(sweep.helper_approvals, vec![approval_id.to_owned()]);
        assert!(!session.inflight.contains_id(101));
        assert!(session.inflight.contains_id(103));

        for expired_id in &sweep.helper_approvals {
            shell.apply_helper_approval_result(expired_id, Err("approval request timed out"));
        }
        let card = shell
            .helper_pending_approval()
            .ok_or("Pillar 5 approval card must remain visible after timeout sweep")?;
        assert_eq!(card.approval_id, approval_id);

        let _ = shell.inject_batch(&allow_click, &clock)?;
        assert_eq!(
            shell.take_helper_approval_actions(),
            vec![HelperApprovalAction {
                turn_id: 7,
                approval_id: approval_id.into(),
                decision: HelperApprovalDecision::Allow,
                value: None,
            }]
        );
        Ok(())
    }

    // -----------------------------------------------------------------------
    // (e) Reconnect, hub.draining, SHM backoff & batched MuxController exchange
    // -----------------------------------------------------------------------

    #[test]
    fn in_memory_loop_handles_hub_draining_hangup_shm_backoff_and_batched_deltas() -> TestResult {
        let clock = ManualClock::new(50_000);
        let rt = live_controller(clock)?;
        let shutdown = AtomicBool::new(false);
        let mut cursor = SyncCursor::new();

        // 1. `hub.draining` terminates `run_connected_loop` with reconnect_after_ms.
        let mut session = in_memory_session();
        session.last_health_at = Some(50_000);
        session.transport.push_inbound(Envelope::Notify {
            method: "hub.draining".into(),
            params: json!({ "reconnect_after_ms": 1750 })
                .as_object()
                .cloned()
                .ok_or("obj")?,
            seq: None,
            ts_ms: None,
        });
        let exit = session.run_connected_loop(&rt, &shutdown, &mut cursor)?;
        assert_eq!(
            exit,
            ConnectedMuxExit::HubDraining {
                reconnect_after_ms: 1750
            }
        );

        // 2. Peer hangup terminates `run_connected_loop` with HubDisconnected.
        let mut session2 = in_memory_session();
        session2.last_health_at = Some(50_000);
        session2.transport.hangup = true;
        let exit2 = session2.run_connected_loop(&rt, &shutdown, &mut cursor)?;
        assert_eq!(exit2, ConnectedMuxExit::HubDisconnected);

        // 3. Buddy state.delta only resets SHM backoff on offline -> online transition.
        let mut session3 = in_memory_session();
        session3.buddy_seen = true;
        session3.buddy_online = true;
        session3.backoffs.on_shm_failure(1_000);
        assert_eq!(session3.backoffs.shm.attempt(), 1);
        assert!(session3.backoffs.shm_retry_after.is_some());

        // Steady-state online delta preserves exponential backoff.
        let _ = session3.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::Notify {
                method: "state.delta".into(),
                params: json!({"service_id": "buddy", "key": "ambient", "removed": false, "payload": {}})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
                seq: None,
                ts_ms: None,
            },
        )?;
        assert_eq!(session3.backoffs.shm.attempt(), 1);
        assert!(session3.backoffs.shm_retry_after.is_some());

        // Offline -> online resets backoff cleanly.
        let _ = session3.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::Notify {
                method: "state.delta".into(),
                params: json!({"service_id": "buddy", "key": "ambient", "removed": true})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
                seq: None,
                ts_ms: None,
            },
        )?;
        assert!(!session3.buddy_online);
        let _ = session3.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::Notify {
                method: "state.delta".into(),
                params: json!({"service_id": "buddy", "key": "ambient", "removed": false, "payload": {}})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
                seq: None,
                ts_ms: None,
            },
        )?;
        assert!(session3.buddy_online);
        assert_eq!(session3.backoffs.shm.attempt(), 0);
        assert!(session3.backoffs.shm_retry_after.is_none());

        // 4. Batched MuxController intent/delta exchange: poll_session_turn -> dispatch_outbound -> ResOk.
        let mut session4 = in_memory_session();
        session4.ptyd_seen = true;
        session4.pty_list_checked = true;
        session4.bootstrapped_initial_pty = true;
        session4.agents_loaded = true;
        session4.box_status_checked = true;
        session4.preset_sync.loaded = true;
        let turn = session4.poll_session_turn(&rt)?;
        let turn_now = turn.clock_now_ms;
        assert!(turn_now >= 50_000);
        session4.dispatch_outbound(&rt, turn)?;
        let sent = session4.transport.take_sent();
        assert!(
            sent.iter()
                .any(|e| matches!(e, Envelope::Req { method, .. } if method == "service.health")),
            "first outbound turn must dispatch service.health"
        );
        let status = rt.lock().map_err(|_| "lock")?.status();
        assert_eq!(status["in_flight_rpcs"], 1);
        assert_eq!(status["last_health_at_ms"], turn_now);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Wire codec round-trip tests (migrated from deleted mux_control_protocol.rs)
    // -----------------------------------------------------------------------

    #[test]
    fn wire_round_trip_config_service_shm_perm_plugin_auth_buddy_and_pty() -> TestResult {
        let mut s = in_memory_session();

        let id1 = s.send_config_get()?;
        let (id, method, params) = decode_last_req(&mut s)?;
        assert_eq!((id, id1, method.as_str()), (101, 101, "config.get"));
        assert!(params.is_empty());
        assert_eq!(s.inflight.get(101).map(|r| r.dst.as_str()), Some("owod"));

        let id2 = s.send_config_get_with_reset(true)?;
        let (id, method, _) = decode_last_req(&mut s)?;
        assert_eq!((id, id2, method.as_str()), (103, 103, "config.get"));
        assert!(matches!(
            s.inflight.get(103).map(|r| &r.kind),
            Some(PendingMuxReq::ConfigGet {
                reset_omitted: true
            })
        ));

        let _ = s.send_service_start("buddy")?;
        let (_, method, params) = decode_last_req(&mut s)?;
        assert_eq!(method, "service.start");
        assert_eq!(params.get("service_id"), Some(&json!("buddy")));
        assert!(s.inflight.is_in_flight(InflightSlotKey::BuddyServiceStart));

        s.send_stream_close(42, "late_timeout");
        let (method, params) = decode_last_notify(&mut s)?;
        assert_eq!(method, METHOD_STREAM_CLOSE);
        assert_eq!(params.get("stream_id"), Some(&json!(42)));
        assert_eq!(params.get("reason"), Some(&json!("late_timeout")));

        let mut extra = Map::new();
        extra.insert("device_id".into(), json!("p1s-desk"));
        let _ = s.request_shm_stream(ShmStreamSpec {
            service_id: "print",
            purpose: "print_camera",
            max_bytes: 65_536,
            extra,
            kind: PendingMuxReq::StreamOpenPrintShm {
                device_id: "p1s-desk".into(),
            },
        })?;
        assert!(s.inflight.is_in_flight(InflightSlotKey::PrintShmOpen));
        let (_, method, params) = decode_last_req(&mut s)?;
        assert_eq!(method, "stream.open");
        assert_eq!(params.get("service_id"), Some(&json!("print")));
        assert_eq!(params.get("purpose"), Some(&json!("print_camera")));
        assert_eq!(params.get("transports"), Some(&json!(["shm"])));
        assert_eq!(params.get("fd_kind"), Some(&json!("shm")));
        assert_eq!(params.get("max_bytes"), Some(&json!(65_536)));
        assert_eq!(params.get("device_id"), Some(&json!("p1s-desk")));

        let audit_id = s.send_auth_perm_call(
            "perm_audit",
            json!({"host_id": "local"}),
            PendingMuxReq::AuthPermAudit,
        )?;
        let (_, method, params) = decode_last_req(&mut s)?;
        assert_eq!(method, "service.call");
        assert_eq!(params.get("service_id"), Some(&json!("auth")));
        assert_eq!(params.get("action"), Some(&json!("perm_audit")));
        assert_eq!(params.get("timeout_ms"), Some(&json!(15_000)));
        assert_eq!(
            s.inflight.get(audit_id).map(|r| r.dst.as_str()),
            Some("auth")
        );

        let _ = s.send_mux_perm_report(vec![MuxTccProbeEntry {
            permission: "desktop".into(),
            status: "granted".into(),
        }])?;
        let (_, _, params) = decode_last_req(&mut s)?;
        assert_eq!(params.get("action"), Some(&json!("perm_report")));
        assert_eq!(params.get("timeout_ms"), Some(&json!(10_000)));
        assert!(params
            .get("idempotency_key")
            .and_then(Value::as_str)
            .is_some_and(|k| k.starts_with("ik_mux_")));
        let perm_args = params
            .get("arguments")
            .and_then(Value::as_object)
            .ok_or("perm_report arguments")?;
        assert_eq!(perm_args.get("host_id"), Some(&json!("local")));
        assert_eq!(perm_args.get("bundle_id"), Some(&json!("dev.owo.mux")));
        assert_eq!(
            perm_args.get("permissions"),
            Some(&json!([{"permission": "desktop", "status": "granted"}]))
        );

        // Explicit idempotency_key on service.call must be preserved verbatim.
        let mut custom_params = Map::new();
        custom_params.insert("service_id".into(), json!("auth"));
        custom_params.insert("action".into(), json!("probe"));
        custom_params.insert("idempotency_key".into(), json!("caller-fixed-key-1"));
        let _ = s.send_req("service.call", custom_params, PendingMuxReq::AuthProbe)?;
        let (_, _, p_custom) = decode_last_req(&mut s)?;
        assert_eq!(
            p_custom.get("idempotency_key"),
            Some(&json!("caller-fixed-key-1"))
        );

        s.publish_mux_state("mux.stage", Map::from_iter([("pid".into(), json!(7))]))?;
        let (method, params) = decode_last_notify(&mut s)?;
        assert_eq!(method, "state.publish");
        assert_eq!(params.get("service_id"), Some(&json!(MUX_SERVICE_ID)));
        assert_eq!(params.get("key"), Some(&json!("mux.stage")));
        assert_eq!(params.get("payload"), Some(&json!({"pid": 7})));

        let ext_close_id = s.request_external_app_close("print")?;
        let (_, method, params) = decode_last_req(&mut s)?;
        assert_eq!(method, "service.call");
        assert_eq!(params.get("service_id"), Some(&json!("print")));
        assert_eq!(params.get("action"), Some(&json!("close")));
        assert!(matches!(
            s.inflight.get(ext_close_id).map(|r| &r.kind),
            Some(PendingMuxReq::ExternalAppClose)
        ));

        let _ = s.request_plugin_launch("print", Some("open_window"))?;
        let (_, method, params) = decode_last_req(&mut s)?;
        assert_eq!(method, "service.call");
        assert_eq!(params.get("service_id"), Some(&json!("print")));
        assert_eq!(params.get("action"), Some(&json!("open_window")));

        let _ = s.request_plugin_launch("print", Some("   "))?;
        let (_, method, params) = decode_last_req(&mut s)?;
        assert_eq!(method, "service.start");
        assert_eq!(params.get("service_id"), Some(&json!("print")));

        // Auth, Buddy (all 7 variants), and MuxBuddyEvent encodings
        for (action, expected_name) in [
            (
                AuthShellAction::Switch {
                    provider: "claude".into(),
                    profile: "work".into(),
                    active_sessions: vec!["s1".into()],
                },
                "switch",
            ),
            (
                AuthShellAction::SwitchConfirm {
                    handoff_id: "h-1".into(),
                    approve: true,
                },
                "switch_confirm",
            ),
            (
                AuthShellAction::Login {
                    provider: "codex".into(),
                    profile: "personal".into(),
                },
                "login",
            ),
            (
                AuthShellAction::Logout {
                    provider: "codex".into(),
                    profile: None,
                },
                "logout",
            ),
            (
                AuthShellAction::Probe {
                    provider: Some("claude".into()),
                    profile: Some("work".into()),
                },
                "probe",
            ),
        ] {
            let (enc_name, enc_args) = encode_auth_shell_action(&action);
            assert_eq!(enc_name, expected_name);
            let _ = s.request_auth_shell_action(&action)?;
            let (_, method, params) = decode_last_req(&mut s)?;
            assert_eq!(method, "service.call");
            assert_eq!(params.get("service_id"), Some(&json!("auth")));
            assert_eq!(params.get("action"), Some(&json!(expected_name)));
            assert_eq!(params.get("arguments"), Some(&Value::Object(enc_args)));
        }

        for (action, expected_name, expected_args) in [
            (
                BuddyShellAction::PropEvent {
                    prop_id: "lamp".into(),
                    event: "tap".into(),
                },
                "prop_event",
                json!({"prop_id": "lamp", "event": "tap"}),
            ),
            (
                BuddyShellAction::Select {
                    buddy_id: "owl".into(),
                },
                "select",
                json!({"buddy_id": "owl"}),
            ),
            (
                BuddyShellAction::Equip {
                    buddy_id: "owl".into(),
                    slot: "hat".into(),
                    gear_id: Some("crown".into()),
                },
                "equip",
                json!({"buddy_id": "owl", "slot": "hat", "gear_id": "crown"}),
            ),
            (
                BuddyShellAction::Equip {
                    buddy_id: "owl".into(),
                    slot: "hat".into(),
                    gear_id: None,
                },
                "equip",
                json!({"buddy_id": "owl", "slot": "hat", "gear_id": null}),
            ),
            (
                BuddyShellAction::Care {
                    action: "pet".into(),
                },
                "care",
                json!({"action": "pet"}),
            ),
            (
                BuddyShellAction::Animate {
                    animation: "wave".into(),
                },
                "animate",
                json!({"animation": "wave"}),
            ),
            (
                BuddyShellAction::Ask {
                    request_id: 77,
                    prompt: "check build".into(),
                    workspace_context: json!({"cwd": "/tmp/repo"}),
                },
                "ask",
                json!({"prompt": "check build", "workspace_context": {"cwd": "/tmp/repo"}}),
            ),
        ] {
            let (enc_name, enc_args) = encode_buddy_shell_action(&action);
            assert_eq!(enc_name, expected_name);
            assert_eq!(Value::Object(enc_args), expected_args);
            let req_id = s.request_buddy_shell_action(&action)?;
            let (_, method, params) = decode_last_req(&mut s)?;
            assert_eq!(method, "service.call");
            assert_eq!(params.get("service_id"), Some(&json!("buddy")));
            assert_eq!(params.get("action"), Some(&json!(expected_name)));
            assert_eq!(params.get("arguments"), Some(&expected_args));
            if matches!(action, BuddyShellAction::Ask { .. }) {
                assert!(matches!(
                    s.inflight.get(req_id).map(|r| &r.kind),
                    Some(PendingMuxReq::BuddyAsk { request_id: 77 })
                ));
            } else {
                assert!(matches!(
                    s.inflight.get(req_id).map(|r| &r.kind),
                    Some(PendingMuxReq::BuddyAction)
                ));
            }
        }

        s.emit_mux_buddy_event(&MuxBuddyEvent {
            topic: "mux.output_ok".into(),
            summary: "tests passed".into(),
            biome: Some("cozy-studio".into()),
            session_id: Some("s1".into()),
        })?;
        let (method, params) = decode_last_notify(&mut s)?;
        assert_eq!(method, "events.emit");
        assert_eq!(params.get("topic"), Some(&json!("mux.output_ok")));
        assert_eq!(params.get("source_service"), Some(&json!(MUX_SERVICE_ID)));
        assert_eq!(
            params.get("payload"),
            Some(&json!({"summary": "tests passed", "biome": "cozy-studio", "session_id": "s1"}))
        );

        // PTY requests round-trip (local, preset, SSH, stream.open, resize, session/folder/box/artifact)
        let cli_args = vec!["-l".to_owned()];
        let create_id = s.request_pty_session_create(PtyCreateSpec {
            preset_id: None,
            ui_session_id: "ui-1",
            session_id: Some("pty-1"),
            is_auto_bootstrap: true,
            title: "Main",
            folder_id: Some("f-1"),
            cols: 10,
            rows: 2,
            cwd: Some("/tmp/ws"),
            host_id: None,
            transport: None,
            ssh_target: None,
            agent: Some("claude"),
            program: Some("/bin/zsh"),
            args: &cli_args,
        })?;
        let (_, args) = assert_ptyd_req(&mut s, "session_create")?;
        assert_eq!(args.get("cols"), Some(&json!(20)));
        assert_eq!(args.get("rows"), Some(&json!(6)));
        assert_eq!(args.get("session_id"), Some(&json!("pty-1")));
        assert_eq!(args.get("provider"), Some(&json!("claude")));
        assert_eq!(args.get("program"), Some(&json!("/bin/zsh")));
        assert_eq!(args.get("args"), Some(&json!(["-l"])));
        let Some(PendingMuxReq::PtySessionCreate {
            ui_session_id,
            is_auto_bootstrap,
            retry_args,
        }) = s.inflight.get(create_id).map(|r| &r.kind)
        else {
            return Err("expected PtySessionCreate pending kind".into());
        };
        assert_eq!(ui_session_id, "ui-1");
        assert!(*is_auto_bootstrap);
        assert!(!retry_args
            .as_ref()
            .ok_or("expected retry_args")?
            .contains_key("session_id"));

        let preset_id = s.request_pty_session_create(PtyCreateSpec {
            preset_id: Some("dev-claude"),
            ui_session_id: "ui-2",
            session_id: Some("pty-2"),
            is_auto_bootstrap: false,
            title: "Preset",
            folder_id: None,
            cols: 80,
            rows: 24,
            cwd: None,
            host_id: None,
            transport: None,
            ssh_target: None,
            agent: Some("shell"),
            program: Some("/bin/zsh"),
            args: &cli_args,
        })?;
        let (_, preset_args) = assert_ptyd_req(&mut s, "session_create")?;
        assert_eq!(preset_args.get("preset_id"), Some(&json!("dev-claude")));
        assert!(!preset_args.contains_key("program"));
        assert!(!preset_args.contains_key("provider"));
        assert!(matches!(
            s.inflight.get(preset_id).map(|r| &r.kind),
            Some(PendingMuxReq::PtySessionCreate {
                retry_args: None,
                ..
            })
        ));

        let _ = s.request_pty_session_create(PtyCreateSpec {
            preset_id: None,
            ui_session_id: "ui-3",
            session_id: None,
            is_auto_bootstrap: false,
            title: "Box",
            folder_id: None,
            cols: 100,
            rows: 30,
            cwd: None,
            host_id: Some("box-1"),
            transport: Some("ssh"),
            ssh_target: Some("dev@box"),
            agent: None,
            program: Some("/bin/zsh"),
            args: &cli_args,
        })?;
        let (_, ssh_args) = assert_ptyd_req(&mut s, "session_create")?;
        assert_eq!(ssh_args.get("host_id"), Some(&json!("box-1")));
        assert_eq!(ssh_args.get("transport"), Some(&json!("ssh")));
        assert_eq!(ssh_args.get("ssh_target"), Some(&json!("dev@box")));
        assert!(!ssh_args.contains_key("program"));

        let _ = s.request_pty_stream_open("ui-1", "pty-1", false)?;
        let (_, method, open_params) = decode_last_req(&mut s)?;
        assert_eq!(method, "stream.open");
        assert_eq!(open_params.get("purpose"), Some(&json!("pty-framed.pty-1")));
        assert_eq!(open_params.get("transports"), Some(&json!(["fd"])));
        assert_eq!(open_params.get("fd_kind"), Some(&json!("socket")));

        let _ = s.request_pty_stream_open_with_framing("ui-1", "pty-1", false, false)?;
        let (_, _, legacy_params) = decode_last_req(&mut s)?;
        assert_eq!(legacy_params.get("purpose"), Some(&json!("pty.pty-1")));

        let _ = s.request_pty_session_resize("pty-1", (12, 4), TerminalCellMetrics::default())?;
        let (_, rargs) = assert_ptyd_req(&mut s, "session_resize")?;
        assert_eq!(rargs.get("session_id"), Some(&json!("pty-1")));
        assert_eq!(rargs.get("cols"), Some(&json!(20)));
        assert_eq!(rargs.get("rows"), Some(&json!(6)));
        assert!(rargs.get("xpixel").and_then(Value::as_u64).unwrap_or(0) > 0);
        assert!(rargs.get("ypixel").and_then(Value::as_u64).unwrap_or(0) > 0);

        let _ = s.request_pty_session_close("pty-1")?;
        let (_, close_args) = assert_ptyd_req(&mut s, "session_close")?;
        assert_eq!(Value::Object(close_args), json!({"session_id": "pty-1"}));

        let _ = s.request_pty_session_send("pty-1", "ls\n")?;
        let (_, send_args) = assert_ptyd_req(&mut s, "session_send")?;
        assert_eq!(
            Value::Object(send_args),
            json!({"session_id": "pty-1", "data": "ls\n"})
        );

        let _ = s.request_pty_session_rename("pty-1", "Renamed")?;
        let (_, ren_args) = assert_ptyd_req(&mut s, "session_rename")?;
        assert_eq!(
            Value::Object(ren_args),
            json!({"session_id": "pty-1", "title": "Renamed"})
        );

        let cwd_id = s.request_pty_session_set_cwd("ui-1", "pty-1", "/tmp")?;
        let (_, cwd_args) = assert_ptyd_req(&mut s, "session_set_cwd")?;
        assert_eq!(
            Value::Object(cwd_args),
            json!({"session_id": "pty-1", "cwd": "/tmp"})
        );
        assert!(matches!(
            s.inflight.get(cwd_id).map(|r| &r.kind),
            Some(PendingMuxReq::PtySessionSetCwd { session, cwd }) if session == "ui-1" && cwd == "/tmp"
        ));

        let _ = s.request_pty_session_move("pty-1", Some("  "))?;
        let (_, margs) = assert_ptyd_req(&mut s, "session_move")?;
        assert_eq!(
            Value::Object(margs),
            json!({"session_id": "pty-1", "folder_id": null})
        );

        let _ = s.request_pty_folder_create("f1", "Work", 1)?;
        let (_, fc_args) = assert_ptyd_req(&mut s, "folder_create")?;
        assert_eq!(
            Value::Object(fc_args),
            json!({"folder_id": "f1", "name": "Work", "sort_order": 1})
        );

        let _ = s.request_pty_folder_rename("f1", "Core")?;
        let (_, fr_args) = assert_ptyd_req(&mut s, "folder_rename")?;
        assert_eq!(
            Value::Object(fr_args),
            json!({"folder_id": "f1", "name": "Core"})
        );

        let _ = s.request_pty_folder_delete("f1")?;
        let (_, fd_args) = assert_ptyd_req(&mut s, "folder_delete")?;
        assert_eq!(Value::Object(fd_args), json!({"folder_id": "f1"}));

        let rec_id = s.request_pty_reconnect("ui-1", Some("pty-1".into()), "box-1")?;
        let (_, rec_args) = assert_ptyd_req(&mut s, "reconnect")?;
        assert_eq!(Value::Object(rec_args), json!({"host_id": "box-1"}));
        assert!(matches!(
            s.inflight.get(rec_id).map(|r| &r.kind),
            Some(PendingMuxReq::PtyReconnect { ui_session_id, pty_session_id, host_id })
                if ui_session_id == "ui-1" && pty_session_id.as_deref() == Some("pty-1") && host_id == "box-1"
        ));

        let push_id = s.request_pty_file_push(PtyFilePushSpec {
            ui_session_id: "ui-1",
            host_id: "box-1",
            ssh_target: Some("dev@box"),
            local_path: "/tmp/file.txt",
        })?;
        let (_, push_args) = assert_ptyd_req(&mut s, "file_push")?;
        assert_eq!(
            Value::Object(push_args),
            json!({"host_id": "box-1", "local_path": "/tmp/file.txt", "ssh_target": "dev@box"})
        );
        assert!(matches!(
            s.inflight.get(push_id).map(|r| &r.kind),
            Some(PendingMuxReq::PtyFilePush { ui_session_id }) if ui_session_id == "ui-1"
        ));

        let artifact = ArtifactRef {
            artifact_id: "art-1".into(),
            path: "/tmp/plot.png".into(),
            mime_type: "image/png".into(),
            byte_len: 128,
            sha256: "0".repeat(64),
            expires_at_unix_ms: None,
            host_id: Some("box-1".into()),
            kind: None,
            extra: Map::new(),
        };
        let pull_id = s.request_pty_artifact_pull(&artifact, Some("dev@box"))?;
        let (_, pull_args) = assert_ptyd_req(&mut s, "artifact_pull")?;
        assert_eq!(pull_args.get("ssh_target"), Some(&json!("dev@box")));
        assert_eq!(
            pull_args.get("artifact").and_then(|v| v.get("artifact_id")),
            Some(&json!("art-1"))
        );
        assert!(matches!(
            s.inflight.get(pull_id).map(|r| &r.kind),
            Some(PendingMuxReq::PtyArtifactPull { artifact_id }) if artifact_id == "art-1"
        ));
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Kernel UnixControlTransport SCM_RIGHTS & wait_readable verification
    // -----------------------------------------------------------------------

    #[test]
    fn unix_control_transport_scm_rights_drain_and_tag_validation() -> TestResult {
        let dir = ShmTestDir::new("owo-mux-mcs-unix")?;
        let (rx_sock, mut tx_sock) = UnixStream::pair()?;
        let (mut session, _cfg_rx) = MuxControlSession::new_for_test(
            UnixControlTransport::new(rx_sock, MAX_FRAME_BYTES),
            dir.0.join("owod.sock"),
        );

        // 0. wait_readable timeout -> peer write readable -> (later) peer close hangup.
        let idle = session.transport.wait_readable(Duration::from_millis(5))?;
        assert!(!idle.readable && !idle.hangup);

        // 1. Late socket FD drained + stream.close(late_timeout) + frame sync preserved.
        let (fd_a, _fd_b) = UnixStream::pair()?;
        let owned: OwnedFd = fd_a.into();
        send_stream_fd(tx_sock.as_raw_fd(), &55u32.to_be_bytes(), owned.as_fd())?;
        drop(owned);
        write_frame(
            &mut tx_sock,
            &Envelope::Notify {
                method: "sentinel.after_fd".into(),
                params: Map::new(),
                seq: None,
                ts_ms: None,
            },
            MAX_FRAME_BYTES,
        )?;
        let ready = session.transport.wait_readable(Duration::from_millis(200))?;
        assert!(ready.readable);
        let fd_res = json!({"transport": "fd", "stream_id": 55, "fd_kind": "socket"});
        session.drain_late_stream_open_reply(fd_res.as_object().ok_or("obj")?);
        let Envelope::Notify { method, .. } = session.transport.recv_frame()? else {
            return Err("expected sentinel after late fd drain".into());
        };
        assert_eq!(method, "sentinel.after_fd");
        let Envelope::Notify { method, params, .. } = read_frame(&mut tx_sock, MAX_FRAME_BYTES)?
        else {
            return Err("expected stream.close notify".into());
        };
        assert_eq!(method, METHOD_STREAM_CLOSE);
        assert_eq!(params.get("stream_id"), Some(&json!(55)));
        assert_eq!(params.get("reason"), Some(&json!("late_timeout")));

        // 1b. Late SHM FD drained + sentinel + stream.close(56).
        let (_w_late, shm_late_fd) = ShmRegion::create_unlinked(&dir.0, 4_096)?;
        send_stream_fd(
            tx_sock.as_raw_fd(),
            &56u32.to_be_bytes(),
            shm_late_fd.as_fd(),
        )?;
        drop(shm_late_fd);
        write_frame(
            &mut tx_sock,
            &Envelope::Notify {
                method: "sentinel.after_shm".into(),
                params: Map::new(),
                seq: None,
                ts_ms: None,
            },
            MAX_FRAME_BYTES,
        )?;
        let shm_late_res = json!({"transport": "shm", "stream_id": 56, "fd_kind": "shm"});
        session.drain_late_stream_open_reply(shm_late_res.as_object().ok_or("obj")?);
        let Envelope::Notify {
            method: sentinel_shm,
            ..
        } = session.transport.recv_frame()?
        else {
            return Err("expected sentinel after late shm drain".into());
        };
        assert_eq!(sentinel_shm, "sentinel.after_shm");
        let Envelope::Notify { method, params, .. } = read_frame(&mut tx_sock, MAX_FRAME_BYTES)?
        else {
            return Err("expected stream.close notify for late shm".into());
        };
        assert_eq!(method, METHOD_STREAM_CLOSE);
        assert_eq!(params.get("stream_id"), Some(&json!(56)));

        // 1c. Empty non-stream late ResOk writes zero bytes.
        let empty = Map::new();
        session.drain_late_stream_open_reply(&empty);
        tx_sock.set_nonblocking(true)?;
        let mut probe = [0u8; 1];
        let err = std::io::Read::read(&mut tx_sock, &mut probe)
            .err()
            .ok_or("non-stream ResOk must not write stream.close")?;
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        tx_sock.set_nonblocking(false)?;

        // 2. Valid SHM (explicit + omitted fd_kind) + tag mismatch drain on real UnixControlTransport.
        let (_w1, fd1) = ShmRegion::create_unlinked(&dir.0, 4_096)?;
        send_stream_fd(tx_sock.as_raw_fd(), &12u32.to_be_bytes(), fd1.as_fd())?;
        drop(fd1);
        let ok_res = json!({"stream_id": 12, "transport": "shm", "fd_kind": "shm"});
        let (sid, got_fd) = session
            .recv_shm_stream_open_fd(ok_res.as_object().ok_or("obj")?)
            .map_err(|(_, msg)| msg)?;
        assert_eq!(sid, 12);
        drop(got_fd);

        let (_w_omit, fd_omit) = ShmRegion::create_unlinked(&dir.0, 4_096)?;
        send_stream_fd(tx_sock.as_raw_fd(), &13u32.to_be_bytes(), fd_omit.as_fd())?;
        drop(fd_omit);
        let omitted_kind = json!({"stream_id": 13, "transport": "shm"});
        let (sid_omit, got_fd_omit) = session
            .recv_shm_stream_open_fd(omitted_kind.as_object().ok_or("obj")?)
            .map_err(|(_, msg)| msg)?;
        assert_eq!(sid_omit, 13);
        drop(got_fd_omit);

        let (_w2, fd2) = ShmRegion::create_unlinked(&dir.0, 4_096)?;
        send_stream_fd(tx_sock.as_raw_fd(), &99u32.to_be_bytes(), fd2.as_fd())?;
        drop(fd2);
        let bad_tag_res = json!({"stream_id": 14, "transport": "shm", "fd_kind": "shm"});
        let (close_sid, err_msg) = session
            .recv_shm_stream_open_fd(bad_tag_res.as_object().ok_or("obj")?)
            .err()
            .ok_or("tag mismatch must fail")?;
        assert_eq!(close_sid, Some(14));
        assert!(err_msg.contains("tag mismatch"));

        // 3. Peer close surfaces hangup or readable EOF via wait_readable.
        drop(tx_sock);
        let closed = session.transport.wait_readable(Duration::from_millis(200))?;
        assert!(closed.hangup || closed.readable);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Step 4 regression tests (B1, B2/M1, CAS M2, CAS M3, CAS m1/m2, m3/m5)
    // -----------------------------------------------------------------------

    #[test]
    fn poll_workspace_projection_reconciles_tcc_pause_when_auth_offline_or_poll_in_flight()
    -> TestResult {
        let clock = ManualClock::new(10_000);
        let fake_home = PathBuf::from("/sim/home");
        let protected_cwd = fake_home.join("Desktop").join("tcc-b1-proj");
        let safe_cwd = PathBuf::from("/sim/ws");
        let mut runtime = MuxRuntime::new_live_with_probe(
            clock,
            SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(safe_cwd.clone()),
            Arc::new(crate::host_probe::FakeHostProbe::new()),
        )?;
        runtime.set_tcc_home_override(Some(fake_home));
        let rt = Arc::new(Mutex::new(MuxController::new(runtime)));

        let mut session = in_memory_session();
        session.ptyd_seen = true;
        session.pty_list_checked = true;
        session.bootstrapped_initial_pty = true;
        session.agents_loaded = true;
        session.box_status_checked = true;
        session.preset_sync.loaded = true;
        session.last_health_at = Some(10_000);

        let sid = rt
            .lock()
            .map_err(|_| "lock")?
            .runtime()
            .shell()
            .left_rail()
            .active_session_id()
            .to_owned();

        // Case 1: `auth_online == false` — opening a TCC-protected path MUST surface the TCC card,
        // and switching back to a safe path MUST clear it.
        session.auth_online = false;
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            ctrl.runtime_mut()
                .shell_mut()
                .session_ledger_mut()
                .seed_cwd(&sid, protected_cwd.to_string_lossy().as_ref());
        }
        let turn1 = session.poll_session_turn(&rt)?;
        session.dispatch_outbound(&rt, turn1)?;
        assert!(
            rt.lock()
                .map_err(|_| "lock")?
                .runtime()
                .shell()
                .right_panel()
                .is_showing_tcc_card(),
            "B1: TCC card must surface when auth_online == false"
        );

        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            ctrl.runtime_mut()
                .shell_mut()
                .session_ledger_mut()
                .seed_cwd(&sid, safe_cwd.to_string_lossy().as_ref());
        }
        let turn2 = session.poll_session_turn(&rt)?;
        session.dispatch_outbound(&rt, turn2)?;
        assert!(
            !rt.lock()
                .map_err(|_| "lock")?
                .runtime()
                .shell()
                .right_panel()
                .is_showing_tcc_card(),
            "B1: TCC card must clear when protected session leaves protected folder while auth_online == false"
        );

        // Case 2: `auth_online == true` AND `WorkspacePoll` already in flight — MUST still surface & clear!
        session.auth_online = true;
        session.inflight.insert(
            777,
            make_entry(
                PendingMuxReq::Workspace {
                    sid: sid.clone(),
                    cwd: safe_cwd.to_string_lossy().into_owned(),
                    is_refresh: false,
                    is_explicit: false,
                },
                10_000,
            ),
        );
        assert!(session.inflight.is_in_flight(InflightSlotKey::WorkspacePoll));
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            ctrl.runtime_mut()
                .shell_mut()
                .session_ledger_mut()
                .seed_cwd(&sid, protected_cwd.to_string_lossy().as_ref());
        }
        let turn3 = session.poll_session_turn(&rt)?;
        session.dispatch_outbound(&rt, turn3)?;
        assert!(
            rt.lock()
                .map_err(|_| "lock")?
                .runtime()
                .shell()
                .right_panel()
                .is_showing_tcc_card(),
            "B1: TCC card must surface even while WorkspacePoll is in flight"
        );
        Ok(())
    }

    #[test]
    fn dispatch_outbound_flushes_swept_timeouts_and_rollbacks_on_send_error() -> TestResult {
        let clock = ManualClock::new(30_000);
        let rt = live_controller(clock)?;
        let ask_id = prime_helper_buddy_ask(&rt, true)?;
        let approval_id = "apr_fail_flush_000000000000000000001";
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            let clk = guard.clock_arc();
            guard.shell_mut().set_helper_pending_approval(Some(
                HelperPendingApproval {
                    turn_id: 9,
                    approval_id: approval_id.into(),
                    method: HelperApprovalMethod::Confirm,
                    title: "Approve".into(),
                    message: "Allow?".into(),
                    options: Vec::new(),
                    placeholder: None,
                    prefill: None,
                    expires_unix_ms: None,
                },
            ));
            let _ = guard.shell_mut().build_scene(1_440, 900, 1.0, 30_000)?;
            let click_allow = InjectBatchParams {
                events: vec![InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("helper_approval_allow".into()),
                    meta: false,
                }],
                ..InjectBatchParams::default()
            };
            let _ = guard.shell_mut().inject_batch(&click_allow, clk.as_ref())?;
            let _ = guard.shell_mut().take_helper_approval_actions();
        }

        let mut session = in_memory_session();
        // Keep `ptyd_seen = false` so `reconcile_presets_and_agents` does not consume
        // `fail_next_send` before `reconcile_print_shm`'s fallible `?` send runs.
        session.ptyd_seen = false;
        session.pty_list_checked = true;
        session.bootstrapped_initial_pty = true;
        session.agents_loaded = true;
        session.box_status_checked = true;
        session.preset_sync.loaded = true;
        session.last_health_at = Some(30_000);
        session.buddy_online = true;

        // Seed expired BuddyAsk + HelperApprove + PtyPresetSync(edit) BEFORE failing a subsequent write.
        session
            .inflight
            .insert(101, make_entry(PendingMuxReq::BuddyAsk { request_id: ask_id }, 1_000));
        session.inflight.insert(
            103,
            make_entry(
                PendingMuxReq::HelperApprove {
                    approval_id: approval_id.into(),
                    decision: "allow".into(),
                },
                1_000,
            ),
        );
        session.inflight.insert(
            105,
            make_entry(PendingMuxReq::PtyPresetSync { is_edit: true }, 1_000),
        );
        // Trigger a fallible `?` send inside `reconcile_print_shm` (`print_online && active print tile`).
        select_print_tile(&rt, "h2c")?;
        session.print_online = true;
        session.transport.fail_next_send(CtlError::io(
            "broken_pipe",
            io::Error::new(io::ErrorKind::BrokenPipe, "hub disconnected mid-turn"),
        ));

        let turn = session.poll_session_turn(&rt)?;
        let res = session.dispatch_outbound(&rt, turn);
        assert!(res.is_err(), "failed print SHM write must return Err");

        // B2: Swept BuddyAsk, HelperApprove, PresetSync rollback, and telemetry MUST STILL flush!
        {
            let ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime();
            assert!(
                !guard.shell().is_helper_thinking(),
                "B2: swept BuddyAsk timeout must flush even when later dispatch_outbound write errors"
            );
            assert!(
                guard.shell().helper_pending_approval().is_some(),
                "B2: Pillar 5 approval card must remain visible after flushed timeout"
            );
            let status = ctrl.status();
            assert_eq!(
                status["rpc_timeouts_total"], 3,
                "B2: telemetry must flush even on dispatch_outbound Err"
            );
        }

        // Also verify `dispatch_helper_approval` send_err rolls back submitting state so retry clicks work!
        session.print_online = false;
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            let clk = guard.clock_arc();
            let click_allow = InjectBatchParams {
                events: vec![InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("helper_approval_allow".into()),
                    meta: false,
                }],
                ..InjectBatchParams::default()
            };
            let _ = guard.shell_mut().inject_batch(&click_allow, clk.as_ref())?;
        }
        session.transport.fail_next_send(CtlError::io(
            "broken_pipe_approval",
            io::Error::new(io::ErrorKind::BrokenPipe, "approval write failed"),
        ));
        let turn2 = session.poll_session_turn(&rt)?;
        assert!(session.dispatch_outbound(&rt, turn2).is_err());
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            let clk = guard.clock_arc();
            let click_allow = InjectBatchParams {
                events: vec![InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("helper_approval_allow".into()),
                    meta: false,
                }],
                ..InjectBatchParams::default()
            };
            let _ = guard.shell_mut().inject_batch(&click_allow, clk.as_ref())?;
            assert_eq!(
                guard.shell_mut().take_helper_approval_actions().len(),
                1,
                "M3/B2: failed dispatch_helper_approval send must flush error outcome and unlock retry"
            );
        }
        Ok(())
    }

    #[test]
    fn dispatch_monitor_action_flushes_dr_blocked_guide_before_open_settings_in_same_turn()
    -> TestResult {
        let clock = ManualClock::new(25_000);
        let rt = live_controller(clock)?;
        let opened_urls = Arc::new(Mutex::new(Vec::<String>::new()));
        let opened_cb = Arc::clone(&opened_urls);
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            guard.set_permission_url_opener(Arc::new(move |url: &str| {
                if let Ok(mut list) = opened_cb.lock() {
                    list.push(url.to_owned());
                }
                Ok(())
            }));
            // Seed an unstable DR permission row for dev.owo.mux and an initially non-blocked guide.
            let perm_payload = json!({
                "items": [{
                    "host_id": "local",
                    "bundle_id": "dev.owo.mux",
                    "app_name": "OwO Mux",
                    "permission": "code_signing",
                    "status": "denied",
                    "dr_stable": false,
                    "dr_fingerprint": "adhoc-deadbeef",
                    "is_bare_daemon": false
                }]
            });
            guard.apply_auth_permissions_payload(perm_payload.as_object().ok_or("perm obj")?);
            let pre_guide = build_fallback_folder_unlock_guide(
                "dev.owo.mux",
                "desktop",
                "Desktop",
                None,
            );
            guard.set_active_permission_guide(Some(pre_guide));

            // Queue UnlockFolderScope (DR-blocked!) followed by OpenGuideSettingsUrl in ONE turn.
            let mut outbox = guard.lock_outbox();
            outbox.monitor_actions.push(MonitorAction::UnlockFolderScope {
                bundle_id: "dev.owo.mux".into(),
                permission: "desktop".into(),
                folder_label: "Desktop".into(),
            });
            outbox
                .monitor_actions
                .push(MonitorAction::OpenGuideSettingsUrl);
        }

        let mut session = in_memory_session();
        session.ptyd_seen = true;
        session.pty_list_checked = true;
        session.bootstrapped_initial_pty = true;
        session.agents_loaded = true;
        session.box_status_checked = true;
        session.preset_sync.loaded = true;
        session.last_health_at = Some(25_000);

        let turn = session.poll_session_turn(&rt)?;
        session.dispatch_outbound(&rt, turn)?;

        assert!(
            opened_urls.lock().map_err(|_| "lock")?.is_empty(),
            "M2: OpenGuideSettingsUrl in the same turn as DR-blocked UnlockFolderScope must NOT open System Settings"
        );
        let guide = rt
            .lock()
            .map_err(|_| "lock")?
            .runtime()
            .shell()
            .monitor_wire()
            .snapshot()
            .active_permission_guide
            .clone()
            .ok_or("expected active permission guide")?;
        assert!(
            guide.dr_blocked && guide.dr_stable == Some(false),
            "M2: DR-blocked guide must not be overwritten by stale pre-turn guide"
        );
        Ok(())
    }

    #[test]
    fn contextual_ensure_and_helper_approval_roll_back_across_all_exit_paths() -> TestResult {
        let clock = ManualClock::new(40_000);
        let rt = live_controller(clock.clone())?;
        select_print_tile(&rt, "h2c")?;
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            guard.set_ptyd_available(true);
            guard.shell_mut().right_panel_mut().is_open = true;
        }

        let trigger_ensure = |now_ms: u64| -> TestResult<bool> {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            let _ = guard.shell_mut().build_scene(1_440, 900, 1.0, now_ms)?;
            let actions = guard.lock_outbox().pty_actions.clone();
            Ok(actions
                .iter()
                .any(|a| matches!(a, PtyShellAction::EnsureContextual { context_key, .. } if context_key == "print:h2c")))
        };

        let mut session = in_memory_session();
        session.ptyd_seen = true;
        session.ptyd_online = true;
        session.pty_list_checked = true;
        session.bootstrapped_initial_pty = true;
        session.agents_loaded = true;
        session.box_status_checked = true;
        session.preset_sync.loaded = true;
        session.last_health_at = Some(40_000);
        let mut cursor = SyncCursor::new();

        // Exit path 1: send_err on EnsureContextual clears contextual_ensure_keys!
        assert!(trigger_ensure(40_000)?);
        session.transport.fail_next_send(CtlError::io(
            "ctx_send_err",
            io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"),
        ));
        let t1 = session.poll_session_turn(&rt)?;
        session.dispatch_outbound(&rt, t1)?;
        clock.advance_ms(6_000);
        session.last_health_at = Some(clock.now_ms());
        assert!(
            trigger_ensure(clock.now_ms())?,
            "M3: EnsureContextual send_err must release contextual_ensure_keys for retry"
        );

        // Exit path 2: ResErr on PtyContextualCreate clears contextual_ensure_keys!
        let t2 = session.poll_session_turn(&rt)?;
        session.dispatch_outbound(&rt, t2)?;
        let (ctx_id2, _, _) = decode_last_req(&mut session)?;
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResErr {
                id: ctx_id2,
                error: ErrorObject::new(ErrorCode::Unavailable, "ptyd busy"),
            },
        )?;
        clock.advance_ms(6_000);
        session.last_health_at = Some(clock.now_ms());
        assert!(
            trigger_ensure(clock.now_ms())?,
            "M3: PtyContextualCreate ResErr must release contextual_ensure_keys"
        );

        // Exit path 3: timeout sweep on PtyContextualCreate clears contextual_ensure_keys!
        let t3 = session.poll_session_turn(&rt)?;
        session.dispatch_outbound(&rt, t3)?;
        let _ = session.transport.take_sent();
        clock.advance_ms(PENDING_RPC_TIMEOUT_MS + 1_000);
        session.last_health_at = Some(clock.now_ms());
        let t3_sweep = session.poll_session_turn(&rt)?;
        session.dispatch_outbound(&rt, t3_sweep)?;
        clock.advance_ms(6_000);
        session.last_health_at = Some(clock.now_ms());
        assert!(
            trigger_ensure(clock.now_ms())?,
            "M3: PtyContextualCreate timeout sweep must release contextual_ensure_keys"
        );

        // Exit path 4: malformed ResOk (missing session_id) clears contextual_ensure_keys!
        let t4 = session.poll_session_turn(&rt)?;
        session.dispatch_outbound(&rt, t4)?;
        let (ctx_id4, _, _) = decode_last_req(&mut session)?;
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: ctx_id4,
                result: Map::new(),
            },
        )?;
        clock.advance_ms(6_000);
        session.last_health_at = Some(clock.now_ms());
        assert!(
            trigger_ensure(clock.now_ms())?,
            "M3: PtyContextualCreate missing-session_id ResOk must release contextual_ensure_keys"
        );

        // Exit path 5: on_disconnect clears contextual_ensure_keys!
        let t5 = session.poll_session_turn(&rt)?;
        session.dispatch_outbound(&rt, t5)?;
        let _ = session.transport.take_sent();
        session.on_disconnect(&rt, "disconnected");
        clock.advance_ms(2_000);
        session.last_health_at = Some(clock.now_ms());
        assert!(
            trigger_ensure(clock.now_ms())?,
            "M3: on_disconnect must release contextual_ensure_keys"
        );
        Ok(())
    }

    #[test]
    fn print_shm_timeout_honors_backoff_and_ptyd_offline_evicts_contextual_open_and_reconnect()
    -> TestResult {
        let clock = ManualClock::new(60_000);
        let rt = live_controller(clock)?;
        select_print_tile(&rt, "h2c")?;

        let mut session = in_memory_session();
        session.ptyd_seen = true;
        session.ptyd_online = true;
        session.print_online = true;
        session.pty_list_checked = true;
        session.bootstrapped_initial_pty = true;
        session.agents_loaded = true;
        session.box_status_checked = true;
        session.preset_sync.loaded = true;
        session.last_health_at = Some(60_000);
        session.last_want_print_device = Some("h2c".into());

        // 1. Expired StreamOpenPrintShm must NOT emit an immediate stream.open retry on the timeout tick.
        session.inflight.insert(
            201,
            make_entry(
                PendingMuxReq::StreamOpenPrintShm {
                    device_id: "h2c".into(),
                },
                10_000,
            ),
        );
        let turn = session.poll_session_turn(&rt)?;
        session.dispatch_outbound(&rt, turn)?;
        let sent = session.transport.take_sent();
        assert!(
            !sent.iter().any(|e| matches!(e, Envelope::Req { method, .. } if method == "stream.open")),
            "CAS m1: StreamOpenPrintShm timeout must not bypass print_shm_backoff on the timeout tick"
        );

        // 2. ptyd offline drops contextual PtyStreamOpen AND applies ApplyPtydReconnectError.
        session.inflight.insert(
            301,
            make_entry(
                PendingMuxReq::PtyStreamOpen {
                    ui_session_id: "ctx-1".into(),
                    pty_session_id: "ctx-1".into(),
                    framed: true,
                    is_contextual: true,
                },
                60_000,
            ),
        );
        session.inflight.insert(
            303,
            make_entry(
                PendingMuxReq::PtyReconnect {
                    ui_session_id: "remote-1".into(),
                    pty_session_id: Some("remote-1".into()),
                    host_id: "box-1".into(),
                },
                60_000,
            ),
        );
        assert!(session.inflight.has_pty_stream_open_for("ctx-1"));
        let mut cursor = SyncCursor::new();
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::Notify {
                method: "state.delta".into(),
                params: json!({
                    "service_id": "ptyd",
                    "key": "overview",
                    "removed": true
                })
                .as_object()
                .cloned()
                .ok_or("obj")?,
                seq: None,
                ts_ms: None,
            },
        )?;
        assert!(
            !session.inflight.has_pty_stream_open_for("ctx-1"),
            "ptyd offline must evict contextual PtyStreamOpen so restart reattaches immediately"
        );
        assert!(
            !session.inflight.contains_id(303),
            "ptyd offline must evict in-flight PtyReconnect"
        );

        // 3. Real OS FDs (Buddy SHM + PTY socket) steady-state attach over FakeControlTransport
        //    proves real MuxRuntime attachment state updates and second outbound turn emits zero
        //    duplicate `stream.open` frames.
        let dir = ShmTestDir::new("owo-mux-fake-os-fd")?;
        let (_writer, shm_fd) = ShmRegion::create_unlinked(&dir.0, 4_096)?;
        let buddy_req = session.request_shm_stream(ShmStreamSpec {
            service_id: "buddy",
            purpose: "slot_canvas",
            max_bytes: DEFAULT_SHM_REQUEST_BYTES,
            extra: Map::new(),
            kind: PendingMuxReq::StreamOpenBuddyShm,
        })?;
        session
            .transport
            .push_os_stream_fd(StreamFdKind::Shm, 43, shm_fd);
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: buddy_req,
                result: json!({"stream_id": 43, "transport": "shm", "fd_kind": "shm"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert!(
            rt.lock().map_err(|_| "lock")?.runtime().is_shm_attached(),
            "M1: FakeControlTransport with Os SHM FD must transition real MuxRuntime to is_shm_attached()"
        );

        let (pty_client, _pty_peer) = UnixStream::pair()?;
        let pty_fd: OwnedFd = pty_client.into();
        let live_sid = rt
            .lock()
            .map_err(|_| "lock")?
            .runtime()
            .shell()
            .left_rail()
            .sessions()
            .first()
            .map(|s| s.id.clone())
            .ok_or("live session")?;
        let _ = rt
            .lock()
            .map_err(|_| "lock")?
            .runtime_mut()
            .shell_mut()
            .select_session(&live_sid);
        // Drain the queued select/attach outbox action before completing attachment, then verify
        // the subsequent steady-state turn emits zero duplicate `stream.open` frames.
        let _ = rt
            .lock()
            .map_err(|_| "lock")?
            .runtime()
            .lock_outbox()
            .pty_actions
            .drain(..);
        let pty_req = session.request_pty_stream_open(&live_sid, &live_sid, false)?;
        session
            .transport
            .push_os_stream_fd(StreamFdKind::Socket, 44, pty_fd);
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: pty_req,
                result: json!({"stream_id": 44, "transport": "fd", "fd_kind": "socket"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert!(
            rt.lock()
                .map_err(|_| "lock")?
                .runtime()
                .shell()
                .terminal_for_session(&live_sid)
                .is_some_and(|t| t.is_attached()),
            "M1: FakeControlTransport with Os PTY FD must transition real MuxRuntime terminal to attached"
        );
        let _ = session.transport.take_sent();
        let steady_turn = session.poll_session_turn(&rt)?;
        assert!(steady_turn.pty_attached);
        assert!(steady_turn.shm_attached);
        assert!(steady_turn.stale_pty_streams.is_empty());
        session.dispatch_outbound(&rt, steady_turn)?;
        assert!(
            !session
                .transport
                .take_sent()
                .iter()
                .any(|e| matches!(e, Envelope::Req { method, .. } if method == "stream.open")),
            "steady-state attached SHM + PTY must not trigger duplicate stream.open"
        );
        Ok(())
    }

    #[test]
    fn in_memory_ping_pong_shutdown_resync_log_exclusion_and_manual_clock_idempotency()
    -> TestResult {
        let clock = ManualClock::new(80_000);
        let rt = live_controller(clock)?;
        let mut session = in_memory_session();
        session.clock_now_ms = 80_000;
        let mut cursor = SyncCursor::new();

        // 1. Ping -> Pong echo.
        let _ = session.handle_inbound_envelope(&rt, &mut cursor, Envelope::Ping { ts_ms: 12345 })?;
        assert!(matches!(
            session.transport.take_sent().as_slice(),
            [Envelope::Pong { ts_ms: 12345 }]
        ));

        // 2. `log.*` notifications are excluded from SyncCursor so SQLite rowids never poison seq.
        let _ = cursor.observe_envelope(&Envelope::Notify {
            method: "state.delta".into(),
            params: Map::new(),
            seq: Some(10),
            ts_ms: None,
        });
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::Notify {
                method: "log.record".into(),
                params: json!({"level": "info", "message": "hi"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
                seq: Some(999_999),
                ts_ms: None,
            },
        )?;
        assert_eq!(cursor.last_seen_seq(), Some(10));

        // 3. `*.lagged` / `resync_required` triggers SyncCursor::ResyncRequired -> config.get +
        //    service.health + service.component.list + state.watch.
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::Notify {
                method: "state.lagged".into(),
                params: json!({"resync_required": true})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
                seq: Some(25),
                ts_ms: None,
            },
        )?;
        let resync_methods: Vec<String> = session
            .transport
            .take_sent()
            .into_iter()
            .filter_map(|e| match e {
                Envelope::Req { method, .. } => Some(method),
                _ => None,
            })
            .collect();
        for expected in [
            "config.get",
            "service.health",
            "service.component.list",
            "state.watch",
        ] {
            assert!(
                resync_methods.iter().any(|m| m == expected),
                "ResyncRequired must emit {expected}, got {resync_methods:?}"
            );
        }

        // 4. Deterministic zero-sleep ManualClock inbound service.call idempotency.
        let call_params = json!({
            "service_id": "mux",
            "action": "status",
            "arguments": {},
            "idempotency_key": "idem-clock-test-1"
        })
        .as_object()
        .cloned()
        .ok_or("call params")?;
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::Req {
                id: 501,
                method: "service.call".into(),
                params: call_params.clone(),
            },
        )?;
        let first_reply = session.transport.take_sent();
        assert!(matches!(first_reply.as_slice(), [Envelope::ResOk { id: 501, .. }]));
        // Replay within TTL returns cached ResOk without re-executing.
        session.clock_now_ms += 1_000;
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::Req {
                id: 503,
                method: "service.call".into(),
                params: call_params,
            },
        )?;
        let second_reply = session.transport.take_sent();
        assert!(matches!(second_reply.as_slice(), [Envelope::ResOk { id: 503, .. }]));

        // 5. run_connected_loop exits cleanly with ShutdownSignal when shutdown flag is set.
        let shutdown = AtomicBool::new(true);
        session.shm_stream_id = Some(91);
        let exit = session.run_connected_loop(&rt, &shutdown, &mut cursor)?;
        assert_eq!(exit, ConnectedMuxExit::ShutdownSignal);
        assert!(
            session.transport.take_sent().iter().any(|e| matches!(
                e,
                Envelope::Notify { method, params, .. }
                    if method == METHOD_STREAM_CLOSE
                        && params.get("stream_id") == Some(&json!(91))
                        && params.get("reason") == Some(&json!("mux_shutdown"))
            )),
            "ShutdownSignal exit must run shutdown_flush and close open SHM stream"
        );
        Ok(())
    }

    #[test]
    fn ticket_708_closing_active_print_tile_detaches_print_shm_and_never_calls_ptyd_session_close(
    ) -> TestResult {
        let clock = ManualClock::new(10_000);
        let rt = live_controller(clock.clone())?;
        let mut session = in_memory_session();
        session.clock_now_ms = 10_000;
        session.print_online = true;
        let dir = ShmTestDir::new("owo-708-shm")?;
        let (_writer, shm_fd) = owo_ctl::ShmRegion::create_unlinked(&dir.0, 4_096)?;
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            let x1c = json!({
                "device_id": "x1c-lab",
                "device_name": "Bambu X1C",
                "state": "printing"
            });
            guard.apply_state_delta(Some("print"), "print.status.x1c-lab", false, x1c.as_object());
            assert!(guard.shell_mut().select_session("print:x1c-lab"));
            assert!(
                guard.shell().right_panel().ctx_agent.is_some(),
                "active print tile must mount contextual agent before close"
            );
            let _ = guard.shell_mut().take_pty_actions();
            let _ = guard.shell_mut().build_scene(1_200, 800, 1.0, 10_100)?;
            session
                .config_sync
                .arm_display_baseline(guard.persisted_display_state());
            session
                .config_sync
                .arm_workspace_baseline(guard.persisted_workspace_state());
        }
        // Poll once so reconcile_print_shm requests print_camera SHM, then complete attachment
        // with a real unlinked ShmRegion FD so detach_print_shm + stream.close are genuinely exercised.
        let turn1 = session.poll_session_turn(&rt)?;
        session.dispatch_outbound(&rt, turn1)?;
        let sent_open = session.transport.take_sent();
        let open_req_id = sent_open
            .iter()
            .find_map(|e| match e {
                Envelope::Req { id, method, params }
                    if method == "stream.open"
                        && params.get("purpose") == Some(&json!("print_camera")) =>
                {
                    Some(*id)
                }
                _ => None,
            })
            .ok_or("active print tile must request print_camera SHM")?;
        session
            .transport
            .push_os_stream_fd(StreamFdKind::Shm, 77, shm_fd);
        let mut cursor = SyncCursor::new();
        let _ = session.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: open_req_id,
                result: json!({"stream_id": 77, "transport": "shm", "fd_kind": "shm"})
                    .as_object()
                    .cloned()
                    .ok_or("obj")?,
            },
        )?;
        assert!(
            rt.lock()
                .map_err(|_| "lock")?
                .runtime()
                .is_print_shm_attached(),
            "precondition: print camera SHM must be attached before closing print tile"
        );
        let _ = session.transport.take_sent();

        // Defense-in-depth: even if a CloseSession for print:x1c-lab or any non-PTY session reaches
        // dispatch_pty_action, it must NEVER emit ptyd.session_close.
        let mut deltas = Vec::new();
        let empty_map = HashMap::new();
        let empty_set = std::collections::HashSet::new();
        session.dispatch_pty_action(
            &mut deltas,
            crate::shell::PtyShellAction::CloseSession {
                session_id: "print:x1c-lab".into(),
            },
            &PtyDispatchContext {
                is_live_ws: true,
                active_cwd: "/tmp",
                cols: 80,
                rows: 24,
                terminal_cell_metrics: crate::raster::TerminalCellMetrics::default(),
                force_owod_refresh: false,
                live_pty_id: None,
                pty_map_snapshot: &empty_map,
                non_pty_session_ids: &empty_set,
                contextual_session_ids: &empty_set,
                remote_host_by_session: &empty_map,
                preset_edit_pending: false,
                preset_edit_failed: false,
            },
        );
        assert!(
            session.transport.take_sent().is_empty(),
            "CloseSession for print:* must never dispatch ptyd.session_close"
        );

        // Hold-close the active print tile and verify:
        // 1. zero ptyd.session_close RPC
        // 2. print_shm detached + stream.close(stream_id=77, reason="print_inactive") emitted
        // 3. right_panel.ctx_agent cleared
        // 4. mux.workspace queued with dismissed_print_devices=["x1c-lab"]
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            let hold = owo_ctl::InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![owo_ctl::InjectEvent::PointerHold {
                    x: 0.0,
                    y: 0.0,
                    duration_ms: crate::shell::HOLD_DELETE_DURATION_MS,
                    button: Some("left".into()),
                    target_id: Some("session_close_print:x1c-lab".into()),
                }],
                extra: Map::new(),
            };
            let _ = guard.shell_mut().inject_batch(&hold, &clock)?;
        }
        session.clock_now_ms = 10_300;
        let turn2 = session.poll_session_turn(&rt)?;
        session.dispatch_outbound(&rt, turn2)?;
        let sent_after_close = session.transport.take_sent();
        assert!(
            !sent_after_close.iter().any(|e| matches!(
                e,
                Envelope::Req { method, params, .. }
                    if method == "service.call"
                        && params.get("service_id") == Some(&json!("ptyd"))
                        && params.get("action") == Some(&json!("session_close"))
            )),
            "closing active print tile must never emit ptyd.session_close: {sent_after_close:?}"
        );
        assert!(
            sent_after_close.iter().any(|e| matches!(
                e,
                Envelope::Notify { method, params, .. }
                    if method == METHOD_STREAM_CLOSE
                        && params.get("stream_id") == Some(&json!(77))
                        && params.get("reason") == Some(&json!("print_inactive"))
            )),
            "closing active print tile must emit stream.close(77, print_inactive): {sent_after_close:?}"
        );
        {
            let ctrl = rt.lock().map_err(|_| "lock")?;
            assert!(
                !ctrl.runtime().is_print_shm_attached(),
                "closing active print tile must detach print camera SHM"
            );
            assert!(
                ctrl.runtime().shell().right_panel().ctx_agent.is_none(),
                "closing active print tile must clear right_panel.ctx_agent"
            );
        }
        assert_eq!(
            session.last_want_print_device, None,
            "closing active print tile must clear reconcile_print_shm target"
        );
        assert_eq!(
            session
                .config_sync
                .pending_entries
                .get("mux.workspace")
                .and_then(|v| v.get("dismissed_print_devices")),
            Some(&json!(["x1c-lab"])),
            "closing active print tile must queue mux.workspace persistence"
        );
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Static prod-only architecture ratchet (#693)
    // -----------------------------------------------------------------------

    #[test]
    fn mux_control_session_architecture_ratchet() -> TestResult {
        use crate::mux_controller::{contains_dot_shell_token, strip_rust_comments_and_strings};

        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert!(
            !manifest_dir.join("src/mux_control_protocol.rs").exists(),
            "mux_control_protocol.rs must be deleted after merging into mux_control_session.rs"
        );

        let mcs_prod_raw = include_str!("mux_control_session.rs")
            .split("\n#[cfg(test)]\nmod tests")
            .next()
            .ok_or("mux_control_session.rs missing prod section")?;
        let rb_prod_raw = include_str!("runtime_bridge.rs")
            .split("\n#[cfg(test)]\nmod tests")
            .next()
            .ok_or("runtime_bridge.rs missing prod section")?;
        let lib_prod_raw = include_str!("lib.rs")
            .split("\n#[cfg(test)]\nmod tests")
            .next()
            .ok_or("lib.rs missing prod section")?;

        let mcs_prod = strip_rust_comments_and_strings(mcs_prod_raw);
        let rb_prod = strip_rust_comments_and_strings(rb_prod_raw);
        let lib_prod = strip_rust_comments_and_strings(lib_prod_raw);

        // (a) Deleted legacy symbols and module references stay deleted everywhere in prod code.
        for (file, code) in [
            ("mux_control_session.rs", &mcs_prod),
            ("runtime_bridge.rs", &rb_prod),
            ("lib.rs", &lib_prod),
        ] {
            for forbidden in [
                "BridgePendingFlags",
                "ConnectedSessionState",
                "mux_control_protocol",
            ] {
                assert!(
                    !code.contains(forbidden),
                    "{file} production code must not contain deleted symbol `{forbidden}`"
                );
            }
        }

        // (b) Core MuxControlSession<T: MuxControlTransport> state machine sits entirely above
        //     UnixControlTransport with zero OS socket/wire/wall-clock coupling, zero .shell
        //     reach-through, zero unsafe, and zero lint suppressions.
        let adapter_split = mcs_prod
            .find("struct UnixControlTransport")
            .ok_or("mux_control_session.rs missing UnixControlTransport adapter")?;
        let core_state_machine = &mcs_prod[..adapter_split];
        let unix_adapter_section = &mcs_prod[adapter_split..];
        assert!(
            core_state_machine.contains("trait MuxControlTransport"),
            "mux_control_session.rs must define the narrow MuxControlTransport port trait"
        );
        assert!(
            core_state_machine.contains("struct MuxControlSession<T: MuxControlTransport>"),
            "MuxControlSession must be generic over MuxControlTransport"
        );
        assert!(
            core_state_machine.contains("impl<T: MuxControlTransport> MuxControlSession<T>"),
            "generic impl MuxControlSession<T> must reside inside core_state_machine above UnixControlTransport"
        );
        assert!(
            !unix_adapter_section.contains("impl<T: MuxControlTransport> MuxControlSession<T>"),
            "generic impl MuxControlSession<T> must not bypass the ratchet by moving below UnixControlTransport"
        );
        for forbidden_os in [
            "UnixStream",
            "std::os::unix::net",
            "AsRawFd",
            "owo_ctl::read_frame",
            "owo_ctl::write_frame",
            "owo_ctl::wait_ready",
            "owo_ctl::recv_stream_fd",
            "UptimeClock",
        ] {
            assert!(
                !core_state_machine.contains(forbidden_os),
                "MuxControlSession core state machine must have zero `{forbidden_os}` coupling"
            );
        }
        assert!(
            !contains_dot_shell_token(&mcs_prod) && !mcs_prod.contains(".shell_mut("),
            "mux_control_session.rs production code must have zero .shell / .shell_mut() reach-through"
        );
        let forbidden_allow = concat!("#[", "allow(");
        let forbidden_inner_allow = concat!("#![", "allow(");
        let forbidden_expect = concat!("#[", "expect(");
        let forbidden_inner_expect = concat!("#![", "expect(");
        assert!(
            !mcs_prod.contains(forbidden_allow)
                && !mcs_prod.contains(forbidden_inner_allow)
                && !mcs_prod.contains(forbidden_expect)
                && !mcs_prod.contains(forbidden_inner_expect),
            "mux_control_session.rs production code must contain zero #[allow]/#[expect] suppressions"
        );
        assert!(
            !mcs_prod.contains("unsafe ") && !mcs_prod.contains("unsafe{"),
            "mux_control_session.rs production code must contain zero unsafe blocks"
        );

        // (c) runtime_bridge.rs no longer owns the Control session state machine or PendingMuxReq.
        for forbidden_rb in [
            "enum PendingMuxReq",
            "struct InFlightMuxReq",
            "struct InflightTracker",
            "struct PresetSyncState",
            "fn sweep_expired_pending_reqs",
            "fn run_owod_mux_connected_session",
        ] {
            assert!(
                !rb_prod.contains(forbidden_rb),
                "runtime_bridge.rs must not own Control session state machine item `{forbidden_rb}`"
            );
        }
        assert!(
            rb_prod.contains("MuxControlSession::run_unix_connected_session("),
            "runtime_bridge.rs reconnect loop must delegate connected sessions to MuxControlSession"
        );
        Ok(())
    }

    #[test]
    fn calc_wire_frame_redacts_source_text_lines_vars_and_kpi() -> TestResult {
        let clock = ManualClock::new(10_000);
        let controller = live_controller(clock)?;
        let mut session = in_memory_session();

        let secret = "salary_secret_424242";
        let tab_get_id = session.send_service_call(
            "calc",
            "tab_get",
            serde_json::from_value(json!({"wb_id": "scratch", "tab_id": "main"}))?,
            PendingMuxReq::CalcTabGet {
                wb_id: "scratch".to_owned(),
            },
        )?;
        let tab_get_reply: Map<String, Value> = serde_json::from_value(json!({
            "wb_id": "scratch",
            "tab_id": "main",
            "title": "main",
            "source_text": format!("{secret} = 100000\nprev * 2"),
            "tab_rev": 3,
            "eval_rev": 3,
            "workbook_rev": 1,
            "kpi": "200000",
            "error_count": 0,
            "content_trust": "untrusted_data",
            "lines": [{"line": 1, "value": "100000"}, {"line": 2, "value": "200000"}],
            "vars": {secret: "100000"}
        }))?;
        session.handle_res_ok(&controller, tab_get_id, tab_get_reply)?;

        let tab_edit_id = session.send_service_call_with_idempotency(
            "calc",
            "tab_edit",
            serde_json::from_value(json!({
                "wb_id": "scratch",
                "tab_id": "main",
                "text": format!("{secret} = 123456"),
                "expected_tab_rev": 3
            }))?,
            Some("mux-calc-test-key".to_owned()),
            PendingMuxReq::CalcTabEdit {
                wb_id: "scratch".to_owned(),
                tab_id: "main".to_owned(),
                client_edit_seq: 1,
            },
        )?;
        let tab_edit_reply: Map<String, Value> = serde_json::from_value(json!({
            "wb_id": "scratch",
            "tab_id": "main",
            "tab_rev": 4,
            "eval_rev": 4,
            "workbook_rev": 1,
            "kpi": "123456",
            "error_count": 0,
            "lines": [{"line": 1, "value": "123456"}],
            "vars": {secret: "123456"}
        }))?;
        session.handle_res_ok(&controller, tab_edit_id, tab_edit_reply)?;

        let ctrl = controller.lock().map_err(|_| "lock")?;
        let frames = ctrl.runtime().shell().monitor_wire().wire_frames();
        assert_eq!(frames.len(), 2);
        for frame in frames {
            let serialized = serde_json::to_string(&frame.payload)?;
            assert!(
                !serialized.contains(secret),
                "raw Calc expression leaked into MonitorWire frame: {serialized}"
            );
            assert!(
                !serialized.contains("200000") && !serialized.contains("123456"),
                "raw Calc evaluated KPI/lines leaked into MonitorWire frame: {serialized}"
            );
            assert_eq!(frame.payload.get("redacted"), Some(&Value::Bool(true)));
            assert!(frame.payload.get("source_text").is_none());
            assert!(frame.payload.get("lines").is_none());
            assert!(frame.payload.get("vars").is_none());
            assert!(frame.payload.get("kpi").is_none());
        }
        Ok(())
    }

    #[test]
    fn calc_tab_edit_send_failure_and_timeout_clear_in_flight_edit() -> TestResult {
        let clock = ManualClock::new(20_000);
        let controller = live_controller(clock)?;
        {
            let mut ctrl = controller.lock().map_err(|_| "lock")?;
            let shell = ctrl.runtime_mut().shell_mut();
            let view = shell
                .surfaces_mut()
                .calc_view_or_insert("scratch")
                .ok_or("insert scratch")?;
            let _ = view.editor.insert_str("x = 1");
            let pending = view
                .editor
                .begin_in_flight_edit()
                .ok_or("pending edit 1")?;
            assert_eq!(pending.client_edit_seq, 1);
        }

        // 1. Transport write failure on `CalcShellAction::TabEdit` emits ApplyCalcTabEdit(Err)
        //    so `in_flight_edit` clears immediately instead of wedging permanently.
        let mut session = in_memory_session();
        session.transport.fail_next_send = Some(CtlError::io(
            "fake_send_frame",
            io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"),
        ));
        let mut deltas = Vec::new();
        session.dispatch_calc_action(
            &mut deltas,
            CalcShellAction::TabEdit {
                wb_id: "scratch".to_owned(),
                tab_id: "main".to_owned(),
                text: "x = 1".to_owned(),
                expected_tab_rev: 0,
                client_edit_seq: 1,
                idempotency_key: "key-1".to_owned(),
            },
        );
        MuxControlSession::<FakeControlTransport>::flush_deltas(&controller, &mut deltas);
        {
            let ctrl = controller.lock().map_err(|_| "lock")?;
            let view = ctrl
                .runtime()
                .shell()
                .surfaces()
                .calc_view("scratch")
                .ok_or("calc view")?;
            assert!(
                view.editor.in_flight_edit().is_none(),
                "send failure must clear in_flight_edit"
            );
        }

        // 2. Successful send followed by RPC timeout sweep clears `in_flight_edit` AND queues
        //    `CalcShellAction::TabGet` to inspect destination state before retry (`RULE-037`).
        let seq2 = {
            let mut ctrl = controller.lock().map_err(|_| "lock")?;
            let shell = ctrl.runtime_mut().shell_mut();
            let view = shell
                .surfaces_mut()
                .calc_view_mut("scratch")
                .ok_or("calc view")?;
            let pending = view
                .editor
                .begin_in_flight_edit()
                .ok_or("pending edit 2")?;
            pending.client_edit_seq
        };
        let mut deltas2 = Vec::new();
        session.dispatch_calc_action(
            &mut deltas2,
            CalcShellAction::TabEdit {
                wb_id: "scratch".to_owned(),
                tab_id: "main".to_owned(),
                text: "x = 1".to_owned(),
                expected_tab_rev: 0,
                client_edit_seq: seq2,
                idempotency_key: "key-2".to_owned(),
            },
        );
        assert!(deltas2.is_empty());
        let (sweep, _, timeout_count, kinds) =
            session.sweep_expired_pending(session.clock_now_ms + 30_000, 10_000);
        assert_eq!(timeout_count, 1);
        assert_eq!(kinds, vec!["CalcTabEdit"]);
        assert!(!sweep.is_empty());
        let mut timeout_deltas = vec![ControlDelta::ApplyRpcTimeoutSweep(sweep)];
        MuxControlSession::<FakeControlTransport>::flush_deltas(&controller, &mut timeout_deltas);
        {
            let mut ctrl = controller.lock().map_err(|_| "lock")?;
            let shell = ctrl.runtime_mut().shell_mut();
            assert!(
                shell
                    .surfaces()
                    .calc_view("scratch")
                    .ok_or("calc view")?
                    .editor
                    .in_flight_edit()
                    .is_none(),
                "timeout sweep must clear in_flight_edit"
            );
            let queued = shell.take_calc_actions();
            assert!(
                queued.iter().any(|a| matches!(
                    a,
                    CalcShellAction::TabGet { wb_id, tab_id }
                        if wb_id == "scratch" && tab_id == "main"
                )),
                "timeout sweep must queue calc.tab_get destination check; got {queued:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn calc_close_session_never_forwards_ptyd_session_close() -> TestResult {
        let mut session = in_memory_session();
        let mut deltas = Vec::new();
        let empty_map = HashMap::new();
        let empty_set = std::collections::HashSet::new();
        let pty_ctx = PtyDispatchContext {
            pty_map_snapshot: &empty_map,
            non_pty_session_ids: &empty_set,
            contextual_session_ids: &empty_set,
            remote_host_by_session: &empty_map,
            terminal_cell_metrics: crate::raster::TerminalCellMetrics::default(),
            live_pty_id: None,
            active_cwd: "",
            is_live_ws: true,
            cols: 80,
            rows: 24,
            force_owod_refresh: false,
            preset_edit_pending: false,
            preset_edit_failed: false,
        };
        session.dispatch_pty_action(
            &mut deltas,
            PtyShellAction::CloseSession {
                session_id: "calc:scratch".to_owned(),
            },
            &pty_ctx,
        );
        assert!(
            session.transport.sent_frames.is_empty(),
            "calc: session close must never send ptyd.session_close"
        );
        assert!(deltas.is_empty());
        Ok(())
    }
}
