//! OwO Mux control-plane wire codec, `owod` request builders, `SCM_RIGHTS` stream-open draining,
//! and pending-request timeout tracker.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use owo_ctl::{
    recv_stream_fd, write_frame, ArtifactRef, CtlError, Envelope, EventEmitParams,
    ReconnectMachine, StreamCloseParams, StreamFdKind, StreamOpenParams, StreamTransport,
    METHOD_STREAM_CLOSE,
};
use serde_json::{json, Map, Value};

use crate::monitor_wire::MuxTccProbeEntry;
use crate::raster::{TerminalCellMetrics, terminal_pixel_dims_with_metrics};
use crate::runtime_bridge::MUX_SERVICE_ID;
use crate::shell::{AuthShellAction, BuddyShellAction, MuxBuddyEvent};

/// Pending RPC timeout expressed as monotonic milliseconds from [`crate::clock::Clock`].
pub(crate) const PENDING_RPC_TIMEOUT_MS: u64 = 15_000;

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
    RequestPermission {
        service_id: String,
        permission: String,
    },
    AuthPermList,
    AuthPermReport,
    AuthPermAudit,
    /// Explicit `⌘R` / Right Panel CTA DR audit that re-queues workspace refresh when verified stable.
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

pub(crate) struct InFlightMuxReq {
    pub(crate) kind: PendingMuxReq,
    pub(crate) method: String,
    pub(crate) dst: String,
    pub(crate) sent_at_ms: u64,
    pub(crate) req_bytes: usize,
}

#[derive(Default)]
pub(crate) struct BridgePendingFlags {
    pub(crate) log_sub_pending: bool,
    pub(crate) log_sub_retry_after: Option<u64>,
    pub(crate) shm_pending: bool,
    pub(crate) shm_retry_after: Option<u64>,
    pub(crate) print_shm_pending: bool,
    pub(crate) pty_bootstrap_pending: bool,
    pub(crate) pty_retry_after: Option<u64>,
    pub(crate) pty_list_pending: bool,
    pub(crate) pty_folder_list_pending: bool,
    pub(crate) box_status_pending: bool,
    pub(crate) health_pending: bool,
    pub(crate) auth_pending: bool,
    pub(crate) workspace_pending: bool,
    pub(crate) artifact_list_pending: bool,
    pub(crate) artifact_list_retry_after: Option<u64>,
    pub(crate) in_flight_set_cwds: HashMap<String, String>,
    pub(crate) speak_pending: bool,
    pub(crate) preset_sync_pending: bool,
    pub(crate) preset_edit_in_flight: bool,
    pub(crate) agent_sync_pending: bool,
    pub(crate) agent_sync_retry_after: Option<u64>,
    pub(crate) buddy_start_in_flight: bool,
    /// True while an explicit `⌘R` / CTA `auth.perm_audit` call is in flight.
    pub(crate) cmd_r_audit_pending: bool,
}

pub(crate) struct ExpiredPendingSweep {
    pub(crate) buddy_asks: Vec<u64>,
    pub(crate) helper_approvals: Vec<String>,
    pub(crate) shm_timeout_err: Option<String>,
    pub(crate) print_shm_timeout: Option<(String, String)>,
    pub(crate) preset_sync: Option<bool>,
    pub(crate) workspace_timeouts: Vec<(String, bool)>,
    pub(crate) timeout_count: u64,
    pub(crate) timed_out_kinds: Vec<&'static str>,
}

pub(crate) fn sweep_expired_pending_reqs(
    pending: &mut HashMap<u64, InFlightMuxReq>,
    flags: &mut BridgePendingFlags,
    shm_backoff: &mut ReconnectMachine,
    now_ms: u64,
    timeout_ms: u64,
) -> ExpiredPendingSweep {
    let expired_ids: Vec<u64> = pending
        .iter()
        .filter_map(|(&id, req)| {
            (now_ms.saturating_sub(req.sent_at_ms) >= timeout_ms).then_some(id)
        })
        .collect();
    let mut expired_buddy_asks = Vec::new();
    let mut expired_helper_approvals = Vec::new();
    let mut shm_timeout_err = None;
    let mut print_shm_timeout = None;
    let mut expired_preset_sync = None;
    let mut workspace_timeouts = Vec::new();
    let mut timeout_count = 0_u64;
    let mut timed_out_kinds = Vec::new();
    for id in expired_ids {
        let Some(req) = pending.remove(&id) else {
            continue;
        };
        let elapsed_ms = now_ms.saturating_sub(req.sent_at_ms);
        timeout_count = timeout_count.saturating_add(1);
        timed_out_kinds.push(pending_mux_req_kind_name(&req.kind));
        eprintln!(
            "owo-mux RPC '{}' (id={id}, dst={}) timed out after {elapsed_ms}ms",
            req.method, req.dst
        );
        match req.kind {
            PendingMuxReq::LogSubscribe | PendingMuxReq::LogUnsubscribe => {
                flags.log_sub_pending = false;
                flags.log_sub_retry_after = Some(now_ms.saturating_add(2_000));
            }
            PendingMuxReq::StreamOpenBuddyShm => {
                flags.shm_pending = false;
                let delay = shm_backoff.on_failure();
                flags.shm_retry_after = Some(
                    now_ms.saturating_add(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)),
                );
                shm_timeout_err = Some(format!(
                    "stream.open for buddy SHM timed out after {elapsed_ms}ms"
                ));
            }
            PendingMuxReq::StreamOpenPrintShm { device_id } => {
                flags.print_shm_pending = false;
                print_shm_timeout = Some((
                    device_id,
                    format!("stream.open for print SHM timed out after {elapsed_ms}ms"),
                ));
            }
            PendingMuxReq::ServiceHealth => flags.health_pending = false,
            PendingMuxReq::Workspace {
                cwd, is_refresh, ..
            } => {
                flags.workspace_pending = false;
                workspace_timeouts.push((cwd, is_refresh));
            }
            PendingMuxReq::ArtifactList { .. } => {
                flags.artifact_list_pending = false;
                flags.artifact_list_retry_after = Some(now_ms.saturating_add(2_000));
            }
            PendingMuxReq::PtySessionSetCwd { session, cwd } => {
                if flags
                    .in_flight_set_cwds
                    .get(&session)
                    .is_some_and(|v| v == &cwd)
                {
                    flags.in_flight_set_cwds.remove(&session);
                }
            }
            PendingMuxReq::AuthList => flags.auth_pending = false,
            PendingMuxReq::SpeakDictationList => flags.speak_pending = false,
            PendingMuxReq::PtyFolderList => flags.pty_folder_list_pending = false,
            PendingMuxReq::PtySessionList { .. } => {
                flags.pty_list_pending = false;
                flags.pty_bootstrap_pending = false;
                flags.pty_retry_after = Some(now_ms.saturating_add(2_000));
            }
            PendingMuxReq::PtyBoxStatus => flags.box_status_pending = false,
            PendingMuxReq::PtySessionCreate { .. }
            | PendingMuxReq::PtyContextualCreate { .. }
            | PendingMuxReq::PtyContextualList
            | PendingMuxReq::PtyContextualPromote { .. }
            | PendingMuxReq::PtyStreamOpen { .. }
            | PendingMuxReq::PtyReconnect { .. } => {
                flags.pty_bootstrap_pending = false;
                flags.pty_retry_after = Some(now_ms.saturating_add(2_000));
            }
            PendingMuxReq::BuddyAsk { request_id } => {
                expired_buddy_asks.push(request_id);
            }
            PendingMuxReq::HelperApprove { approval_id, .. } => {
                expired_helper_approvals.push(approval_id);
            }
            PendingMuxReq::PtyPresetSync { is_edit } => {
                flags.preset_sync_pending = false;
                flags.preset_edit_in_flight = false;
                expired_preset_sync = Some(is_edit);
            }
            PendingMuxReq::PtyAgentSync => {
                flags.agent_sync_pending = false;
                flags.agent_sync_retry_after = Some(now_ms.saturating_add(5_000));
            }
            PendingMuxReq::AuthPermAuditForCmdR { .. } => {
                flags.cmd_r_audit_pending = false;
            }
            PendingMuxReq::ServiceStart { ref service_id } if service_id == "buddy" => {
                flags.buddy_start_in_flight = false;
            }
            PendingMuxReq::ConfigGet { .. }
            | PendingMuxReq::ConfigSchema
            | PendingMuxReq::ComponentList
            | PendingMuxReq::ServiceDiscover
            | PendingMuxReq::AuthSwitch
            | PendingMuxReq::AuthSwitchConfirm
            | PendingMuxReq::AuthLogin
            | PendingMuxReq::AuthLogout
            | PendingMuxReq::AuthProbe
            | PendingMuxReq::BuddyAction
            | PendingMuxReq::PtyBoxWake
            | PendingMuxReq::PtySessionResize
            | PendingMuxReq::PtySessionRename
            | PendingMuxReq::PtySessionMove
            | PendingMuxReq::PtySessionClose
            | PendingMuxReq::PtySessionSend
            | PendingMuxReq::PtyFolderCreate
            | PendingMuxReq::PtyFolderRename
            | PendingMuxReq::PtyFolderDelete
            | PendingMuxReq::PtyFilePush { .. }
            | PendingMuxReq::ArtifactOpen { .. }
            | PendingMuxReq::PtyArtifactPull { .. }
            | PendingMuxReq::PluginLaunch { .. }
            | PendingMuxReq::ExternalAppClose
            | PendingMuxReq::ServiceStart { .. }
            | PendingMuxReq::ServiceStopForRestart { .. }
            | PendingMuxReq::UpdaterCheck
            | PendingMuxReq::SpeakAction { .. }
            | PendingMuxReq::RequestPermission { .. }
            | PendingMuxReq::AuthPermList
            | PendingMuxReq::AuthPermReport
            | PendingMuxReq::AuthPermAudit
            | PendingMuxReq::AuthPermAuditForUnlock { .. }
            | PendingMuxReq::AuthPermGuide { .. }
            | PendingMuxReq::StateWatchResync => {
                flags.auth_pending = false;
                flags.speak_pending = false;
                flags.health_pending = false;
            }
        }
    }
    ExpiredPendingSweep {
        buddy_asks: expired_buddy_asks,
        helper_approvals: expired_helper_approvals,
        shm_timeout_err,
        print_shm_timeout,
        preset_sync: expired_preset_sync,
        workspace_timeouts,
        timeout_count,
        timed_out_kinds,
    }
}

pub(crate) fn pending_mux_req_kind_name(kind: &PendingMuxReq) -> &'static str {
    match kind {
        PendingMuxReq::ConfigGet { .. } => "ConfigGet",
        PendingMuxReq::ConfigSchema => "ConfigSchema",
        PendingMuxReq::ComponentList => "ComponentList",
        PendingMuxReq::ServiceDiscover => "ServiceDiscover",
        PendingMuxReq::LogSubscribe => "LogSubscribe",
        PendingMuxReq::LogUnsubscribe => "LogUnsubscribe",
        PendingMuxReq::ServiceHealth => "ServiceHealth",
        PendingMuxReq::AuthList => "AuthList",
        PendingMuxReq::Workspace { .. } => "Workspace",
        PendingMuxReq::AuthSwitch => "AuthSwitch",
        PendingMuxReq::AuthSwitchConfirm => "AuthSwitchConfirm",
        PendingMuxReq::AuthLogin => "AuthLogin",
        PendingMuxReq::AuthLogout => "AuthLogout",
        PendingMuxReq::AuthProbe => "AuthProbe",
        PendingMuxReq::BuddyAction => "BuddyAction",
        PendingMuxReq::BuddyAsk { .. } => "BuddyAsk",
        PendingMuxReq::HelperApprove { .. } => "HelperApprove",
        PendingMuxReq::SpeakDictationList => "SpeakDictationList",
        PendingMuxReq::PtySessionList { .. } => "PtySessionList",
        PendingMuxReq::PtyFolderList => "PtyFolderList",
        PendingMuxReq::PtyBoxStatus => "PtyBoxStatus",
        PendingMuxReq::PtyBoxWake => "PtyBoxWake",
        PendingMuxReq::StreamOpenBuddyShm => "StreamOpenBuddyShm",
        PendingMuxReq::StreamOpenPrintShm { .. } => "StreamOpenPrintShm",
        PendingMuxReq::PtySessionCreate { .. } => "PtySessionCreate",
        PendingMuxReq::PtyContextualCreate { .. } => "PtyContextualCreate",
        PendingMuxReq::PtyContextualList => "PtyContextualList",
        PendingMuxReq::PtyContextualPromote { .. } => "PtyContextualPromote",
        PendingMuxReq::PtyStreamOpen { .. } => "PtyStreamOpen",
        PendingMuxReq::PtySessionResize => "PtySessionResize",
        PendingMuxReq::PtySessionRename => "PtySessionRename",
        PendingMuxReq::PtySessionMove => "PtySessionMove",
        PendingMuxReq::PtySessionSetCwd { .. } => "PtySessionSetCwd",
        PendingMuxReq::PtySessionClose => "PtySessionClose",
        PendingMuxReq::PtySessionSend => "PtySessionSend",
        PendingMuxReq::PtyFolderCreate => "PtyFolderCreate",
        PendingMuxReq::PtyFolderRename => "PtyFolderRename",
        PendingMuxReq::PtyFolderDelete => "PtyFolderDelete",
        PendingMuxReq::PtyReconnect { .. } => "PtyReconnect",
        PendingMuxReq::PtyFilePush { .. } => "PtyFilePush",
        PendingMuxReq::ArtifactList { .. } => "ArtifactList",
        PendingMuxReq::ArtifactOpen { .. } => "ArtifactOpen",
        PendingMuxReq::PtyArtifactPull { .. } => "PtyArtifactPull",
        PendingMuxReq::PtyPresetSync { .. } => "PtyPresetSync",
        PendingMuxReq::PtyAgentSync => "PtyAgentSync",
        PendingMuxReq::PluginLaunch { .. } => "PluginLaunch",
        PendingMuxReq::ExternalAppClose => "ExternalAppClose",
        PendingMuxReq::ServiceStart { .. } => "ServiceStart",
        PendingMuxReq::ServiceStopForRestart { .. } => "ServiceStopForRestart",
        PendingMuxReq::UpdaterCheck => "UpdaterCheck",
        PendingMuxReq::SpeakAction { .. } => "SpeakAction",
        PendingMuxReq::RequestPermission { .. } => "RequestPermission",
        PendingMuxReq::AuthPermList => "AuthPermList",
        PendingMuxReq::AuthPermReport => "AuthPermReport",
        PendingMuxReq::AuthPermAudit => "AuthPermAudit",
        PendingMuxReq::AuthPermAuditForCmdR { .. } => "AuthPermAuditForCmdR",
        PendingMuxReq::AuthPermAuditForUnlock { .. } => "AuthPermAuditForUnlock",
        PendingMuxReq::AuthPermGuide { .. } => "AuthPermGuide",
        PendingMuxReq::StateWatchResync => "StateWatchResync",
    }
}

pub(crate) fn send_stream_close<W: io::Write>(
    stream: &mut W,
    max_frame_bytes: usize,
    stream_id: u32,
    reason: &str,
) {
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
            if let Err(err) = write_frame(stream, &env, max_frame_bytes) {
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

/// Drains a delayed `SCM_RIGHTS` FD from a `stream.open` `ResOk` that arrived after the request
/// was already evicted by [`sweep_expired_pending_reqs`], preventing frame desynchronization and
/// releasing the `owod` stream quota slot via `stream.close`.
pub(crate) fn drain_late_stream_open_reply(
    stream: &mut UnixStream,
    max_frame_bytes: usize,
    result: &Map<String, Value>,
) {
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
    let mut tag = [0u8; 4];
    match recv_stream_fd(stream.as_raw_fd(), &mut tag, fd_kind) {
        Ok((_, fd)) => drop(fd),
        Err(err) => {
            eprintln!("owo-mux late stream.open(stream_id={sid}) recv_stream_fd failed: {err}");
        }
    }
    send_stream_close(stream, max_frame_bytes, sid, "late_timeout");
}

// Why: mux control-writer context is four args (stream, next_req_id, pending, max_frame_bytes) plus request fields and now_ms.
#[allow(clippy::too_many_arguments)]
pub(crate) fn send_req<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    method: &str,
    mut params: Map<String, Value>,
    kind: PendingMuxReq,
    now_ms: u64,
) -> Result<(), CtlError> {
    let id = *next_req_id;
    *next_req_id = next_req_id.saturating_add(2);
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
    write_frame(stream, &env, max_frame_bytes)?;
    pending.insert(
        id,
        InFlightMuxReq {
            kind,
            method: method.to_owned(),
            dst,
            sent_at_ms: now_ms,
            req_bytes,
        },
    );
    Ok(())
}

pub(crate) fn send_config_get<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    now_ms: u64,
) -> Result<(), CtlError> {
    send_config_get_with_reset(stream, next_req_id, pending, max_frame_bytes, false, now_ms)
}

pub(crate) fn send_config_get_with_reset<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    reset_omitted: bool,
    now_ms: u64,
) -> Result<(), CtlError> {
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "config.get",
        Map::new(),
        PendingMuxReq::ConfigGet { reset_omitted },
        now_ms,
    )
}

pub(crate) fn send_service_start<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    service_id: &str,
    now_ms: u64,
) -> Result<(), CtlError> {
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String(service_id.to_owned()));
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.start",
        params,
        PendingMuxReq::ServiceStart {
            service_id: service_id.to_owned(),
        },
        now_ms,
    )
}

pub(crate) struct ShmStreamSpec<'a> {
    pub(crate) service_id: &'a str,
    pub(crate) purpose: &'a str,
    pub(crate) max_bytes: u32,
    pub(crate) extra: Map<String, Value>,
    pub(crate) kind: PendingMuxReq,
}

pub(crate) fn request_shm_stream<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    spec: ShmStreamSpec<'_>,
    pending_flag: &mut bool,
    now_ms: u64,
) -> Result<(), CtlError> {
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
    *pending_flag = true;
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "stream.open",
        map,
        spec.kind,
        now_ms,
    )
}

/// Validates a `stream.open` `ResOk` for an SHM stream, drains its `SCM_RIGHTS` FD (and drains
/// any unexpected `transport == "fd"` descriptor so socket framing never desyncs), and checks
/// the 4-byte BE `stream_id` tag (`stream_id >= 1`, `fd_kind` absent or `"shm"`).
pub(crate) fn recv_shm_stream_open_fd(
    stream_fd: RawFd,
    result: &Map<String, Value>,
) -> Result<(u32, OwnedFd), (Option<u32>, String)> {
    let transport = result.get("transport").and_then(Value::as_str);
    let stream_id = result
        .get("stream_id")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    let close_sid = stream_id.filter(|&id| id > 0);
    if transport != Some("shm") {
        if transport == Some("fd") && stream_id.is_some() {
            let mut drain_tag = [0u8; 4];
            let _ = recv_stream_fd(stream_fd, &mut drain_tag, StreamFdKind::Socket);
        }
        return Err((
            close_sid,
            format!("unexpected transport {transport:?} (expected \"shm\")"),
        ));
    }
    let Some(raw_sid) = stream_id else {
        return Err((
            None,
            "missing or invalid stream_id in stream.open response".to_owned(),
        ));
    };
    let mut tag = [0u8; 4];
    let (n, fd) = match recv_stream_fd(stream_fd, &mut tag, StreamFdKind::Shm) {
        Ok(pair) => pair,
        Err(err) => {
            return Err((
                close_sid,
                format!("recv_stream_fd(stream_id={raw_sid}) failed: {err}"),
            ));
        }
    };
    if raw_sid == 0 {
        return Err((
            None,
            "stream.open response stream_id must be >= 1".to_owned(),
        ));
    }
    if let Some(kind) = result.get("fd_kind").and_then(Value::as_str) {
        if kind != "shm" {
            return Err((
                Some(raw_sid),
                format!("unexpected fd_kind {kind:?} (expected \"shm\")"),
            ));
        }
    }
    let got_tag = u32::from_be_bytes(tag);
    if n != 4 || got_tag != raw_sid {
        return Err((
            Some(raw_sid),
            format!(
                "SCM_RIGHTS tag mismatch for stream_id={raw_sid}: read {n} bytes (tag={got_tag})"
            ),
        ));
    }
    Ok((raw_sid, fd))
}

fn default_user_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|s| s.starts_with('/') && Path::new(s).is_file())
        .unwrap_or_else(|| "/bin/zsh".to_owned())
}

pub(crate) struct PtyCreateSpec<'a> {
    pub(crate) preset_id: Option<&'a str>,
    pub(crate) ui_session_id: &'a str,
    pub(crate) session_id: Option<&'a str>,
    pub(crate) is_auto_bootstrap: bool,
    pub(crate) title: &'a str,
    pub(crate) folder_id: Option<&'a str>,
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    pub(crate) cwd: Option<&'a str>,
    pub(crate) host_id: Option<&'a str>,
    pub(crate) transport: Option<&'a str>,
    pub(crate) ssh_target: Option<&'a str>,
    pub(crate) agent: Option<&'a str>,
    pub(crate) program: Option<&'a str>,
    pub(crate) args: &'a [String],
}

pub(crate) fn send_pty_session_create_args<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    args: Map<String, Value>,
    kind: PendingMuxReq,
    now_ms: u64,
) -> Result<(), CtlError> {
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("session_create".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        kind,
        now_ms,
    )
}

pub(crate) fn request_pty_session_create<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    spec: PtyCreateSpec<'_>,
    now_ms: u64,
) -> Result<(), CtlError> {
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

    send_pty_session_create_args(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        args,
        PendingMuxReq::PtySessionCreate {
            ui_session_id: spec.ui_session_id.to_owned(),
            is_auto_bootstrap: spec.is_auto_bootstrap,
            retry_args,
        },
        now_ms,
    )
}

// Why: mux control-writer context is four args (stream, next_req_id, pending, max_frame_bytes) plus request fields and now_ms.
#[allow(clippy::too_many_arguments)]
pub(crate) fn request_service_call<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    service_id: &str,
    action: &str,
    arguments: Map<String, Value>,
    kind: PendingMuxReq,
    now_ms: u64,
) -> Result<(), CtlError> {
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String(service_id.to_owned()));
    params.insert("action".into(), Value::String(action.to_owned()));
    params.insert("arguments".into(), Value::Object(arguments));
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        kind,
        now_ms,
    )
}

// Why: mux control-writer context is four args (stream, next_req_id, pending, max_frame_bytes) plus request fields and now_ms.
#[allow(clippy::too_many_arguments)]
pub(crate) fn send_auth_perm_call<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    action: &str,
    arguments: Value,
    kind: PendingMuxReq,
    now_ms: u64,
) -> Result<(), CtlError> {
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
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        kind,
        now_ms,
    )
}

pub(crate) fn send_mux_perm_report<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    entries: Vec<MuxTccProbeEntry>,
    now_ms: u64,
) -> Result<(), CtlError> {
    let perms_json: Vec<Value> = entries
        .into_iter()
        .map(|e| json!({ "permission": e.permission, "status": e.status }))
        .collect();
    send_auth_perm_call(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "perm_report",
        json!({
            "host_id": "local",
            "bundle_id": "dev.owo.mux",
            "permissions": perms_json,
        }),
        PendingMuxReq::AuthPermReport,
        now_ms,
    )
}

pub(crate) fn request_plugin_launch<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    service_id: &str,
    action: Option<&str>,
    now_ms: u64,
) -> Result<(), CtlError> {
    if let Some(act) = action.filter(|s| !s.trim().is_empty()) {
        request_service_call_empty(
            stream,
            next_req_id,
            pending,
            max_frame_bytes,
            service_id,
            act,
            PendingMuxReq::PluginLaunch {
                service_id: service_id.to_owned(),
            },
            now_ms,
        )
    } else {
        let mut params = Map::new();
        params.insert("service_id".into(), Value::String(service_id.to_owned()));
        send_req(
            stream,
            next_req_id,
            pending,
            max_frame_bytes,
            "service.start",
            params,
            PendingMuxReq::PluginLaunch {
                service_id: service_id.to_owned(),
            },
            now_ms,
        )
    }
}

pub(crate) fn request_external_app_close<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    service_id: &str,
    now_ms: u64,
) -> Result<(), CtlError> {
    request_service_call_empty(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        service_id,
        "close",
        PendingMuxReq::ExternalAppClose,
        now_ms,
    )
}

/// Publishes a `mux`-owned `StateTable` entry (such as `mux.stage`) via one-way
/// `Envelope::Notify { method: "state.publish", ... }`.
pub(crate) fn publish_mux_state<W: io::Write>(
    stream: &mut W,
    max_frame_bytes: usize,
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
    write_frame(stream, &env, max_frame_bytes)
}

// Why: mux control-writer context is four args (stream, next_req_id, pending, max_frame_bytes) plus request fields and now_ms.
#[allow(clippy::too_many_arguments)]
pub(crate) fn request_service_call_empty<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    service_id: &str,
    action: &str,
    kind: PendingMuxReq,
    now_ms: u64,
) -> Result<(), CtlError> {
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String(service_id.to_owned()));
    params.insert("action".into(), Value::String(action.to_owned()));
    params.insert("arguments".into(), Value::Object(Map::new()));
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        kind,
        now_ms,
    )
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

pub(crate) fn request_auth_shell_action<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    action: &AuthShellAction,
    now_ms: u64,
) -> Result<(), CtlError> {
    let (action_name, args) = encode_auth_shell_action(action);
    let kind = match action {
        AuthShellAction::Switch { .. } => PendingMuxReq::AuthSwitch,
        AuthShellAction::SwitchConfirm { .. } => PendingMuxReq::AuthSwitchConfirm,
        AuthShellAction::Login { .. } => PendingMuxReq::AuthLogin,
        AuthShellAction::Logout { .. } => PendingMuxReq::AuthLogout,
        AuthShellAction::Probe { .. } => PendingMuxReq::AuthProbe,
    };
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("auth".to_owned()));
    params.insert("action".into(), Value::String(action_name.to_owned()));
    params.insert("arguments".into(), Value::Object(args));
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        kind,
        now_ms,
    )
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

pub(crate) fn emit_mux_buddy_event<W: io::Write>(
    stream: &mut W,
    max_frame_bytes: usize,
    event: &MuxBuddyEvent,
) -> Result<(), CtlError> {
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
    write_frame(
        stream,
        &Envelope::Notify {
            method: "events.emit".to_owned(),
            seq: None,
            ts_ms: None,
            params,
        },
        max_frame_bytes,
    )
}

pub(crate) fn request_buddy_shell_action<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    action: &BuddyShellAction,
    now_ms: u64,
) -> Result<(), CtlError> {
    let (action_name, args) = encode_buddy_shell_action(action);
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("buddy".to_owned()));
    params.insert("action".into(), Value::String(action_name.to_owned()));
    params.insert("arguments".into(), Value::Object(args));
    let kind = match action {
        BuddyShellAction::Ask { request_id, .. } => PendingMuxReq::BuddyAsk {
            request_id: *request_id,
        },
        _ => PendingMuxReq::BuddyAction,
    };
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        kind,
        now_ms,
    )
}

pub(crate) fn request_pty_stream_open<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    ui_session_id: &str,
    pty_session_id: &str,
    now_ms: u64,
) -> Result<(), CtlError> {
    request_pty_stream_open_with_framing(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        ui_session_id,
        pty_session_id,
        true,
        now_ms,
    )
}

// Why: mux control-writer context is four args (stream, next_req_id, pending, max_frame_bytes) plus request fields and now_ms.
#[allow(clippy::too_many_arguments)]
pub(crate) fn request_pty_stream_open_with_framing<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    ui_session_id: &str,
    pty_session_id: &str,
    framed: bool,
    now_ms: u64,
) -> Result<(), CtlError> {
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
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "stream.open",
        map,
        PendingMuxReq::PtyStreamOpen {
            ui_session_id: ui_session_id.to_owned(),
            pty_session_id: pty_session_id.to_owned(),
            framed,
        },
        now_ms,
    )
}

// Why: mux control-writer context is four args (stream, next_req_id, pending, max_frame_bytes) plus request fields and now_ms.
#[allow(clippy::too_many_arguments)]
pub(crate) fn request_pty_session_resize<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    session_id: &str,
    dims: (u16, u16),
    metrics: TerminalCellMetrics,
    now_ms: u64,
) -> Result<(), CtlError> {
    let clamped_cols = dims.0.max(20);
    let clamped_rows = dims.1.max(6);
    let (xpixel, ypixel) = terminal_pixel_dims_with_metrics(clamped_cols, clamped_rows, metrics);
    let mut args = Map::new();
    args.insert("session_id".into(), Value::String(session_id.to_owned()));
    args.insert("cols".into(), Value::from(clamped_cols));
    args.insert("rows".into(), Value::from(clamped_rows));
    args.insert("xpixel".into(), Value::from(xpixel));
    args.insert("ypixel".into(), Value::from(ypixel));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("session_resize".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtySessionResize,
        now_ms,
    )
}

pub(crate) fn request_pty_session_close<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    session_id: &str,
    now_ms: u64,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("session_id".into(), Value::String(session_id.to_owned()));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("session_close".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtySessionClose,
        now_ms,
    )
}

pub(crate) fn request_pty_session_send<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    session_id: &str,
    data: &str,
    now_ms: u64,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("session_id".into(), Value::String(session_id.to_owned()));
    args.insert("data".into(), Value::String(data.to_owned()));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("session_send".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtySessionSend,
        now_ms,
    )
}

pub(crate) fn request_pty_session_rename<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    session_id: &str,
    title: &str,
    now_ms: u64,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("session_id".into(), Value::String(session_id.to_owned()));
    args.insert("title".into(), Value::String(title.to_owned()));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("session_rename".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtySessionRename,
        now_ms,
    )
}

// Why: mux control-writer context is four args (stream, next_req_id, pending, max_frame_bytes) plus request fields and now_ms.
#[allow(clippy::too_many_arguments)]
pub(crate) fn request_pty_session_set_cwd<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    ui_session_id: &str,
    pty_session_id: &str,
    cwd: &str,
    now_ms: u64,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert(
        "session_id".into(),
        Value::String(pty_session_id.to_owned()),
    );
    args.insert("cwd".into(), Value::String(cwd.to_owned()));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("session_set_cwd".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtySessionSetCwd {
            session: ui_session_id.to_owned(),
            cwd: cwd.to_owned(),
        },
        now_ms,
    )
}

pub(crate) fn request_pty_session_move<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    session_id: &str,
    folder_id: Option<&str>,
    now_ms: u64,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("session_id".into(), Value::String(session_id.to_owned()));
    args.insert(
        "folder_id".into(),
        folder_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or(Value::Null, |fid| Value::String(fid.to_owned())),
    );

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("session_move".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtySessionMove,
        now_ms,
    )
}

// Why: mux control-writer context is four args (stream, next_req_id, pending, max_frame_bytes) plus request fields and now_ms.
#[allow(clippy::too_many_arguments)]
pub(crate) fn request_pty_folder_create<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    folder_id: &str,
    name: &str,
    sort_order: i64,
    now_ms: u64,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("folder_id".into(), Value::String(folder_id.to_owned()));
    args.insert("name".into(), Value::String(name.to_owned()));
    args.insert("sort_order".into(), Value::from(sort_order));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("folder_create".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtyFolderCreate,
        now_ms,
    )
}

pub(crate) fn request_pty_folder_rename<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    folder_id: &str,
    name: &str,
    now_ms: u64,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("folder_id".into(), Value::String(folder_id.to_owned()));
    args.insert("name".into(), Value::String(name.to_owned()));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("folder_rename".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtyFolderRename,
        now_ms,
    )
}

pub(crate) fn request_pty_folder_delete<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    folder_id: &str,
    now_ms: u64,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("folder_id".into(), Value::String(folder_id.to_owned()));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("folder_delete".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtyFolderDelete,
        now_ms,
    )
}

// Why: mux control-writer context is four args (stream, next_req_id, pending, max_frame_bytes) plus request fields and now_ms.
#[allow(clippy::too_many_arguments)]
pub(crate) fn request_pty_reconnect<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    ui_session_id: &str,
    pty_session_id: Option<String>,
    host_id: &str,
    now_ms: u64,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("host_id".into(), Value::String(host_id.to_owned()));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("reconnect".into()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtyReconnect {
            ui_session_id: ui_session_id.to_owned(),
            pty_session_id,
            host_id: host_id.to_owned(),
        },
        now_ms,
    )
}

pub(crate) struct PtyFilePushSpec<'a> {
    pub(crate) ui_session_id: &'a str,
    pub(crate) host_id: &'a str,
    pub(crate) ssh_target: Option<&'a str>,
    pub(crate) local_path: &'a str,
}

pub(crate) fn request_pty_file_push<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    spec: PtyFilePushSpec<'_>,
    now_ms: u64,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("host_id".into(), Value::String(spec.host_id.to_owned()));
    args.insert(
        "local_path".into(),
        Value::String(spec.local_path.to_owned()),
    );
    if let Some(target) = spec.ssh_target {
        args.insert("ssh_target".into(), Value::String(target.to_owned()));
    }

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("file_push".into()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtyFilePush {
            ui_session_id: spec.ui_session_id.to_owned(),
        },
        now_ms,
    )
}

pub(crate) fn request_pty_artifact_pull<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    artifact: &ArtifactRef,
    ssh_target: Option<&str>,
    now_ms: u64,
) -> Result<(), CtlError> {
    let art_val = serde_json::to_value(artifact)
        .map_err(|err| CtlError::InvalidParams(format!("serialize artifact_pull failed: {err}")))?;
    let mut args = Map::new();
    args.insert("artifact".into(), art_val);
    if let Some(target) = ssh_target {
        args.insert("ssh_target".into(), Value::String(target.to_owned()));
    }

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("artifact_pull".into()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtyArtifactPull {
            artifact_id: artifact.artifact_id.clone(),
        },
        now_ms,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::Cursor;
    use std::os::fd::AsFd;
    use std::sync::atomic::{AtomicU64, Ordering};

    use owo_ctl::{
        read_frame, send_stream_fd, BackoffConfig, InjectBatchParams, InjectEvent, ShmRegion,
        MAX_FRAME_BYTES,
    };

    use crate::clock::ManualClock;
    use crate::shell::{
        BoringShell, HelperApprovalAction, HelperApprovalDecision, HelperApprovalMethod,
        HelperPendingApproval,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    type DecodedReq = (u64, String, Map<String, Value>);
    type DecodedNotify = (String, Map<String, Value>);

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

    fn decode_req(buf: &[u8]) -> TestResult<DecodedReq> {
        let mut cursor = Cursor::new(buf);
        match read_frame(&mut cursor, MAX_FRAME_BYTES)? {
            Envelope::Req { id, method, params } => Ok((id, method, params)),
            other => Err(format!("expected Req envelope, got {other:?}").into()),
        }
    }

    fn decode_notify(buf: &[u8]) -> TestResult<DecodedNotify> {
        let mut cursor = Cursor::new(buf);
        match read_frame(&mut cursor, MAX_FRAME_BYTES)? {
            Envelope::Notify { method, params, .. } => Ok((method, params)),
            other => Err(format!("expected Notify envelope, got {other:?}").into()),
        }
    }

    fn in_flight(kind: PendingMuxReq, sent_at_ms: u64) -> InFlightMuxReq {
        InFlightMuxReq {
            kind,
            method: "service.call".into(),
            dst: "ptyd".into(),
            sent_at_ms,
            req_bytes: 32,
        }
    }

    struct WireHarness {
        buf: Vec<u8>,
        next_id: u64,
        pending: HashMap<u64, InFlightMuxReq>,
    }

    impl WireHarness {
        fn new() -> Self {
            Self {
                buf: Vec::new(),
                next_id: 1,
                pending: HashMap::new(),
            }
        }

        fn send_and_decode<F>(&mut self, f: F) -> TestResult<DecodedReq>
        where
            F: FnOnce(
                &mut Vec<u8>,
                &mut u64,
                &mut HashMap<u64, InFlightMuxReq>,
            ) -> Result<(), CtlError>,
        {
            self.buf.clear();
            f(&mut self.buf, &mut self.next_id, &mut self.pending)?;
            decode_req(&self.buf)
        }

        fn assert_ptyd_call<F>(
            &mut self,
            expected_action: &str,
            f: F,
        ) -> TestResult<(u64, Map<String, Value>)>
        where
            F: FnOnce(
                &mut Vec<u8>,
                &mut u64,
                &mut HashMap<u64, InFlightMuxReq>,
            ) -> Result<(), CtlError>,
        {
            let (id, method, params) = self.send_and_decode(f)?;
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
    }

    #[test]
    fn sweep_expired_pending_reqs_handles_timeouts_retry_after_and_shm_backoff() -> TestResult {
        let base = 1_000_u64;
        let stale = base;
        let fresh = base + 18_000;
        let now = base + 20_000;

        let mut pending = HashMap::new();
        let entries = [
            (1, PendingMuxReq::LogSubscribe, stale),
            (3, PendingMuxReq::StreamOpenBuddyShm, stale),
            (
                5,
                PendingMuxReq::StreamOpenPrintShm {
                    device_id: "x1c-01".into(),
                },
                stale,
            ),
            (7, PendingMuxReq::ServiceHealth, stale),
            (
                9,
                PendingMuxReq::Workspace {
                    sid: "s1".into(),
                    cwd: "/tmp/ws".into(),
                    is_refresh: false,
                    is_explicit: false,
                },
                stale,
            ),
            (
                11,
                PendingMuxReq::ArtifactList {
                    session: "s1".into(),
                    pty: "p1".into(),
                    cwd: "/tmp/ws".into(),
                },
                stale,
            ),
            (
                13,
                PendingMuxReq::PtySessionSetCwd {
                    session: "s1".into(),
                    cwd: "/tmp/old".into(),
                },
                stale,
            ),
            (
                15,
                PendingMuxReq::PtySessionSetCwd {
                    session: "s2".into(),
                    cwd: "/tmp/stale".into(),
                },
                stale,
            ),
            (17, PendingMuxReq::AuthList, stale),
            (19, PendingMuxReq::SpeakDictationList, stale),
            (21, PendingMuxReq::PtyFolderList, stale),
            (
                23,
                PendingMuxReq::PtySessionList {
                    requested_active: "s1".into(),
                },
                stale,
            ),
            (25, PendingMuxReq::PtyBoxStatus, stale),
            (27, PendingMuxReq::BuddyAsk { request_id: 9001 }, stale),
            (29, PendingMuxReq::PtyPresetSync { is_edit: true }, stale),
            (31, PendingMuxReq::PtyAgentSync, stale),
            (
                33,
                PendingMuxReq::ServiceStart {
                    service_id: "buddy".into(),
                },
                stale,
            ),
            (
                35,
                PendingMuxReq::ServiceStart {
                    service_id: "ptyd".into(),
                },
                fresh,
            ),
        ];
        for (id, kind, sent_at) in entries {
            pending.insert(id, in_flight(kind, sent_at));
        }

        let mut flags = BridgePendingFlags {
            log_sub_pending: true,
            shm_pending: true,
            print_shm_pending: true,
            pty_bootstrap_pending: true,
            pty_list_pending: true,
            pty_folder_list_pending: true,
            box_status_pending: true,
            health_pending: true,
            auth_pending: true,
            workspace_pending: true,
            artifact_list_pending: true,
            speak_pending: true,
            preset_sync_pending: true,
            preset_edit_in_flight: true,
            agent_sync_pending: true,
            buddy_start_in_flight: true,
            ..BridgePendingFlags::default()
        };
        flags
            .in_flight_set_cwds
            .insert("s1".into(), "/tmp/old".into());
        flags
            .in_flight_set_cwds
            .insert("s2".into(), "/tmp/newer".into());

        let mut shm_backoff = ReconnectMachine::new(BackoffConfig::default(), 42);
        let sweep = sweep_expired_pending_reqs(
            &mut pending,
            &mut flags,
            &mut shm_backoff,
            now,
            PENDING_RPC_TIMEOUT_MS,
        );

        assert!(!flags.log_sub_pending);
        assert_eq!(flags.log_sub_retry_after, Some(now + 2_000));
        assert!(!flags.shm_pending);
        let first_retry = flags.shm_retry_after.ok_or("missing shm_retry_after")?;
        assert!(first_retry > now);
        assert_eq!(shm_backoff.attempt(), 1);
        assert!(sweep.shm_timeout_err.is_some());
        assert!(!flags.print_shm_pending);
        assert_eq!(
            sweep.print_shm_timeout.as_ref().map(|(d, _)| d.as_str()),
            Some("x1c-01")
        );
        assert!(!flags.health_pending);
        assert!(!flags.workspace_pending);
        assert_eq!(sweep.workspace_timeouts, vec![("/tmp/ws".to_owned(), false)]);
        assert!(!flags.artifact_list_pending);
        assert_eq!(flags.artifact_list_retry_after, Some(now + 2_000));
        assert!(!flags.in_flight_set_cwds.contains_key("s1"));
        assert_eq!(
            flags.in_flight_set_cwds.get("s2").map(String::as_str),
            Some("/tmp/newer"),
            "non-matching newer set_cwd entry must not be cleared by stale sweep"
        );
        assert!(!flags.auth_pending);
        assert!(!flags.speak_pending);
        assert!(!flags.pty_folder_list_pending);
        assert!(!flags.pty_list_pending);
        assert!(!flags.pty_bootstrap_pending);
        assert_eq!(flags.pty_retry_after, Some(now + 2_000));
        assert!(!flags.box_status_pending);
        assert_eq!(sweep.buddy_asks, vec![9001]);
        assert!(sweep.helper_approvals.is_empty());
        assert!(!flags.preset_sync_pending);
        assert!(!flags.preset_edit_in_flight);
        assert_eq!(sweep.preset_sync, Some(true));
        assert!(!flags.agent_sync_pending);
        assert_eq!(flags.agent_sync_retry_after, Some(now + 5_000));
        assert!(!flags.buddy_start_in_flight);
        assert_eq!(pending.len(), 1, "fresh entry must remain pending");
        assert!(pending.contains_key(&35));

        let now2 = now + 30_000;
        pending.insert(
            37,
            in_flight(PendingMuxReq::StreamOpenBuddyShm, base + 30_000),
        );
        flags.shm_pending = true;
        let sweep2 = sweep_expired_pending_reqs(
            &mut pending,
            &mut flags,
            &mut shm_backoff,
            now2,
            PENDING_RPC_TIMEOUT_MS,
        );
        assert!(!flags.shm_pending);
        assert!(sweep2.shm_timeout_err.is_some());
        assert_eq!(shm_backoff.attempt(), 2);
        let second_retry = flags
            .shm_retry_after
            .ok_or("missing second shm_retry_after")?;
        assert!(second_retry > now2);

        // Sweep each PTY bootstrap variant individually so none can mask another.
        let pty_bootstrap_variants = [
            PendingMuxReq::PtySessionCreate {
                ui_session_id: "u1".into(),
                is_auto_bootstrap: false,
                retry_args: None,
            },
            PendingMuxReq::PtyStreamOpen {
                ui_session_id: "u1".into(),
                pty_session_id: "p1".into(),
                framed: true,
            },
            PendingMuxReq::PtyReconnect {
                ui_session_id: "u1".into(),
                pty_session_id: None,
                host_id: "box-1".into(),
            },
        ];
        for (idx, kind) in pty_bootstrap_variants.into_iter().enumerate() {
            let req_id = 41 + (idx as u64) * 2;
            pending.insert(req_id, in_flight(kind, base));
            flags.pty_bootstrap_pending = true;
            flags.pty_retry_after = None;
            let _ = sweep_expired_pending_reqs(
                &mut pending,
                &mut flags,
                &mut shm_backoff,
                now2,
                PENDING_RPC_TIMEOUT_MS,
            );
            assert!(!flags.pty_bootstrap_pending);
            assert_eq!(flags.pty_retry_after, Some(now2 + 2_000));
        }

        pending.insert(51, in_flight(PendingMuxReq::LogUnsubscribe, base));
        pending.insert(
            53,
            in_flight(PendingMuxReq::PtyPresetSync { is_edit: false }, base),
        );
        pending.insert(
            55,
            in_flight(
                PendingMuxReq::ServiceStart {
                    service_id: "ptyd".into(),
                },
                base,
            ),
        );
        flags.log_sub_pending = true;
        flags.log_sub_retry_after = None;
        flags.preset_sync_pending = true;
        flags.preset_edit_in_flight = true;
        flags.buddy_start_in_flight = true;
        let sweep3 = sweep_expired_pending_reqs(
            &mut pending,
            &mut flags,
            &mut shm_backoff,
            now2,
            PENDING_RPC_TIMEOUT_MS,
        );
        assert!(!flags.log_sub_pending);
        assert_eq!(flags.log_sub_retry_after, Some(now2 + 2_000));
        assert!(!flags.preset_sync_pending);
        assert!(!flags.preset_edit_in_flight);
        assert_eq!(sweep3.preset_sync, Some(false));
        assert!(
            flags.buddy_start_in_flight,
            "non-buddy ServiceStart timeout must not clear buddy_start_in_flight"
        );
        Ok(())
    }

    #[test]
    fn manual_clock_sweeps_previously_dropped_pending_variants_without_sleep() -> TestResult {
        use crate::clock::{Clock, ManualClock};
        use std::time::Instant;

        let clock = ManualClock::new(1_000);
        let sent_at = clock.now_ms();
        let mut pending = HashMap::new();
        let variants = [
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
        ];
        for (idx, kind) in variants.into_iter().enumerate() {
            pending.insert(idx as u64 + 1, in_flight(kind, sent_at));
        }
        let mut flags = BridgePendingFlags {
            auth_pending: true,
            speak_pending: true,
            health_pending: true,
            ..BridgePendingFlags::default()
        };
        let mut shm_backoff = ReconnectMachine::new(BackoffConfig::default(), 7);
        let wall_start = Instant::now();
        clock.advance_ms(PENDING_RPC_TIMEOUT_MS);
        let sweep = sweep_expired_pending_reqs(
            &mut pending,
            &mut flags,
            &mut shm_backoff,
            clock.now_ms(),
            PENDING_RPC_TIMEOUT_MS,
        );
        let elapsed = wall_start.elapsed();
        assert!(
            elapsed.as_millis() < 50,
            "ManualClock timeout sweep must finish in <50ms wall time, got {elapsed:?}"
        );
        assert!(
            pending.is_empty(),
            "every expired variant must leave the in-flight map"
        );
        assert_eq!(sweep.timeout_count, 9);
        assert!(!flags.auth_pending);
        assert!(!flags.speak_pending);
        assert!(!flags.health_pending);
        assert!(sweep.timed_out_kinds.contains(&"AuthPermList"));
        assert!(sweep.timed_out_kinds.contains(&"UpdaterCheck"));
        assert!(sweep.timed_out_kinds.contains(&"SpeakAction"));
        assert!(sweep.timed_out_kinds.contains(&"RequestPermission"));
        Ok(())
    }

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

        let mut pending = HashMap::new();
        pending.insert(
            101,
            in_flight(
                PendingMuxReq::HelperApprove {
                    approval_id: approval_id.into(),
                    decision: "allow".into(),
                },
                base,
            ),
        );
        pending.insert(
            103,
            in_flight(
                PendingMuxReq::HelperApprove {
                    approval_id: fresh_id.into(),
                    decision: "deny".into(),
                },
                base + 13_000,
            ),
        );

        let mut flags = BridgePendingFlags::default();
        let mut shm_backoff = ReconnectMachine::new(BackoffConfig::default(), 9);
        let sweep = sweep_expired_pending_reqs(
            &mut pending,
            &mut flags,
            &mut shm_backoff,
            now,
            PENDING_RPC_TIMEOUT_MS,
        );
        assert_eq!(sweep.helper_approvals, vec![approval_id.to_owned()]);
        assert!(!pending.contains_key(&101));
        assert!(pending.contains_key(&103));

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

    #[test]
    fn wire_round_trip_send_req_config_service_shm_perm_and_plugin() -> TestResult {
        let mut h = WireHarness::new();

        let (id, method, params) =
            h.send_and_decode(|b, n, p| send_config_get(b, n, p, MAX_FRAME_BYTES, 1_000))?;
        assert_eq!((id, h.next_id, method.as_str()), (1, 3, "config.get"));
        assert!(params.is_empty());
        let entry = h.pending.get(&1).ok_or("missing pending id 1")?;
        assert_eq!(entry.dst, "owod");
        assert!(entry.req_bytes > 0);
        assert!(matches!(
            entry.kind,
            PendingMuxReq::ConfigGet {
                reset_omitted: false
            }
        ));

        let (id, method, _) = h.send_and_decode(|b, n, p| {
            send_config_get_with_reset(b, n, p, MAX_FRAME_BYTES, true, 1_000)
        })?;
        assert_eq!((id, method.as_str()), (3, "config.get"));
        assert!(matches!(
            h.pending.get(&3).map(|r| &r.kind),
            Some(PendingMuxReq::ConfigGet {
                reset_omitted: true
            })
        ));

        let (id, method, params) = h.send_and_decode(|b, n, p| {
            send_service_start(b, n, p, MAX_FRAME_BYTES, "buddy", 1_000)
        })?;
        assert_eq!((id, method.as_str()), (5, "service.start"));
        assert_eq!(params.get("service_id"), Some(&json!("buddy")));

        h.buf.clear();
        send_stream_close(&mut h.buf, MAX_FRAME_BYTES, 42, "late_timeout");
        let (method, params) = decode_notify(&h.buf)?;
        assert_eq!(method, METHOD_STREAM_CLOSE);
        assert_eq!(params.get("stream_id"), Some(&json!(42)));
        assert_eq!(params.get("reason"), Some(&json!("late_timeout")));

        let mut shm_flag = false;
        let mut extra = Map::new();
        extra.insert("device_id".into(), json!("p1s-desk"));
        let (_, method, params) = h.send_and_decode(|b, n, p| {
            request_shm_stream(
                b,
                n,
                p,
                MAX_FRAME_BYTES,
                ShmStreamSpec {
                    service_id: "print",
                    purpose: "print_camera",
                    max_bytes: 65_536,
                    extra,
                    kind: PendingMuxReq::StreamOpenPrintShm {
                        device_id: "p1s-desk".into(),
                    },
                },
                &mut shm_flag,
                1_000,
            )
        })?;
        assert!(shm_flag);
        assert_eq!(method, "stream.open");
        assert_eq!(params.get("service_id"), Some(&json!("print")));
        assert_eq!(params.get("purpose"), Some(&json!("print_camera")));
        assert_eq!(params.get("transports"), Some(&json!(["shm"])));
        assert_eq!(params.get("fd_kind"), Some(&json!("shm")));
        assert_eq!(params.get("max_bytes"), Some(&json!(65_536)));
        assert_eq!(params.get("device_id"), Some(&json!("p1s-desk")));

        let (audit_id, method, params) = h.send_and_decode(|b, n, p| {
            send_auth_perm_call(
                b,
                n,
                p,
                MAX_FRAME_BYTES,
                "perm_audit",
                json!({"host_id": "local"}),
                PendingMuxReq::AuthPermAudit,
                1_000,
            )
        })?;
        assert_eq!(method, "service.call");
        assert_eq!(params.get("service_id"), Some(&json!("auth")));
        assert_eq!(params.get("action"), Some(&json!("perm_audit")));
        assert_eq!(params.get("timeout_ms"), Some(&json!(15_000)));
        assert_eq!(
            h.pending.get(&audit_id).map(|r| r.dst.as_str()),
            Some("auth")
        );

        let (_, _, params) = h.send_and_decode(|b, n, p| {
            send_mux_perm_report(
                b,
                n,
                p,
                MAX_FRAME_BYTES,
                vec![MuxTccProbeEntry {
                    permission: "desktop".into(),
                    status: "granted".into(),
                }],
                1_000,
            )
        })?;
        assert_eq!(params.get("action"), Some(&json!("perm_report")));
        assert_eq!(params.get("timeout_ms"), Some(&json!(10_000)));
        let args = params
            .get("arguments")
            .and_then(Value::as_object)
            .ok_or("perm_report arguments")?;
        assert_eq!(args.get("bundle_id"), Some(&json!("dev.owo.mux")));
        assert_eq!(
            args.get("permissions"),
            Some(&json!([{"permission": "desktop", "status": "granted"}]))
        );

        let (_, method, params) = h.send_and_decode(|b, n, p| {
            request_plugin_launch(
                b,
                n,
                p,
                MAX_FRAME_BYTES,
                "print",
                Some("open_window"),
                1_000,
            )
        })?;
        assert_eq!(method, "service.call");
        assert_eq!(params.get("service_id"), Some(&json!("print")));
        assert_eq!(params.get("action"), Some(&json!("open_window")));

        let (_, method, params) = h.send_and_decode(|b, n, p| {
            request_plugin_launch(b, n, p, MAX_FRAME_BYTES, "print", Some("   "), 1_000)
        })?;
        assert_eq!(method, "service.start");
        assert_eq!(params.get("service_id"), Some(&json!("print")));

        let (_, args) = h.assert_ptyd_call("box_wake", |b, n, p| {
            request_service_call_empty(
                b,
                n,
                p,
                MAX_FRAME_BYTES,
                "ptyd",
                "box_wake",
                PendingMuxReq::PtyBoxWake,
                1_000,
            )
        })?;
        assert!(args.is_empty());
        Ok(())
    }

    #[test]
    fn wire_round_trip_auth_buddy_and_mux_events() -> TestResult {
        let mut h = WireHarness::new();

        let auth_cases = [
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
        ];
        for (action, expected_name) in auth_cases {
            let (enc_name, enc_args) = encode_auth_shell_action(&action);
            assert_eq!(enc_name, expected_name);
            let (_, method, params) = h.send_and_decode(|b, n, p| {
                request_auth_shell_action(b, n, p, MAX_FRAME_BYTES, &action, 1_000)
            })?;
            assert_eq!(method, "service.call");
            assert_eq!(params.get("service_id"), Some(&json!("auth")));
            assert_eq!(params.get("action"), Some(&json!(expected_name)));
            assert_eq!(params.get("arguments"), Some(&Value::Object(enc_args)));
        }

        let buddy_cases = [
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
        ];
        for (action, expected_name, expected_args) in buddy_cases {
            let (enc_name, enc_args) = encode_buddy_shell_action(&action);
            assert_eq!(enc_name, expected_name);
            assert_eq!(Value::Object(enc_args), expected_args);
            let (req_id, method, params) = h.send_and_decode(|b, n, p| {
                request_buddy_shell_action(b, n, p, MAX_FRAME_BYTES, &action, 1_000)
            })?;
            assert_eq!(method, "service.call");
            assert_eq!(params.get("service_id"), Some(&json!("buddy")));
            assert_eq!(params.get("action"), Some(&json!(expected_name)));
            assert_eq!(params.get("arguments"), Some(&expected_args));
            if matches!(action, BuddyShellAction::Ask { .. }) {
                assert!(matches!(
                    h.pending.get(&req_id).map(|r| &r.kind),
                    Some(PendingMuxReq::BuddyAsk { request_id: 77 })
                ));
            } else {
                assert!(matches!(
                    h.pending.get(&req_id).map(|r| &r.kind),
                    Some(PendingMuxReq::BuddyAction)
                ));
            }
        }

        let ev = MuxBuddyEvent {
            topic: "mux.output_ok".into(),
            summary: "tests passed".into(),
            biome: Some("cozy-studio".into()),
            session_id: Some("s1".into()),
        };
        h.buf.clear();
        emit_mux_buddy_event(&mut h.buf, MAX_FRAME_BYTES, &ev)?;
        let (method, params) = decode_notify(&h.buf)?;
        assert_eq!(method, "events.emit");
        assert_eq!(params.get("topic"), Some(&json!("mux.output_ok")));
        assert_eq!(params.get("source_service"), Some(&json!(MUX_SERVICE_ID)));
        assert_eq!(
            params.get("payload"),
            Some(&json!({"summary": "tests passed", "biome": "cozy-studio", "session_id": "s1"}))
        );
        Ok(())
    }

    #[test]
    fn wire_round_trip_pty_requests() -> TestResult {
        let mut h = WireHarness::new();

        let cli_args = vec!["-l".to_owned()];
        let (create_id, args) = h.assert_ptyd_call("session_create", |b, n, p| {
            request_pty_session_create(
                b,
                n,
                p,
                MAX_FRAME_BYTES,
                PtyCreateSpec {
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
                },
                1_000,
            )
        })?;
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
        }) = h.pending.get(&create_id).map(|r| &r.kind)
        else {
            return Err("expected PtySessionCreate pending kind".into());
        };
        assert_eq!(ui_session_id, "ui-1");
        assert!(*is_auto_bootstrap);
        assert!(!retry_args
            .as_ref()
            .ok_or("expected retry_args")?
            .contains_key("session_id"));

        let (preset_id, preset_args) = h.assert_ptyd_call("session_create", |b, n, p| {
            request_pty_session_create(
                b,
                n,
                p,
                MAX_FRAME_BYTES,
                PtyCreateSpec {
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
                },
                1_000,
            )
        })?;
        assert_eq!(preset_args.get("preset_id"), Some(&json!("dev-claude")));
        assert!(!preset_args.contains_key("program"));
        assert!(!preset_args.contains_key("provider"));
        assert!(matches!(
            h.pending.get(&preset_id).map(|r| &r.kind),
            Some(PendingMuxReq::PtySessionCreate {
                retry_args: None,
                ..
            })
        ));

        let (_, ssh_args) = h.assert_ptyd_call("session_create", |b, n, p| {
            request_pty_session_create(
                b,
                n,
                p,
                MAX_FRAME_BYTES,
                PtyCreateSpec {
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
                },
                1_000,
            )
        })?;
        assert_eq!(ssh_args.get("host_id"), Some(&json!("box-1")));
        assert_eq!(ssh_args.get("transport"), Some(&json!("ssh")));
        assert_eq!(ssh_args.get("ssh_target"), Some(&json!("dev@box")));
        assert!(!ssh_args.contains_key("program"));

        let (_, method, params) = h.send_and_decode(|b, n, p| {
            request_pty_stream_open(b, n, p, MAX_FRAME_BYTES, "ui-1", "pty-1", 1_000)
        })?;
        assert_eq!(method, "stream.open");
        assert_eq!(params.get("purpose"), Some(&json!("pty-framed.pty-1")));
        assert_eq!(params.get("transports"), Some(&json!(["fd"])));
        assert_eq!(params.get("fd_kind"), Some(&json!("socket")));

        let (_, _, params) = h.send_and_decode(|b, n, p| {
            request_pty_stream_open_with_framing(
                b,
                n,
                p,
                MAX_FRAME_BYTES,
                "ui-1",
                "pty-1",
                false,
                1_000,
            )
        })?;
        assert_eq!(params.get("purpose"), Some(&json!("pty.pty-1")));

        let (_, rargs) = h.assert_ptyd_call("session_resize", |b, n, p| {
            request_pty_session_resize(
                b,
                n,
                p,
                MAX_FRAME_BYTES,
                "pty-1",
                (12, 4),
                TerminalCellMetrics::default(),
                1_000,
            )
        })?;
        assert_eq!(rargs.get("session_id"), Some(&json!("pty-1")));
        assert_eq!(rargs.get("cols"), Some(&json!(20)));
        assert_eq!(rargs.get("rows"), Some(&json!(6)));
        assert!(rargs.get("xpixel").and_then(Value::as_u64).unwrap_or(0) > 0);
        assert!(rargs.get("ypixel").and_then(Value::as_u64).unwrap_or(0) > 0);

        let (_, args) = h.assert_ptyd_call("session_close", |b, n, p| {
            request_pty_session_close(b, n, p, MAX_FRAME_BYTES, "pty-1", 1_000)
        })?;
        assert_eq!(Value::Object(args), json!({"session_id": "pty-1"}));

        let (_, args) = h.assert_ptyd_call("session_send", |b, n, p| {
            request_pty_session_send(b, n, p, MAX_FRAME_BYTES, "pty-1", "ls\n", 1_000)
        })?;
        assert_eq!(
            Value::Object(args),
            json!({"session_id": "pty-1", "data": "ls\n"})
        );

        let (_, args) = h.assert_ptyd_call("session_rename", |b, n, p| {
            request_pty_session_rename(b, n, p, MAX_FRAME_BYTES, "pty-1", "Renamed", 1_000)
        })?;
        assert_eq!(
            Value::Object(args),
            json!({"session_id": "pty-1", "title": "Renamed"})
        );

        let (cwd_id, args) = h.assert_ptyd_call("session_set_cwd", |b, n, p| {
            request_pty_session_set_cwd(b, n, p, MAX_FRAME_BYTES, "ui-1", "pty-1", "/tmp", 1_000)
        })?;
        assert_eq!(
            Value::Object(args),
            json!({"session_id": "pty-1", "cwd": "/tmp"})
        );
        assert!(matches!(
            h.pending.get(&cwd_id).map(|r| &r.kind),
            Some(PendingMuxReq::PtySessionSetCwd { session, cwd }) if session == "ui-1" && cwd == "/tmp"
        ));

        let (_, args) = h.assert_ptyd_call("session_move", |b, n, p| {
            request_pty_session_move(b, n, p, MAX_FRAME_BYTES, "pty-1", Some("  "), 1_000)
        })?;
        assert_eq!(
            Value::Object(args),
            json!({"session_id": "pty-1", "folder_id": null})
        );

        let (_, args) = h.assert_ptyd_call("folder_create", |b, n, p| {
            request_pty_folder_create(b, n, p, MAX_FRAME_BYTES, "f1", "Work", 1, 1_000)
        })?;
        assert_eq!(
            Value::Object(args),
            json!({"folder_id": "f1", "name": "Work", "sort_order": 1})
        );

        let (_, args) = h.assert_ptyd_call("folder_rename", |b, n, p| {
            request_pty_folder_rename(b, n, p, MAX_FRAME_BYTES, "f1", "Core", 1_000)
        })?;
        assert_eq!(
            Value::Object(args),
            json!({"folder_id": "f1", "name": "Core"})
        );

        let (_, args) = h.assert_ptyd_call("folder_delete", |b, n, p| {
            request_pty_folder_delete(b, n, p, MAX_FRAME_BYTES, "f1", 1_000)
        })?;
        assert_eq!(Value::Object(args), json!({"folder_id": "f1"}));

        let (rec_id, args) = h.assert_ptyd_call("reconnect", |b, n, p| {
            request_pty_reconnect(
                b,
                n,
                p,
                MAX_FRAME_BYTES,
                "ui-1",
                Some("pty-1".into()),
                "box-1",
                1_000,
            )
        })?;
        assert_eq!(Value::Object(args), json!({"host_id": "box-1"}));
        assert!(matches!(
            h.pending.get(&rec_id).map(|r| &r.kind),
            Some(PendingMuxReq::PtyReconnect { ui_session_id, pty_session_id, host_id })
                if ui_session_id == "ui-1" && pty_session_id.as_deref() == Some("pty-1") && host_id == "box-1"
        ));

        let (push_id, args) = h.assert_ptyd_call("file_push", |b, n, p| {
            request_pty_file_push(
                b,
                n,
                p,
                MAX_FRAME_BYTES,
                PtyFilePushSpec {
                    ui_session_id: "ui-1",
                    host_id: "box-1",
                    ssh_target: Some("dev@box"),
                    local_path: "/tmp/file.txt",
                },
                1_000,
            )
        })?;
        assert_eq!(
            Value::Object(args),
            json!({"host_id": "box-1", "local_path": "/tmp/file.txt", "ssh_target": "dev@box"})
        );
        assert!(matches!(
            h.pending.get(&push_id).map(|r| &r.kind),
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
        let (pull_id, args) = h.assert_ptyd_call("artifact_pull", |b, n, p| {
            request_pty_artifact_pull(b, n, p, MAX_FRAME_BYTES, &artifact, Some("dev@box"), 1_000)
        })?;
        assert_eq!(args.get("ssh_target"), Some(&json!("dev@box")));
        assert_eq!(
            args.get("artifact").and_then(|v| v.get("artifact_id")),
            Some(&json!("art-1"))
        );
        assert!(matches!(
            h.pending.get(&pull_id).map(|r| &r.kind),
            Some(PendingMuxReq::PtyArtifactPull { artifact_id }) if artifact_id == "art-1"
        ));
        Ok(())
    }

    #[test]
    fn drain_late_stream_open_reply_drains_fd_and_preserves_framing_sync() -> TestResult {
        let dir = ShmTestDir::new("owo-mux-proto-late")?;
        let (mut rx_sock, mut tx_sock) = UnixStream::pair()?;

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
        let fd_res = json!({"transport": "fd", "stream_id": 55, "fd_kind": "socket"});
        drain_late_stream_open_reply(
            &mut rx_sock,
            MAX_FRAME_BYTES,
            fd_res.as_object().ok_or("obj")?,
        );

        let Envelope::Notify {
            method: sentinel_m, ..
        } = read_frame(&mut rx_sock, MAX_FRAME_BYTES)?
        else {
            return Err("expected sentinel Notify after fd drain".into());
        };
        assert_eq!(sentinel_m, "sentinel.after_fd");

        let Envelope::Notify { method, params, .. } = read_frame(&mut tx_sock, MAX_FRAME_BYTES)?
        else {
            return Err("expected stream.close Notify".into());
        };
        assert_eq!(method, METHOD_STREAM_CLOSE);
        assert_eq!(params.get("stream_id"), Some(&json!(55)));
        assert_eq!(params.get("reason"), Some(&json!("late_timeout")));

        let (_writer, shm_fd) = ShmRegion::create_unlinked(&dir.0, 4_096)?;
        send_stream_fd(tx_sock.as_raw_fd(), &56u32.to_be_bytes(), shm_fd.as_fd())?;
        drop(shm_fd);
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
        let shm_res = json!({"transport": "shm", "stream_id": 56, "fd_kind": "shm"});
        drain_late_stream_open_reply(
            &mut rx_sock,
            MAX_FRAME_BYTES,
            shm_res.as_object().ok_or("obj")?,
        );
        let Envelope::Notify {
            method: sentinel_shm,
            ..
        } = read_frame(&mut rx_sock, MAX_FRAME_BYTES)?
        else {
            return Err("expected sentinel Notify after shm drain".into());
        };
        assert_eq!(sentinel_shm, "sentinel.after_shm");
        let Envelope::Notify { method, params, .. } = read_frame(&mut tx_sock, MAX_FRAME_BYTES)?
        else {
            return Err("expected stream.close Notify for shm".into());
        };
        assert_eq!(method, METHOD_STREAM_CLOSE);
        assert_eq!(params.get("stream_id"), Some(&json!(56)));

        let empty = Map::new();
        drain_late_stream_open_reply(&mut rx_sock, MAX_FRAME_BYTES, &empty);
        tx_sock.set_nonblocking(true)?;
        let mut probe = [0u8; 1];
        let err = std::io::Read::read(&mut tx_sock, &mut probe)
            .err()
            .ok_or("non-stream ResOk must not write stream.close")?;
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        Ok(())
    }

    #[test]
    fn recv_shm_stream_open_fd_validates_tag_and_drains_on_mismatch() -> TestResult {
        let dir = ShmTestDir::new("owo-mux-proto-shm")?;
        let (mut rx_sock, mut tx_sock) = UnixStream::pair()?;

        let (_w1, fd1) = ShmRegion::create_unlinked(&dir.0, 4_096)?;
        send_stream_fd(tx_sock.as_raw_fd(), &12u32.to_be_bytes(), fd1.as_fd())?;
        drop(fd1);
        let ok_res = json!({"stream_id": 12, "transport": "shm", "fd_kind": "shm"});
        let (sid, got_fd) =
            recv_shm_stream_open_fd(rx_sock.as_raw_fd(), ok_res.as_object().ok_or("obj")?)
                .map_err(|(_, msg)| msg)?;
        assert_eq!(sid, 12);
        drop(got_fd);

        let (_w2, fd2) = ShmRegion::create_unlinked(&dir.0, 4_096)?;
        send_stream_fd(tx_sock.as_raw_fd(), &13u32.to_be_bytes(), fd2.as_fd())?;
        drop(fd2);
        let omitted_kind = json!({"stream_id": 13, "transport": "shm"});
        let (sid2, got_fd2) =
            recv_shm_stream_open_fd(rx_sock.as_raw_fd(), omitted_kind.as_object().ok_or("obj")?)
                .map_err(|(_, msg)| msg)?;
        assert_eq!(sid2, 13);
        drop(got_fd2);

        let (_w3, fd3) = ShmRegion::create_unlinked(&dir.0, 4_096)?;
        send_stream_fd(tx_sock.as_raw_fd(), &99u32.to_be_bytes(), fd3.as_fd())?;
        drop(fd3);
        let bad_tag_res = json!({"stream_id": 14, "transport": "shm", "fd_kind": "shm"});
        let (close_sid, err_msg) =
            recv_shm_stream_open_fd(rx_sock.as_raw_fd(), bad_tag_res.as_object().ok_or("obj")?)
                .err()
                .ok_or("tag mismatch must fail")?;
        assert_eq!(close_sid, Some(14));
        assert!(err_msg.contains("tag mismatch"));

        let (sock_a, _sock_b) = UnixStream::pair()?;
        let sock_fd: OwnedFd = sock_a.into();
        send_stream_fd(tx_sock.as_raw_fd(), &15u32.to_be_bytes(), sock_fd.as_fd())?;
        drop(sock_fd);
        write_frame(
            &mut tx_sock,
            &Envelope::Notify {
                method: "sentinel.after_mismatch".into(),
                params: Map::new(),
                seq: None,
                ts_ms: None,
            },
            MAX_FRAME_BYTES,
        )?;
        let wrong_transport = json!({"stream_id": 15, "transport": "fd", "fd_kind": "socket"});
        let (close_sid_fd, _) = recv_shm_stream_open_fd(
            rx_sock.as_raw_fd(),
            wrong_transport.as_object().ok_or("obj")?,
        )
        .err()
        .ok_or("transport == fd must fail")?;
        assert_eq!(close_sid_fd, Some(15));
        let Envelope::Notify { method, .. } = read_frame(&mut rx_sock, MAX_FRAME_BYTES)? else {
            return Err("expected sentinel Notify after drained errors".into());
        };
        assert_eq!(method, "sentinel.after_mismatch");
        Ok(())
    }
}
