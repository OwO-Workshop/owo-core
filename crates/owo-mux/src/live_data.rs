//! Real host telemetry, workspace files, GitHub issues, and daemon RPC parsers for live
//! `owo-mux` dogfooding mode (`OwO-Workshop/owo-core-v2#95`, Pillar 6 Truthful Omission).
//!
//! All blocking OS/subprocess sampling runs off the AppKit render thread inside
//! [`LiveDataPoller`], delivering non-blocking [`LiveDataUpdate`] messages over an `mpsc`
//! channel. Zero IP networking, zero credential/SSH reads (`RULE-036`), and zero machine-specific
//! path literals (`ADR-0002`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use owo_ctl::agent_profile::{
    canonical_profile_id, detect_agent_profile, probe_local_ctx_for_profile, profile_by_id,
    split_command_line, AgentProfile, AuthSwitchTier, LocalSessionProbe, ProviderQuotaReading,
};
use owo_ctl::{
    aggregate_scope_permission, is_permission_denied_io_error, is_permission_denied_message,
    ArtifactKind, ArtifactRef, Clock, TccDrState, TccGateBlockReason, TccGateDecision,
    TccProtectedFolder, TccScopeGate, TccScopePermission, UptimeClock,
};
use serde_json::{Map, Value};

use crate::host_probe::{HostProbePort, LiveMacOsHostProbe};
use crate::left_rail::SessionLinkState;
use crate::monitor_wire::{
    app_display_name_for_bundle, canonical_bundle_id_for_service, canonical_permission_label,
    is_bare_daemon_bundle_id, permission_why_copy, service_id_for_bundle, DaemonHealthRow,
    MuxTccProbeEntry, PermissionGuideState, PermissionHealthRow,
};
use crate::right_panel::{ArtifactEntry, DictationEntry, TicketEntry};
use crate::top_bar::{AuthProviderStatus, AuthProviderSummary};

/// Maximum number of OwO artifacts returned for the Right Panel Artifacts tab.
pub const DEFAULT_MAX_ARTIFACTS: usize = 25;

/// Default relative workspace folder scanned for session artifacts (`mux.artifacts_dir`).
pub const DEFAULT_ARTIFACTS_DIR: &str = "artifacts";

pub(crate) const SYSTEM_METRICS_INTERVAL: Duration = Duration::from_millis(1_500);
pub(crate) const AGENT_TELEMETRY_INTERVAL: Duration = Duration::from_secs(2);
pub(crate) const WORKSPACE_ARTIFACTS_INTERVAL: Duration = Duration::from_secs(5);
/// Poll interval for cached owner ticket snapshots (`OwO-Workshop/owo-core-v2#120`).
pub const GITHUB_ISSUES_INTERVAL: Duration = Duration::from_secs(10);
const POLLER_SLEEP_SLICE: Duration = Duration::from_millis(100);

/// Canonical ticket execution status derived from GitHub issue state and labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketStatus {
    Open,
    InProgress,
    Blocked,
    Done,
}

impl TicketStatus {
    /// Canonical lowercase status string stored on [`TicketEntry::status`].
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::InProgress => "in_progress",
            Self::Blocked => "blocked",
            Self::Done => "closed",
        }
    }
}

/// Classifies a GitHub issue's `state` and `labels` into a canonical [`TicketStatus`].
///
/// Precedence: `closed`/`done` > `blocked`/`needs-human` > `runbook:*`/`in_progress`/`in-progress`/`wip`/`working` > `open`.
#[must_use]
pub(crate) fn classify_ticket_status(raw_state: &str, labels: &[String]) -> TicketStatus {
    let state = raw_state.trim().to_ascii_lowercase();
    if matches!(state.as_str(), "closed" | "done") {
        return TicketStatus::Done;
    }
    if matches!(state.as_str(), "blocked" | "needs-human" | "needs_human") {
        return TicketStatus::Blocked;
    }
    if matches!(
        state.as_str(),
        "in_progress" | "in-progress" | "wip" | "working"
    ) {
        return TicketStatus::InProgress;
    }
    let has_blocked = labels.iter().any(|l| {
        let low = l.trim().to_ascii_lowercase();
        matches!(low.as_str(), "blocked" | "needs-human" | "needs_human")
    });
    if has_blocked {
        return TicketStatus::Blocked;
    }
    let has_in_progress = labels.iter().any(|l| {
        let low = l.trim().to_ascii_lowercase();
        low.starts_with("runbook:")
            || matches!(
                low.as_str(),
                "in_progress" | "in-progress" | "wip" | "working"
            )
    });
    if has_in_progress {
        return TicketStatus::InProgress;
    }
    TicketStatus::Open
}

/// Canonical OwO v2 baseline daemon `(service_id, display_name)` table for the System Monitor fleet.
///
/// Live fleet sampling ([`map_service_health_to_daemons_with_sampler`]) additionally appends
/// `owo-mux` (self process) and `owo-printd` (`service_id = "print"`).
pub const CANONICAL_DAEMONS: [(&str, &str); 7] = [
    ("owod", "owod"),
    ("ptyd", "owo-ptyd"),
    ("auth", "owo-authd"),
    ("buddy", "owo-buddyd"),
    ("hw", "owo-hw-broker"),
    ("speak", "owo-speak"),
    ("macros", "owo-macros"),
];

/// Per-core, Apple Silicon P/E cluster, and overall CPU utilization sample (`0..=100` percent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuSample {
    pub overall_pct: u8,
    pub per_core: Vec<u8>,
    pub p_core_count: u8,
    pub e_core_count: u8,
    pub p_core_pct: Option<u8>,
    pub e_core_pct: Option<u8>,
}

/// Real host RAM breakdown in GiB matching macOS Activity Monitor (`app + wired + compressed`).
///
/// Field mapping kept compatible with `MonitorSnapshot`:
/// - `active_gb` = App Memory (`(internal - purgeable) * page_size`)
/// - `wired_gb` = Wired Memory (`wire * page_size`)
/// - `cached_gb` = Compressed Memory (`compressor * page_size`)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemorySample {
    pub used_pct: u8,
    pub active_gb: f32,
    pub wired_gb: f32,
    pub cached_gb: f32,
    pub total_gb: f32,
}

/// Real root filesystem and optional external mounted volume capacity snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct VolumesSample {
    pub sys_ssd_used_gb: f32,
    pub sys_ssd_total_gb: f32,
    pub ssd_used_pct: u8,
    pub ext_ssd_name: Option<String>,
    pub ext_ssd_used_gb: f32,
    pub ext_ssd_total_tb: f32,
}

/// Result of an owner-projected ticket read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuesRefresh {
    pub tickets: Vec<TicketEntry>,
    pub empty_message: String,
}

/// Projection of one live `owo-ptyd` session returned by `session_list` for hot-reload attach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LivePtySessionMeta {
    pub session_id: String,
    pub title: String,
    pub folder_id: Option<String>,
    pub host: String,
    pub workspace: String,
    pub cwd: Option<PathBuf>,
    pub live: bool,
    pub disconnected: bool,
    pub link_state: SessionLinkState,
    pub child_pid: Option<u32>,
    pub command: Option<String>,
    pub agent_profile: Option<String>,
    pub title_pinned: bool,
}

/// Projection of one `owo-ptyd` folder returned by `folder_list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LivePtyFolderMeta {
    pub folder_id: String,
    pub name: String,
    pub sort_order: i64,
}

/// Session descriptor passed to [`LiveDataPoller`] for 2-second off-thread descendant `ps`
/// unwrapping and Layer B bounded local transcript CTX discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPollTarget {
    pub session_id: String,
    pub child_pid: Option<u32>,
    pub cwd: Option<PathBuf>,
    pub command: Option<String>,
    pub agent_profile: Option<String>,
    /// True while explicit telemetry (`ptyd.telemetry` / `ptyd.usage`) owns this session:
    /// skips `ps` descendant unwrapping, open-FD inspection, and JSONL Layer B probing.
    pub explicit_telemetry_active: bool,
}

/// Parsed single row from `ps -Ao pid=,ppid=,args=`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PsProcEntry {
    pub pid: u32,
    pub ppid: u32,
    pub program: String,
    pub args: Vec<String>,
}

/// Maps a wire `owo-ptyd` `link_state` string (`connected`/`local`, `reconnecting`/`degraded`,
/// `disconnected`/`offline`) into a canonical [`SessionLinkState`].
#[must_use]
pub(crate) fn parse_ptyd_link_state(raw: Option<&str>) -> SessionLinkState {
    match raw
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "reconnecting" | "degraded" => SessionLinkState::Reconnecting,
        "disconnected" | "offline" => SessionLinkState::Disconnected,
        _ => SessionLinkState::Connected,
    }
}

/// Non-blocking update emitted by [`LiveDataPoller`] and drained on the render/runtime side.
#[derive(Debug, Clone)]
pub enum LiveDataUpdate {
    SystemMetrics {
        cpu: Option<CpuSample>,
        memory: Option<MemorySample>,
        volumes: Option<VolumesSample>,
    },
    WorkspaceFiles {
        cwd: PathBuf,
        files: Vec<ArtifactEntry>,
    },
    SessionArtifacts {
        session_id: String,
        cwd: PathBuf,
        files: Vec<ArtifactEntry>,
    },
    GithubIssues {
        cwd: PathBuf,
        refresh: IssuesRefresh,
        updated_unix_ms: u64,
    },
    SessionGithubIssues {
        session_id: String,
        cwd: PathBuf,
        refresh: IssuesRefresh,
        updated_unix_ms: u64,
    },
    CliAuthProviders(Vec<AuthProviderSummary>),
    SessionAgentTelemetry {
        session_id: String,
        agent_profile: String,
        ctx_pct: Option<u8>,
        model: Option<String>,
        quota: Option<ProviderQuotaReading>,
        live_cwd: Option<PathBuf>,
    },
    ProviderQuota(ProviderQuotaReading),
    TccScopePaused {
        session_id: String,
        cwd: PathBuf,
        folder: TccProtectedFolder,
        reason: TccGateBlockReason,
    },
}

/// Formats a plain-English paused status banner for a TCC-gated folder scope.
#[must_use]
pub(crate) fn format_tcc_paused_status(
    folder: TccProtectedFolder,
    reason: TccGateBlockReason,
) -> String {
    let label = folder.display_name().unwrap_or("Protected folder");
    match reason {
        TccGateBlockReason::DrUnaudited => format!(
            "{label} access paused (code signature not yet verified). Press ⌘R to audit & unlock, or open ⌘M Health."
        ),
        TccGateBlockReason::DrUnstable => format!(
            "{label} access paused (unstable code signature). Open ⌘M Health to re-audit & unlock."
        ),
        TccGateBlockReason::PermissionUnapproved => format!(
            "{label} access paused. Press ⌘R or open ⌘M Health to unlock {label} Access."
        ),
        TccGateBlockReason::EpermLatched => format!(
            "{label} access paused (macOS denied access). Open ⌘M Health to unlock {label} Access."
        ),
        TccGateBlockReason::PermissionDenied => format!(
            "{label} access denied in macOS Privacy settings. Open ⌘M Health to unlock {label} Access."
        ),
        TccGateBlockReason::PermissionNotDetermined => format!(
            "{label} access not yet granted. Open ⌘M Health to unlock {label} Access."
        ),
        TccGateBlockReason::PermissionRestricted => format!(
            "{label} access restricted by macOS policy. Open ⌘M Health to inspect permissions."
        ),
    }
}

/// Synchronizes a [`TccScopeGate`] with the merged `permissions.local` / service permission rows.
/// Maps tri-state DR status (`Unstable` when `dev.owo.mux` or any bare daemon failed audit,
/// `Stable` when `dev.owo.mux` is affirmatively `dr_stable == Some(true)`, else `Unaudited`)
/// and aggregates per-folder status fail-closed (most-restrictive wins).
pub(crate) fn sync_tcc_gate_from_permissions(
    gate: &mut TccScopeGate,
    rows: &[PermissionHealthRow],
) {
    let any_unstable = rows.iter().any(|r| {
        r.has_unstable_dr() && (r.bundle_id == "dev.owo.mux" || r.is_bare_daemon)
    });
    let own_verified_stable = rows
        .iter()
        .any(|r| r.dr_stable == Some(true) && r.bundle_id == "dev.owo.mux");
    let dr_state = if any_unstable {
        TccDrState::Unstable
    } else if own_verified_stable {
        TccDrState::Stable
    } else {
        TccDrState::Unaudited
    };

    let mut aggregated: BTreeMap<TccProtectedFolder, (TccScopePermission, bool)> = BTreeMap::new();
    for row in rows {
        if !matches!(
            row.bundle_id.as_str(),
            "dev.owo.mux" | "dev.owo.ptyd" | "dev.owo.authd" | "dev.owo.auth-probe"
        ) {
            continue;
        }
        let Some(folder) = TccProtectedFolder::from_permission_slug(&row.id) else {
            continue;
        };
        let latched = row.status != "granted"
            && (row.latched || matches!(row.status.as_str(), "latched" | "paused"));
        let perm = if row.status == "granted" && !row.has_unstable_dr() {
            TccScopePermission::Granted
        } else {
            TccScopePermission::parse_status(&row.status)
        };
        let next = aggregate_scope_permission(aggregated.get(&folder).copied(), perm, latched);
        aggregated.insert(folder, next);
    }

    gate.apply_permission_snapshot(dr_state, &aggregated);
}

/// Returns the local machine's short hostname (stripping `.local`), falling back to `"localhost"`.
#[must_use]
pub fn local_hostname() -> String {
    LiveMacOsHostProbe.local_hostname()
}

/// Extracts a concise session/workspace display name from a working directory path.
#[must_use]
pub fn workspace_name_from_cwd(cwd: &Path) -> String {
    cwd.file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| "shell".to_owned(), str::to_owned)
}

/// Resolves the current user's `$HOME` directory via [`HostProbePort`].
#[must_use]
pub(crate) fn user_home_dir_with_probe<P: HostProbePort + ?Sized>(probe: &P) -> Option<PathBuf> {
    probe.env_var_os("HOME").map(PathBuf::from)
}

/// Resolves the current user's `$HOME` directory via environment variable (never hardcoded paths).
#[must_use]
pub(crate) fn user_home_dir() -> Option<PathBuf> {
    user_home_dir_with_probe(&LiveMacOsHostProbe)
}

/// Returns current wall-clock Unix timestamp in milliseconds (0 if system clock predates epoch).
#[must_use]
pub(crate) fn current_unix_ms() -> u64 {
    LiveMacOsHostProbe.unix_now_ms()
}

pub use owo_ctl::artifacts::format_relative_age;

/// Formats a remaining TTL duration in milliseconds into a compact human string (`14m`, `4h`, `28d`).
#[must_use]
pub(crate) fn format_ttl_remaining(expires_at_unix_ms: Option<u64>, now_unix_ms: u64) -> String {
    let Some(exp) = expires_at_unix_ms else {
        return "—".to_owned();
    };
    if exp <= now_unix_ms {
        return "expired".to_owned();
    }
    let rem_secs = (exp - now_unix_ms) / 1_000;
    if rem_secs < 60 {
        format!("{rem_secs}s")
    } else if rem_secs < 3_600 {
        format!("{}m", rem_secs / 60)
    } else if rem_secs < 86_400 {
        format!("{}h", rem_secs / 3_600)
    } else {
        format!("{}d", rem_secs / 86_400)
    }
}

/// Lock-free cache of the most recent Apple Silicon `(overall, p_pct, e_pct)` sample so
/// `terminal_pane.rs` renders `P:X% E:Y%` without altering `TelemetryStripData` layout.
static LATEST_CPU_CLUSTER_PACKED: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

fn store_latest_cpu_cluster(overall: u8, p_pct: Option<u8>, e_pct: Option<u8>) {
    use std::sync::atomic::Ordering;
    match (p_pct, e_pct) {
        (Some(p), Some(e)) => {
            let packed = 0x8000_0000_u32
                | (u32::from(overall.min(100)) << 16)
                | (u32::from(p.min(100)) << 8)
                | u32::from(e.min(100));
            LATEST_CPU_CLUSTER_PACKED.store(packed, Ordering::Release);
        }
        _ => {
            LATEST_CPU_CLUSTER_PACKED.store(0, Ordering::Release);
        }
    }
}

/// Returns the most recently sampled Apple Silicon `(p_core_pct, e_core_pct)` when its overall
/// CPU% matches `expected_overall_pct`, or `None` on homogeneous / synthetic snapshots.
#[must_use]
pub(crate) fn latest_cpu_cluster_pcts(expected_overall_pct: u8) -> Option<(u8, u8)> {
    let packed = LATEST_CPU_CLUSTER_PACKED.load(std::sync::atomic::Ordering::Acquire);
    if (packed & 0x8000_0000_u32) == 0 {
        return None;
    }
    let overall = ((packed >> 16) & 0xFF) as u8;
    if overall != expected_overall_pct.min(100) {
        return None;
    }
    let p_pct = ((packed >> 8) & 0xFF) as u8;
    let e_pct = (packed & 0xFF) as u8;
    Some((p_pct, e_pct))
}

/// Returns the cached host Apple Silicon `(p_core_count, e_core_count)` topology from
/// `hw.perflevel0.logicalcpu` / `hw.perflevel1.logicalcpu` (`(0, 0)` on homogeneous/non-macOS).
#[must_use]
pub(crate) fn host_cpu_cluster_topology() -> (u8, u8) {
    LiveMacOsHostProbe.cpu_cluster_topology()
}

/// Computes `(p_core_pct, e_core_pct)` from a per-core percentage slice given Apple Silicon
/// `(p_cores, e_cores)` counts (XNU orders E-cores at `0..e_cores` and P-cores at `e_cores..`).
#[must_use]
pub(crate) fn compute_cluster_pcts_from_per_core(
    per_core: &[u8],
    p_cores: u8,
    e_cores: u8,
) -> Option<(u8, u8)> {
    let p = usize::from(p_cores);
    let e = usize::from(e_cores);
    if p == 0 || e == 0 || p.saturating_add(e) != per_core.len() {
        return None;
    }
    let e_sum: usize = per_core[..e].iter().map(|&v| usize::from(v.min(100))).sum();
    let p_sum: usize = per_core[e..].iter().map(|&v| usize::from(v.min(100))).sum();
    let e_avg = (e_sum / e).min(100) as u8;
    let p_avg = (p_sum / p).min(100) as u8;
    Some((p_avg, e_avg))
}

/// Pure helper computing per-core, optional P/E-cluster, and overall CPU percentages from raw
/// `[user, sys, idle, nice]` tick arrays and optional previous tick baseline.
#[cfg(test)]
#[must_use]
pub(crate) fn compute_cpu_sample(current: &[[u32; 4]], prev: Option<&[[u32; 4]]>) -> Option<CpuSample> {
    compute_cpu_sample_with_topology(current, prev, 0, 0)
}

/// Pure helper computing per-core, Apple Silicon P/E cluster (`hw.perflevel{0,1}`), and overall
/// CPU percentages from raw `[user, sys, idle, nice]` tick arrays.
///
/// On Apple Silicon Darwin XNU, logical CPU indices `0..e_cores` are Efficiency cores and
/// `e_cores..e_cores+p_cores` are Performance cores.
#[must_use]
pub(crate) fn compute_cpu_sample_with_topology(
    current: &[[u32; 4]],
    prev: Option<&[[u32; 4]]>,
    p_cores: u8,
    e_cores: u8,
) -> Option<CpuSample> {
    if current.is_empty() {
        return None;
    }
    let use_delta = prev.is_some_and(|p| p.len() == current.len());
    let mut per_core = Vec::with_capacity(current.len());
    let mut sum_busy = 0u64;
    let mut sum_total = 0u64;
    let e_count = usize::from(e_cores);
    let p_count = usize::from(p_cores);
    let has_clusters =
        p_count > 0 && e_count > 0 && p_count.saturating_add(e_count) == current.len();
    let mut e_busy = 0u64;
    let mut e_total = 0u64;
    let mut p_busy = 0u64;
    let mut p_total = 0u64;

    for (idx, cur) in current.iter().enumerate() {
        let (du, ds, di, dn) = if use_delta {
            let p = prev
                .and_then(|slice| slice.get(idx))
                .copied()
                .unwrap_or(*cur);
            (
                u64::from(cur[0].wrapping_sub(p[0])),
                u64::from(cur[1].wrapping_sub(p[1])),
                u64::from(cur[2].wrapping_sub(p[2])),
                u64::from(cur[3].wrapping_sub(p[3])),
            )
        } else {
            (
                u64::from(cur[0]),
                u64::from(cur[1]),
                u64::from(cur[2]),
                u64::from(cur[3]),
            )
        };
        let busy = du.saturating_add(ds).saturating_add(dn);
        let total = busy.saturating_add(di);
        let pct = busy
            .saturating_mul(100)
            .checked_div(total)
            .map_or(0, |v| v.min(100) as u8);
        per_core.push(pct);
        sum_busy = sum_busy.saturating_add(busy);
        sum_total = sum_total.saturating_add(total);
        if has_clusters {
            if idx < e_count {
                e_busy = e_busy.saturating_add(busy);
                e_total = e_total.saturating_add(total);
            } else {
                p_busy = p_busy.saturating_add(busy);
                p_total = p_total.saturating_add(total);
            }
        }
    }

    let overall_pct = sum_busy
        .saturating_mul(100)
        .checked_div(sum_total)
        .map_or(0, |v| v.min(100) as u8);
    let (p_core_pct, e_core_pct) = if has_clusters {
        let p_pct = p_busy
            .saturating_mul(100)
            .checked_div(p_total)
            .map_or(0, |v| v.min(100) as u8);
        let e_pct = e_busy
            .saturating_mul(100)
            .checked_div(e_total)
            .map_or(0, |v| v.min(100) as u8);
        (Some(p_pct), Some(e_pct))
    } else {
        (None, None)
    };
    Some(CpuSample {
        overall_pct,
        per_core,
        p_core_count: if has_clusters { p_cores } else { 0 },
        e_core_count: if has_clusters { e_cores } else { 0 },
        p_core_pct,
        e_core_pct,
    })
}

/// Pure Activity Monitor RAM calculator:
/// `app = (internal - purgeable) * page_size`, `wired = wire * page_size`,
/// `compressed = compressor * page_size`, `used = app + wired + compressed`.
#[must_use]
pub(crate) fn compute_activity_monitor_memory(
    total_bytes: u64,
    internal_pages: u32,
    purgeable_pages: u32,
    wire_pages: u32,
    compressor_pages: u32,
    page_size: u64,
) -> Option<MemorySample> {
    if total_bytes == 0 || page_size == 0 {
        return None;
    }
    let app_bytes =
        u64::from(internal_pages.saturating_sub(purgeable_pages)).saturating_mul(page_size);
    let wired_bytes = u64::from(wire_pages).saturating_mul(page_size);
    let compressed_bytes = u64::from(compressor_pages).saturating_mul(page_size);
    let used_bytes = app_bytes
        .saturating_add(wired_bytes)
        .saturating_add(compressed_bytes)
        .min(total_bytes);
    let used_pct = used_bytes
        .saturating_mul(100)
        .checked_div(total_bytes)
        .map_or(0, |v| v.min(100) as u8);
    let gib = (1024.0_f64 * 1024.0 * 1024.0) as f32;
    Some(MemorySample {
        used_pct,
        active_gb: (app_bytes as f32) / gib,
        wired_gb: (wired_bytes as f32) / gib,
        cached_gb: (compressed_bytes as f32) / gib,
        total_gb: ((total_bytes as f32) / gib).max(1.0),
    })
}

/// Samples per-core CPU utilization (`C0..CN`) and overall CPU % through [`HostProbePort`].
pub(crate) fn sample_cpu_cores_with_probe<P: HostProbePort + ?Sized>(
    probe: &P,
    prev: &mut Option<Vec<[u32; 4]>>,
) -> Option<CpuSample> {
    let cur = probe.sample_cpu_ticks()?;
    let (p_cores, e_cores) = probe.cpu_cluster_topology();
    let sample = compute_cpu_sample_with_topology(&cur, prev.as_deref(), p_cores, e_cores);
    if let Some(ref s) = sample {
        store_latest_cpu_cluster(s.overall_pct, s.p_core_pct, s.e_core_pct);
    }
    *prev = Some(cur);
    sample
}

/// Samples root filesystem capacity and any mounted external volume through [`HostProbePort`].
#[must_use]
pub(crate) fn sample_volumes_with_probe<P: HostProbePort + ?Sized>(
    probe: &P,
) -> Option<VolumesSample> {
    let (sys_used_gb, sys_total_gb, ssd_used_pct) = probe.statvfs_usage(Path::new("/"))?;
    let mut ext_ssd_name: Option<String> = None;
    let mut ext_ssd_used_gb: f32 = 0.0;
    let mut ext_ssd_total_tb: f32 = 0.0;
    let mut best_ext_gb: f32 = 0.0;

    // Build macOS mount-root path dynamically without embedding forbidden path literals (ADR-0002).
    let mounts_dir = Path::new("/").join("Volumes");
    if let Ok(entries) = probe.read_dir(&mounts_dir) {
        for entry in entries {
            let Some(name_str) = entry.file_name.to_str() else {
                continue;
            };
            if name_str.is_empty() || name_str.starts_with('.') {
                continue;
            }
            if let Ok(meta) = probe.symlink_metadata(&entry.path) {
                if meta.is_symlink() {
                    if let Ok(target) = probe.read_link(&entry.path) {
                        if target == Path::new("/") {
                            continue;
                        }
                    }
                }
            }
            if let Some((used_gb, total_gb, _)) = probe.statvfs_usage(&entry.path) {
                if total_gb > best_ext_gb {
                    best_ext_gb = total_gb;
                    ext_ssd_name = Some(name_str.to_owned());
                    ext_ssd_used_gb = used_gb;
                    ext_ssd_total_tb = total_gb / 1000.0;
                }
            }
        }
    }

    Some(VolumesSample {
        sys_ssd_used_gb: sys_used_gb,
        sys_ssd_total_gb: sys_total_gb,
        ssd_used_pct,
        ext_ssd_name,
        ext_ssd_used_gb,
        ext_ssd_total_tb,
    })
}

const MAX_PARSED_GH_ISSUES: usize = 100;

fn is_valid_github_slug_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validates and normalizes a GitHub `"owner/repo"` slug (stripping optional `.git`).
#[must_use]
pub(crate) fn validate_github_repo_slug(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('/');
    let mut parts = trimmed.split('/');
    let owner = parts.next()?;
    let raw_repo = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let repo = raw_repo.strip_suffix(".git").unwrap_or(raw_repo);
    if !is_valid_github_slug_segment(owner) || !is_valid_github_slug_segment(repo) {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

/// Parses `gh issue list --json number,title,state,labels,body,url` JSON into [`TicketEntry`]s.
pub(crate) fn parse_gh_issues_json(
    raw_json: &str,
    fallback_repo: Option<&str>,
) -> Result<Vec<TicketEntry>, String> {
    let parsed: Value =
        serde_json::from_str(raw_json).map_err(|e| format!("invalid gh issue JSON: {e}"))?;
    let items = parsed
        .as_array()
        .ok_or_else(|| "expected JSON array from gh issue list".to_owned())?;
    let mut out = Vec::with_capacity(items.len().min(MAX_PARSED_GH_ISSUES));
    for item in items.iter().take(MAX_PARSED_GH_ISSUES) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                obj.get("number")
                    .and_then(Value::as_u64)
                    .map(|num| format!("#{num}"))
            })
        else {
            continue;
        };
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("(untitled)")
            .to_owned();
        let url = obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| {
                (s.starts_with("https://") || s.starts_with("http://"))
                    && !s.chars().any(|c| c.is_control() || c.is_whitespace())
            })
            .map(ToOwned::to_owned);
        let labels: Vec<String> = obj
            .get("labels")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|l| {
                        l.as_object()
                            .and_then(|o| o.get("name"))
                            .and_then(Value::as_str)
                            .or_else(|| l.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let raw_state = obj
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("open")
            .to_ascii_lowercase();
        let status = classify_ticket_status(&raw_state, &labels)
            .as_str()
            .to_owned();
        let repo = url
            .as_deref()
            .and_then(extract_repo_from_github_url)
            .or_else(|| {
                obj.get("repo")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                    .and_then(|s| {
                        if s.contains('/') {
                            validate_github_repo_slug(s)
                        } else {
                            Some(s.to_owned())
                        }
                    })
            })
            .or_else(|| fallback_repo.map(ToOwned::to_owned))
            .unwrap_or_default();
        let body = obj
            .get("body")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("No description provided.")
            .to_owned();
        out.push(TicketEntry {
            id,
            title,
            status,
            repo,
            body,
            labels,
            url,
            ..TicketEntry::default()
        });
    }
    Ok(out)
}

pub(crate) fn extract_repo_from_github_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))?;
    let path_only = rest.split(['?', '#']).next()?;
    let mut parts = path_only.split('/');
    let owner = parts.next()?;
    let raw_repo = parts.next()?;
    let repo = raw_repo.strip_suffix(".git").unwrap_or(raw_repo);
    if !is_valid_github_slug_segment(owner) || !is_valid_github_slug_segment(repo) {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

/// Parses a GitHub `origin` remote URL (`git@github.com:owner/repo.git`,
/// `https://github.com/owner/repo.git`, `ssh://git@github.com/owner/repo.git`) into `"owner/repo"`.
#[must_use]
pub(crate) fn parse_github_remote_url(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("git@github.com:")
        .or_else(|| trimmed.strip_prefix("ssh://git@github.com/"))
        .or_else(|| trimmed.strip_prefix("https://github.com/"))
        .or_else(|| trimmed.strip_prefix("http://github.com/"))?;
    let path_only = rest.split(['?', '#']).next()?;
    validate_github_repo_slug(path_only)
}

fn observe_mux_io_err_with_symlink<P: HostProbePort + ?Sized>(
    probe: &P,
    gate: &mut TccScopeGate,
    primary: &Path,
    fallback: Option<&Path>,
    err: &std::io::Error,
) -> Option<TccProtectedFolder> {
    if !is_permission_denied_io_error(err) {
        return None;
    }
    gate.observe_io_error(primary, err)
        .or_else(|| fallback.and_then(|p| gate.observe_io_error(p, err)))
        .or_else(|| {
            probe.read_link(primary).ok().and_then(|target| {
                let resolved = if target.is_absolute() {
                    target
                } else {
                    primary.parent().map_or(target.clone(), |p| p.join(&target))
                };
                gate.observe_io_error(&resolved, err)
            })
        })
}

fn canonicalize_and_gate<P: HostProbePort + ?Sized>(
    probe: &P,
    path: &Path,
    mut gate: Option<&mut TccScopeGate>,
) -> Result<PathBuf, (TccProtectedFolder, TccGateBlockReason)> {
    if let Some(ref mut g) = gate {
        if let TccGateDecision::Paused { folder, reason } = g.gate_path(path) {
            return Err((folder, reason));
        }
    }
    match probe.canonicalize(path) {
        Ok(canon) => {
            if let Some(ref mut g) = gate {
                if canon != path {
                    if let TccGateDecision::Paused { folder, reason } = g.gate_path(&canon) {
                        return Err((folder, reason));
                    }
                }
            }
            Ok(canon)
        }
        Err(err) => {
            if let Some(ref mut g) = gate {
                if let Some(folder) = observe_mux_io_err_with_symlink(probe, g, path, None, &err) {
                    return Err((folder, TccGateBlockReason::EpermLatched));
                }
            }
            Ok(path.to_path_buf())
        }
    }
}

pub(crate) fn scan_workspace_artifacts_with_probe<P: HostProbePort + ?Sized>(
    probe: &P,
    cwd: &Path,
    artifacts_dir: &str,
    max_items: usize,
    mut gate: Option<&mut TccScopeGate>,
) -> Result<Vec<ArtifactEntry>, (TccProtectedFolder, TccGateBlockReason)> {
    if max_items == 0 || is_placeholder_cwd(cwd) {
        return Ok(Vec::new());
    }
    let canon_cwd = canonicalize_and_gate(probe, cwd, gate.as_deref_mut())?;
    let dir_name = artifacts_dir.trim();
    let effective_dir = if dir_name.is_empty() {
        DEFAULT_ARTIFACTS_DIR
    } else {
        dir_name
    };
    let rel_or_abs = Path::new(effective_dir);
    let mut candidate_dirs: Vec<PathBuf> = Vec::with_capacity(2);
    if rel_or_abs.is_absolute() {
        let _ = canonicalize_and_gate(probe, rel_or_abs, gate.as_deref_mut())?;
        candidate_dirs.push(rel_or_abs.to_path_buf());
    } else {
        let workspace_root = resolve_workspace_root_with_probe(probe, &canon_cwd);
        if let Some(ref mut g) = gate {
            if let TccGateDecision::Paused { folder, reason } = g.gate_path(&workspace_root) {
                return Err((folder, reason));
            }
        }
        candidate_dirs.push(cwd.join(rel_or_abs));
        candidate_dirs.push(workspace_root.join(rel_or_abs));
    }

    let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut items: Vec<(u64, String, &'static str, PathBuf)> = Vec::new();
    for dir in candidate_dirs {
        if let Some(ref mut g) = gate {
            if let TccGateDecision::Paused { folder, reason } = g.gate_path(&dir) {
                return Err((folder, reason));
            }
        }
        let canon_dir = match probe.canonicalize(&dir) {
            Ok(c) => c,
            Err(err) => {
                if let Some(ref mut g) = gate {
                    if let Some(folder) =
                        observe_mux_io_err_with_symlink(probe, g, &dir, Some(&canon_cwd), &err)
                    {
                        return Err((folder, TccGateBlockReason::EpermLatched));
                    }
                }
                continue;
            }
        };
        if let Some(ref mut g) = gate {
            if canon_dir != dir {
                if let TccGateDecision::Paused { folder, reason } = g.gate_path(&canon_dir) {
                    return Err((folder, reason));
                }
            }
        }
        if !visited_dirs.insert(canon_dir.clone()) {
            continue;
        }
        let entries = match probe.read_dir(&dir) {
            Ok(rd) => rd,
            Err(err) => {
                if let Some(ref mut g) = gate {
                    if let Some(folder) =
                        observe_mux_io_err_with_symlink(probe, g, &canon_dir, Some(&dir), &err)
                    {
                        return Err((folder, TccGateBlockReason::EpermLatched));
                    }
                }
                continue;
            }
        };
        for entry in entries {
            let Some(name_str) = entry.file_name.to_str() else {
                continue;
            };
            if name_str.is_empty() || name_str.starts_with('.') {
                continue;
            }
            let full = entry.path;
            let Ok(meta) = probe.symlink_metadata(&full) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Some(kind) = artifact_kind_from_path(&full) else {
                continue;
            };
            let dedup_key = probe.canonicalize(&full).unwrap_or_else(|_| full.clone());
            if !seen_paths.insert(dedup_key) {
                continue;
            }
            let mtime_secs = meta.modified_unix_secs().unwrap_or(0);
            items.push((mtime_secs, name_str.to_owned(), kind, full));
        }
    }

    if let Some(ref mut g) = gate {
        g.observe_success(&canon_cwd);
        g.observe_success(cwd);
    }
    let now_secs = probe.unix_now_ms() / 1_000;
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(items
        .into_iter()
        .take(max_items)
        .map(|(mtime_secs, title, kind, path)| {
            let updated_label = if mtime_secs == 0 {
                "—".to_owned()
            } else if now_secs >= mtime_secs {
                format_relative_age(now_secs.saturating_sub(mtime_secs))
            } else {
                "just now".to_owned()
            };
            ArtifactEntry {
                title,
                kind: kind.to_owned(),
                updated_label,
                preview: String::new(),
                path: Some(path),
                remote_ref: None,
            }
        })
        .collect())
}

/// Parses a local markdown issue tracker (`docs/agents/issue-tracker.md`) supporting both
/// markdown tables (`| #12 | Title | open | labels |`) and checklist items (`- [ ] #12 Title`).
#[must_use]
pub(crate) fn parse_issue_tracker_markdown(content: &str, repo_label: &str) -> Vec<TicketEntry> {
    let mut tickets = Vec::new();
    let mut next_seq = 1usize;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // Markdown table row: `| ID | Title | Status | Labels (optional) |`
        if line.starts_with('|') && line.ends_with('|') {
            let cells: Vec<&str> = line
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect();
            if cells.len() < 2 {
                continue;
            }
            // Skip separator rows (`|---|---|`) and header rows (`| ID | Title | ... |`).
            if cells.iter().all(|c| {
                !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':' | ' '))
            }) {
                continue;
            }
            let first_low = cells[0].to_ascii_lowercase();
            if matches!(first_low.as_str(), "id" | "#" | "ticket" | "issue") {
                continue;
            }
            let id = cells[0].trim_matches('`').to_owned();
            let title = cells[1].to_owned();
            if id.is_empty() || title.is_empty() {
                continue;
            }
            let raw_state = cells.get(2).copied().unwrap_or("open");
            let labels: Vec<String> = cells
                .get(3)
                .map(|raw| {
                    raw.split(',')
                        .map(|s| s.trim().trim_matches('`').to_owned())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let status = classify_ticket_status(raw_state, &labels)
                .as_str()
                .to_owned();
            tickets.push(TicketEntry {
                id,
                title,
                status,
                repo: repo_label.to_owned(),
                body: "Local ticket from issue-tracker.md".to_owned(),
                labels,
                url: None,
                ..TicketEntry::default()
            });
            continue;
        }

        // Markdown checklist item: `- [ ] #12 Title` or `- [x] #13 Title`
        let checklist = line
            .strip_prefix("- [ ] ")
            .or_else(|| line.strip_prefix("* [ ] "))
            .map(|rest| ("open", rest))
            .or_else(|| {
                line.strip_prefix("- [x] ")
                    .or_else(|| line.strip_prefix("- [X] "))
                    .or_else(|| line.strip_prefix("* [x] "))
                    .or_else(|| line.strip_prefix("* [X] "))
                    .map(|rest| ("closed", rest))
            });
        if let Some((raw_state, rest)) = checklist {
            let trimmed = rest.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (id, title) = match trimmed.split_once(char::is_whitespace) {
                Some((first, tail)) if first.starts_with('#') || first.contains('-') => {
                    (first.trim_matches('*').trim_matches('`').to_owned(), tail.trim().to_owned())
                }
                _ => {
                    let generated = format!("#{next_seq}");
                    next_seq += 1;
                    (generated, trimmed.to_owned())
                }
            };
            if title.is_empty() {
                continue;
            }
            tickets.push(TicketEntry {
                id,
                title,
                status: classify_ticket_status(raw_state, &[]).as_str().to_owned(),
                repo: repo_label.to_owned(),
                body: "Local ticket from issue-tracker.md".to_owned(),
                labels: Vec::new(),
                url: None,
                ..TicketEntry::default()
            });
        }
    }

    tickets
}

fn parse_local_ticket_file<P: HostProbePort + ?Sized>(
    probe: &P,
    path: &Path,
    repo_label: &str,
) -> Option<TicketEntry> {
    let stem = path.file_stem()?.to_str()?.trim();
    if stem.is_empty() || stem.starts_with('.') {
        return None;
    }
    let content = probe.read_to_string(path).ok()?;
    let mut title: Option<String> = None;
    let mut raw_state = "open".to_owned();
    let mut labels: Vec<String> = Vec::new();
    for line in content.lines().take(24) {
        let trimmed = line.trim();
        if title.is_none() {
            if let Some(h) = trimmed.strip_prefix("# ") {
                let t = h.trim();
                if !t.is_empty() {
                    title = Some(t.to_owned());
                    continue;
                }
            }
        }
        let lower = trimmed.to_ascii_lowercase();
        if let Some(val) = lower
            .strip_prefix("status:")
            .or_else(|| lower.strip_prefix("state:"))
        {
            let v = val.trim();
            if !v.is_empty() {
                raw_state = v.to_owned();
            }
        } else if lower.starts_with("labels:") {
            if let Some((_, raw_labels)) = trimmed.split_once(':') {
                labels = raw_labels
                    .trim()
                    .trim_matches(|c| c == '[' || c == ']')
                    .split(',')
                    .map(|s| s.trim().trim_matches('"').trim_matches('\'').to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
        }
    }
    let id = if stem.chars().all(|c| c.is_ascii_digit()) {
        format!("#{stem}")
    } else {
        stem.to_owned()
    };
    let status = classify_ticket_status(&raw_state, &labels)
        .as_str()
        .to_owned();
    let body = content.trim().to_owned();
    Some(TicketEntry {
        id,
        title: title.unwrap_or_else(|| stem.to_owned()),
        status,
        repo: repo_label.to_owned(),
        body: if body.is_empty() {
            "No description provided.".to_owned()
        } else {
            body
        },
        labels,
        url: None,
        ..TicketEntry::default()
    })
}

/// Returns `true` when `cwd` (or its enclosing git workspace root) contains a local markdown
/// ticket source (`docs/agents/issue-tracker.md` or a `tickets/` directory with at least one
/// `.md` file). Callers MUST ensure `cwd` is cleared by [`TccScopeGate`] first.
#[must_use]
pub(crate) fn has_local_ticket_source_with_probe<P: HostProbePort + ?Sized>(
    probe: &P,
    cwd: &Path,
) -> bool {
    if is_placeholder_cwd(cwd) {
        return false;
    }
    let root = resolve_workspace_root_with_probe(probe, cwd);
    for base in [cwd, root.as_path()] {
        let tracker = base.join("docs").join("agents").join("issue-tracker.md");
        if probe.metadata(&tracker).is_ok_and(|m| m.is_file()) {
            return true;
        }
        let tickets_dir = base.join("tickets");
        if probe.metadata(&tickets_dir).is_ok_and(|m| m.is_dir()) {
            if let Ok(entries) = probe.read_dir(&tickets_dir) {
                let has_md = entries.into_iter().any(|e| {
                    probe.metadata(&e.path).is_ok_and(|m| m.is_file())
                        && e.path
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                });
                if has_md {
                    return true;
                }
            }
        }
    }
    false
}

/// Returns `true` when `cwd` is inside a git repository or contains local markdown tickets.
/// Callers MUST ensure `cwd` is cleared by [`TccScopeGate`] before invoking.
#[must_use]
pub(crate) fn workspace_has_ticket_source_with_probe<P: HostProbePort + ?Sized>(
    probe: &P,
    cwd: &Path,
) -> bool {
    !is_placeholder_cwd(cwd)
        && (resolve_git_repo_root_with_probe(probe, cwd).is_some()
            || has_local_ticket_source_with_probe(probe, cwd))
}

/// Scans `cwd` (and its enclosing git workspace root) for local tickets in
/// `docs/agents/issue-tracker.md` or `tickets/*.md`.
/// Returns `Some(tickets)` if a local ticket source exists, or `None` to fall back to GitHub.
#[must_use]
pub(crate) fn scan_local_tickets_with_probe<P: HostProbePort + ?Sized>(
    probe: &P,
    cwd: &Path,
) -> Option<Vec<TicketEntry>> {
    if is_placeholder_cwd(cwd) {
        return None;
    }
    let root = resolve_workspace_root_with_probe(probe, cwd);
    let repo_label = workspace_name_from_cwd(&root);

    for base in [cwd, root.as_path()] {
        let tracker = base.join("docs").join("agents").join("issue-tracker.md");
        if probe.metadata(&tracker).is_ok_and(|m| m.is_file()) {
            if let Ok(content) = probe.read_to_string(&tracker) {
                return Some(parse_issue_tracker_markdown(&content, &repo_label));
            }
        }
    }

    for base in [cwd, root.as_path()] {
        let tickets_dir = base.join("tickets");
        if probe.metadata(&tickets_dir).is_ok_and(|m| m.is_dir()) {
            let Ok(entries) = probe.read_dir(&tickets_dir) else {
                continue;
            };
            let mut md_paths: Vec<PathBuf> = entries
                .into_iter()
                .map(|e| e.path)
                .filter(|p| {
                    probe.metadata(p).is_ok_and(|m| m.is_file())
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                })
                .collect();
            md_paths.sort();
            let tickets: Vec<TicketEntry> = md_paths
                .iter()
                .filter_map(|p| parse_local_ticket_file(probe, p, &repo_label))
                .collect();
            return Some(tickets);
        }
    }

    None
}

pub(crate) fn fetch_workspace_tickets_with_probe<P: HostProbePort + ?Sized>(
    probe: &P,
    cwd: &Path,
    mut gate: Option<&mut TccScopeGate>,
) -> Result<IssuesRefresh, (TccProtectedFolder, TccGateBlockReason)> {
    let canon_cwd = canonicalize_and_gate(probe, cwd, gate.as_deref_mut())?;
    let root = resolve_workspace_root_with_probe(probe, &canon_cwd);
    if let Some(ref mut g) = gate {
        if let TccGateDecision::Paused { folder, reason } = g.gate_path(&root) {
            return Err((folder, reason));
        }
    }

    if let Some(tickets) = scan_local_tickets_with_probe(probe, &canon_cwd) {
        if let Some(ref mut g) = gate {
            g.observe_success(&root);
            g.observe_success(&canon_cwd);
            g.observe_success(cwd);
        }
        let empty_message = if tickets.is_empty() {
            "No local tickets".to_owned()
        } else {
            String::new()
        };
        return Ok(IssuesRefresh {
            tickets,
            empty_message,
        });
    }

    let root_str = root.to_string_lossy();
    let (git_ok, git_out, git_err) = match probe.run_readonly_cli(
        "git",
        &["-C", root_str.as_ref(), "remote", "get-url", "origin"],
    ) {
        Ok(out) => (out.success, out.stdout, out.stderr),
        Err(err) => (false, String::new(), err.to_string()),
    };
    if !git_ok && is_permission_denied_message(&git_err) {
        if let Some(ref mut g) = gate {
            if let Some(folder) = g
                .observe_error_message(&root, &git_err)
                .or_else(|| g.observe_error_message(&canon_cwd, &git_err))
                .or_else(|| g.observe_error_message(cwd, &git_err))
            {
                return Err((folder, TccGateBlockReason::EpermLatched));
            }
        }
    }
    let Some(repo) = git_ok
        .then(|| parse_github_remote_url(&git_out))
        .flatten()
    else {
        return Ok(IssuesRefresh {
            tickets: Vec::new(),
            empty_message: "No local tickets or GitHub remote".to_owned(),
        });
    };

    let (gh_ok, gh_out) = match probe.run_readonly_cli(
        "gh",
        &[
            "issue",
            "list",
            "--repo",
            &repo,
            "--limit",
            "30",
            "--json",
            "number,title,state,labels,url",
        ],
    ) {
        Ok(out) => (out.success, out.stdout),
        Err(_) => (false, String::new()),
    };
    if !gh_ok {
        return Ok(IssuesRefresh {
            tickets: Vec::new(),
            empty_message: "GitHub issues unavailable (gh offline or not installed)".to_owned(),
        });
    }

    match parse_gh_issues_json(&gh_out, Some(&repo)) {
        Ok(tickets) => {
            if let Some(ref mut g) = gate {
                g.observe_success(&root);
                g.observe_success(&canon_cwd);
                g.observe_success(cwd);
            }
            let empty_message = if tickets.is_empty() {
                "No open issues".to_owned()
            } else {
                String::new()
            };
            Ok(IssuesRefresh {
                tickets,
                empty_message,
            })
        }
        Err(_) => Ok(IssuesRefresh {
            tickets: Vec::new(),
            empty_message: "Unable to parse GitHub issues".to_owned(),
        }),
    }
}

/// Resolves the enclosing git repository root by walking `dir` and its ancestors for a `.git`
/// directory or git-worktree `.git` file. Returns `None` if `dir` is not inside a git repo.
#[must_use]
pub(crate) fn resolve_git_repo_root_with_probe<P: HostProbePort + ?Sized>(
    probe: &P,
    dir: &Path,
) -> Option<PathBuf> {
    let resolved = probe.canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let start = if probe.metadata(&resolved).is_ok_and(|m| m.is_file()) {
        resolved.parent()?
    } else {
        resolved.as_path()
    };
    for ancestor in start.ancestors() {
        if probe.symlink_metadata(&ancestor.join(".git")).is_ok() {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

/// Resolves the canonical workspace root for `dir`: the enclosing git repo root when inside a
/// repository, or the canonicalized directory path itself otherwise.
#[must_use]
pub(crate) fn resolve_workspace_root_with_probe<P: HostProbePort + ?Sized>(
    probe: &P,
    dir: &Path,
) -> PathBuf {
    resolve_git_repo_root_with_probe(probe, dir)
        .unwrap_or_else(|| probe.canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()))
}

/// Resolves the OwO artifacts directory (`$OWO_HOME/artifacts`, defaulting to `$HOME/.owo/artifacts`).
#[cfg(test)]
#[must_use]
pub(crate) fn resolve_artifacts_dir_with_probe<P: HostProbePort + ?Sized>(
    probe: &P,
    owo_home_override: Option<&Path>,
) -> Option<PathBuf> {
    let base = owo_home_override
        .map(PathBuf::from)
        .or_else(|| probe.env_var_os("OWO_HOME").map(PathBuf::from))
        .or_else(|| user_home_dir_with_probe(probe).map(|h| h.join(".owo")))?;
    Some(base.join("artifacts"))
}

pub use owo_ctl::artifacts::{artifact_kind_from_path, is_external_open_artifact};

fn artifact_kind_from_ref(artifact: &ArtifactRef, path: &Path) -> String {
    if let Some(kind) = artifact_kind_from_path(path) {
        return kind.to_owned();
    }
    let mime = artifact.mime_type.trim().to_ascii_lowercase();
    match mime.as_str() {
        "text/html" => "HTML".to_owned(),
        "text/markdown" => "Markdown".to_owned(),
        "text/plain" => "Text".to_owned(),
        "application/json" => "JSON".to_owned(),
        "application/pdf" => "PDF".to_owned(),
        "image/png" => "PNG".to_owned(),
        m if m.starts_with("image/") => "Image".to_owned(),
        m if m.starts_with("audio/") => "Audio".to_owned(),
        _ => match artifact.kind {
            Some(ArtifactKind::Screenshot) => "PNG".to_owned(),
            Some(ArtifactKind::Log) => "Log".to_owned(),
            Some(ArtifactKind::Audio) => "Audio".to_owned(),
            Some(ArtifactKind::Model) => "Model".to_owned(),
            _ => "Artifact".to_owned(),
        },
    }
}

/// Converts a validated `owo-ctl` [`ArtifactRef`] into a Right Panel [`ArtifactEntry`].
/// Returns `None` fail-closed if [`ArtifactRef::validate`] rejects the handle.
#[must_use]
pub(crate) fn artifact_entry_from_ref(
    artifact: &ArtifactRef,
    updated_unix_ms: Option<u64>,
    now_unix_ms: u64,
) -> Option<ArtifactEntry> {
    if artifact.validate().is_err() {
        return None;
    }
    let path = PathBuf::from(&artifact.path);
    let title = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&artifact.artifact_id)
        .to_owned();
    let kind = artifact_kind_from_ref(artifact, &path);
    let is_remote = artifact
        .host_id
        .as_deref()
        .map(str::trim)
        .is_some_and(|h| !h.is_empty() && !h.eq_ignore_ascii_case("local"));
    let updated_label = match updated_unix_ms {
        Some(ts) => format_relative_age(now_unix_ms.saturating_sub(ts) / 1_000),
        None if is_remote => "remote".to_owned(),
        None => "just now".to_owned(),
    };
    Some(ArtifactEntry {
        title,
        kind,
        updated_label,
        preview: String::new(),
        path: Some(path),
        remote_ref: is_remote.then(|| artifact.clone()),
    })
}

/// Extracts and validates any [`ArtifactRef`] payloads embedded in an `owod` state or event map.
#[must_use]
pub(crate) fn extract_artifact_refs(payload: &Map<String, Value>) -> Vec<ArtifactRef> {
    let mut out = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut push_value = |val: &Value| {
        if let Ok(art) = serde_json::from_value::<ArtifactRef>(val.clone()) {
            if art.validate().is_ok() && seen.insert((art.artifact_id.clone(), art.path.clone())) {
                out.push(art);
            }
        }
    };

    if payload.contains_key("artifact_id") && payload.contains_key("path") {
        push_value(&Value::Object(payload.clone()));
    }
    for key in ["artifact", "result_ref"] {
        if let Some(val) = payload.get(key) {
            push_value(val);
        }
    }
    for key in ["artifacts", "items"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            for val in arr {
                push_value(val);
            }
        }
    }
    out
}

/// Merges live `owod` [`ArtifactRef`] entries (newest first) with `$OWO_HOME/artifacts/` entries,
/// deduplicating by path (or title when path is absent) and capping at `max_items`.
#[must_use]
pub(crate) fn merge_artifacts(
    dir_artifacts: &[ArtifactEntry],
    live_refs: &[ArtifactEntry],
    max_items: usize,
) -> Vec<ArtifactEntry> {
    if max_items == 0 {
        return Vec::new();
    }
    let mut merged = Vec::with_capacity(
        dir_artifacts
            .len()
            .saturating_add(live_refs.len())
            .min(max_items),
    );
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut seen_titles: HashSet<String> = HashSet::new();

    for entry in live_refs.iter().chain(dir_artifacts.iter()) {
        if merged.len() >= max_items {
            break;
        }
        let is_new = match entry.path {
            Some(ref p) => seen_paths.insert(p.clone()),
            None => seen_titles.insert(entry.title.clone()),
        };
        if is_new {
            merged.push(entry.clone());
        }
    }
    merged
}

/// Stateful per-PID CPU% (delta between samples) and physical memory footprint (`mem_mb`)
/// sampler driven strictly by monotonic `now_ms: u64` from [`Clock`] and [`HostProbePort`].
/// Fails closed (`0.0`, `0`) on `EPERM`, exited/invalid PIDs, or unseeded probes.
#[derive(Debug, Default)]
pub struct DaemonProcessSampler {
    prev: HashMap<u32, (u64, u64)>,
}

impl DaemonProcessSampler {
    /// Samples `(cpu_pct, mem_mb)` for `pid` at `now_ms` through `probe`.
    /// First sample for a PID populates `mem_mb` and seeds CPU ticks (`cpu_pct = 0.0`); subsequent
    /// samples compute real delta CPU%. Fails closed `(0.0, 0)` on `EPERM` or invalid/exited PIDs.
    pub fn sample_pid_with_probe<P: HostProbePort + ?Sized>(
        &mut self,
        probe: &P,
        pid: u32,
        now_ms: u64,
    ) -> (f32, u32) {
        let Some(raw) = probe.sample_pid_rusage(pid) else {
            self.prev.remove(&pid);
            return (0.0, 0);
        };
        let mem_mb = u32::try_from(
            ((raw.phys_footprint_bytes as f64) / (1024.0 * 1024.0)).round() as u64,
        )
        .unwrap_or(u32::MAX)
        .max(u32::from(raw.phys_footprint_bytes > 0));

        let cpu_pct = match self.prev.insert(pid, (now_ms, raw.total_ticks)) {
            Some((prev_ms, prev_ticks)) if now_ms > prev_ms => {
                let wall_ns = u128::from(now_ms.saturating_sub(prev_ms)).saturating_mul(1_000_000);
                let delta_ticks = raw.total_ticks.saturating_sub(prev_ticks);
                let (numer, denom) = raw.timebase;
                crate::fps_overlay::compute_cpu_pct_from_ticks(delta_ticks, wall_ns, numer, denom)
            }
            _ => 0.0,
        };
        (cpu_pct, mem_mb)
    }

    /// Drops cached CPU-tick baselines for PIDs that are no longer online.
    pub fn retain_pids(&mut self, active_pids: &HashSet<u32>) {
        self.prev.retain(|pid, _| active_pids.contains(pid));
    }
}

/// Maps an `owod` `service.health` (or `service.list`) JSON result onto the canonical OwO v2
/// daemon rows, returning `(daemons, speak_online)`. Stopped services truthfully show `online: false`.
#[cfg(test)]
#[must_use]
pub(crate) fn map_service_health_to_daemons(
    result: &Map<String, Value>,
    owod_online: bool,
) -> (Vec<DaemonHealthRow>, bool) {
    map_service_health_to_daemons_with_sampler::<LiveMacOsHostProbe>(result, owod_online, None)
}

/// Component metadata cached from `service.component.list` for dynamic `SYSTEM HEALTH & VERSIONS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentHealthMeta {
    pub service_id: String,
    pub display_name: String,
    pub version: Option<String>,
    pub state: Option<String>,
}

/// Checks whether a running `build_commit` matches an expected installed commit (prefix-aware).
#[must_use]
pub(crate) fn commits_match_prefix(running: &str, expected: &str) -> bool {
    let a = running.trim().to_ascii_lowercase();
    let b = expected.trim().to_ascii_lowercase();
    if a.is_empty() || b.is_empty() {
        return true;
    }
    let a_chars: Vec<char> = a.chars().take(7).collect();
    let b_chars: Vec<char> = b.chars().take(7).collect();
    let min_len = a_chars.len().min(b_chars.len());
    a_chars[..min_len] == b_chars[..min_len]
}

/// Maps a service ID to the corresponding `updater:status` `installed_commits` product key.
#[must_use]
pub(crate) fn product_key_for_service(service_id: &str) -> &'static str {
    match service_id {
        "speak" => "speak",
        "macros" => "macros",
        "harness" => "harness",
        "frame" => "frame",
        "print" | "printd" => "print",
        _ => "core",
    }
}

/// Extracts normalized `(product -> commit_sha)` map from an `updater:status` StateTable payload.
#[must_use]
pub(crate) fn extract_installed_commits(payload: &Map<String, Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(commits) = payload.get("installed_commits").and_then(Value::as_object) {
        for (prod, val) in commits {
            if let Some(sha) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                out.insert(prod.to_ascii_lowercase(), sha.to_ascii_lowercase());
            }
        }
    }
    out
}

fn parse_permission_item(
    obj: &Map<String, Value>,
    service_override: Option<&str>,
    default_bundle: &str,
    from_service_permissions: bool,
    from_auth_registry: bool,
) -> Option<PermissionHealthRow> {
    let id = obj
        .get("id")
        .or_else(|| obj.get("permission"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let bundle_id = obj
        .get("bundle_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_bundle)
        .to_owned();
    let service_id = service_override
        .map(str::to_owned)
        .unwrap_or_else(|| service_id_for_bundle(&bundle_id));
    let app_name = obj
        .get("app_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| app_display_name_for_bundle(&bundle_id), str::to_owned);
    let canonical_lbl = canonical_permission_label(id);
    let label = obj
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if canonical_lbl.is_empty() {
            id
        } else {
            canonical_lbl
        })
        .to_owned();
    let required = obj.get("required").and_then(Value::as_bool).unwrap_or(true);
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_ascii_lowercase();
    let requires_restart = obj
        .get("requires_restart")
        .or_else(|| obj.get("requires_app_restart"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let dr_fingerprint = obj
        .get("dr_fingerprint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let is_bare_daemon = detect_bare_daemon(obj, &bundle_id);
    let dr_stable = parse_dr_stable_field(obj, id, dr_fingerprint.is_some());
    let settings_url = obj
        .get("settings_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let latched = status != "granted"
        && (obj
            .get("latched")
            .or_else(|| obj.get("paused"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || matches!(status.as_str(), "latched" | "paused"));
    Some(PermissionHealthRow {
        service_id,
        bundle_id,
        app_name,
        id: id.to_owned(),
        label,
        required,
        status,
        requires_restart,
        dr_stable,
        dr_fingerprint,
        settings_url,
        is_bare_daemon,
        latched,
        from_service_permissions,
        from_auth_registry,
    })
}

/// Parses a single `<svc>:permissions` StateTable payload into canonical [`PermissionHealthRow`]s.
#[must_use]
pub(crate) fn parse_permissions_state_entry(
    service_id: &str,
    payload: &Map<String, Value>,
) -> Vec<PermissionHealthRow> {
    let Some(perms) = payload
        .get("items")
        .and_then(Value::as_array)
        .or_else(|| payload.get("permissions").and_then(Value::as_array))
    else {
        return Vec::new();
    };
    let default_bundle = canonical_bundle_id_for_service(service_id);
    perms
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|obj| parse_permission_item(obj, Some(service_id), &default_bundle, true, false))
        .collect()
}

fn detect_bare_daemon(obj: &Map<String, Value>, bundle_id: &str) -> bool {
    if obj
        .get("is_bare_daemon")
        .or_else(|| obj.get("bare_daemon"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return true;
    }
    if obj
        .get("target_kind")
        .or_else(|| obj.get("kind"))
        .and_then(Value::as_str)
        .is_some_and(|k| k.eq_ignore_ascii_case("daemon") || k.eq_ignore_ascii_case("bare_daemon"))
    {
        return true;
    }
    if obj
        .get("bundle_path")
        .and_then(Value::as_str)
        .is_some_and(|p| (p.contains("/bin/") || p.contains("/libexec/")) && !p.contains(".app"))
    {
        return true;
    }
    is_bare_daemon_bundle_id(bundle_id)
}

fn parse_dr_stable_field(
    obj: &Map<String, Value>,
    perm_id: &str,
    has_fingerprint: bool,
) -> Option<bool> {
    match obj.get("dr_stable").and_then(Value::as_bool) {
        Some(true) => Some(true),
        Some(false) if has_fingerprint || perm_id == "code_signing" => Some(false),
        _ => None,
    }
}

/// Parses an `owo-authd` `auth:permissions.local` `StateTable` payload or `auth.perm_list` /
/// `auth.perm_audit` RPC result (`items[]`, plus optional `latched_folders` / `paused_scopes` and
/// `bare_daemon_warnings` extensions) into canonical [`PermissionHealthRow`]s.
#[must_use]
pub(crate) fn parse_auth_permissions_local(payload: &Map<String, Value>) -> Vec<PermissionHealthRow> {
    let mut rows = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();

    if let Some(items) = payload.get("items").and_then(Value::as_array) {
        for obj in items.iter().filter_map(Value::as_object) {
            let Some(row) = parse_permission_item(obj, None, "dev.owo.mux", false, true) else {
                continue;
            };
            seen.insert((row.bundle_id.clone(), row.id.clone()));
            rows.push(row);
        }
    }

    // Forward-tolerant ingestion of optional top-level `latched_folders` / `paused_scopes`
    // (coordinated with #470).
    for array_key in ["latched_folders", "paused_scopes"] {
        let Some(entries) = payload.get(array_key).and_then(Value::as_array) else {
            continue;
        };
        for entry in entries {
            let (bundle_id, perm_id) = match entry {
                Value::String(s) => {
                    let norm = normalize_folder_scope_slug(s);
                    ("dev.owo.mux".to_owned(), norm)
                }
                Value::Object(obj) => {
                    let raw_perm = obj
                        .get("permission")
                        .or_else(|| obj.get("id"))
                        .or_else(|| obj.get("scope"))
                        .or_else(|| obj.get("folder"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let norm = normalize_folder_scope_slug(raw_perm);
                    let bid = obj
                        .get("bundle_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("dev.owo.mux")
                        .to_owned();
                    (bid, norm)
                }
                _ => continue,
            };
            if perm_id.is_empty() {
                continue;
            }
            if let Some(existing) = rows
                .iter_mut()
                .find(|r| r.bundle_id == bundle_id && r.id == perm_id)
            {
                if existing.status != "granted" {
                    existing.latched = true;
                }
            } else if seen.insert((bundle_id.clone(), perm_id.clone())) {
                let canonical_lbl = canonical_permission_label(&perm_id);
                rows.push(PermissionHealthRow {
                    service_id: service_id_for_bundle(&bundle_id),
                    app_name: app_display_name_for_bundle(&bundle_id),
                    bundle_id,
                    label: if canonical_lbl.is_empty() {
                        perm_id.clone()
                    } else {
                        canonical_lbl.to_owned()
                    },
                    id: perm_id,
                    required: true,
                    status: "paused".to_owned(),
                    requires_restart: false,
                    dr_stable: None,
                    dr_fingerprint: None,
                    settings_url: Some(
                        "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders"
                            .to_owned(),
                    ),
                    is_bare_daemon: false,
                    latched: true,
                    from_service_permissions: false,
                    from_auth_registry: true,
                });
            }
        }
    }

    // Forward-tolerant ingestion of optional top-level `bare_daemon_warnings`.
    if let Some(daemons) = payload.get("bare_daemon_warnings").and_then(Value::as_array) {
        for entry in daemons {
            let (bundle_id, fingerprint) = match entry {
                Value::String(s) if !s.trim().is_empty() => (s.trim().to_owned(), None),
                Value::Object(obj) => {
                    let Some(bid) = obj
                        .get("bundle_id")
                        .or_else(|| obj.get("daemon"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let fp = obj
                        .get("dr_fingerprint")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    (bid.to_owned(), fp)
                }
                _ => continue,
            };
            if let Some(existing) = rows
                .iter_mut()
                .find(|r| r.bundle_id == bundle_id && r.id == "code_signing")
            {
                existing.is_bare_daemon = true;
                existing.dr_stable = Some(false);
            } else if seen.insert((bundle_id.clone(), "code_signing".to_owned())) {
                rows.push(PermissionHealthRow {
                    service_id: service_id_for_bundle(&bundle_id),
                    app_name: app_display_name_for_bundle(&bundle_id),
                    bundle_id,
                    id: "code_signing".to_owned(),
                    label: "Code Signing (DR)".to_owned(),
                    required: true,
                    status: "denied".to_owned(),
                    requires_restart: false,
                    dr_stable: Some(false),
                    dr_fingerprint: fingerprint.or_else(|| Some("bare-daemon".to_owned())),
                    settings_url: Some(
                        "x-apple.systempreferences:com.apple.preference.security?Privacy"
                            .to_owned(),
                    ),
                    is_bare_daemon: true,
                    latched: false,
                    from_service_permissions: false,
                    from_auth_registry: true,
                });
            }
        }
    }

    rows
}

fn normalize_folder_scope_slug(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "documents" | "documents_folder" => "documents_folder".to_owned(),
        "downloads" | "downloads_folder" => "downloads_folder".to_owned(),
        "desktop" | "desktop_folder" => "desktop_folder".to_owned(),
        other => other.to_owned(),
    }
}

fn canonical_permission_dedup_key(row: &PermissionHealthRow) -> (String, String) {
    let canonical_bundle = canonical_bundle_id_for_service(&service_id_for_bundle(&row.bundle_id));
    (canonical_bundle, row.id.clone())
}

/// Unifies canonical `auth:permissions.local` rows with per-service `<svc>:permissions` rows
/// without duplicate entries (normalizing bundle aliases like `dev.owo-workshop.owo-speak` vs
/// `dev.owo.speak` and `dev.owo.hardware` vs `dev.owo.hw-broker`), preferring live service
/// status while preserving DR health, latch flags, and restart metadata.
#[must_use]
pub(crate) fn merge_permission_health_rows(
    auth_rows: &[PermissionHealthRow],
    service_rows: &[PermissionHealthRow],
) -> Vec<PermissionHealthRow> {
    let mut by_key: BTreeMap<(String, String), PermissionHealthRow> = BTreeMap::new();
    for row in auth_rows {
        by_key.insert(canonical_permission_dedup_key(row), row.clone());
    }
    for srow in service_rows {
        let key = canonical_permission_dedup_key(srow);
        if let Some(existing) = by_key.get_mut(&key) {
            existing.from_service_permissions = true;
            existing.service_id = srow.service_id.clone();
            existing.required = srow.required;
            existing.requires_restart = existing.requires_restart || srow.requires_restart;
            if existing.label.is_empty() || existing.label == existing.id {
                existing.label = srow.label.clone();
            }
            if srow.status != "unknown" {
                existing.status = srow.status.clone();
            }
            if existing.dr_stable.is_none() {
                existing.dr_stable = srow.dr_stable;
            }
            if existing.dr_fingerprint.is_none() {
                existing.dr_fingerprint = srow.dr_fingerprint.clone();
            }
            if existing.settings_url.is_none() {
                existing.settings_url = srow.settings_url.clone();
            }
            existing.latched = existing.status != "granted" && (existing.latched || srow.latched);
            existing.is_bare_daemon = existing.is_bare_daemon || srow.is_bare_daemon;
        } else {
            by_key.insert(key, srow.clone());
        }
    }
    let mut merged: Vec<PermissionHealthRow> = by_key.into_values().collect();
    merged.sort_by(|a, b| {
        b.has_unstable_dr()
            .cmp(&a.has_unstable_dr())
            .then_with(|| b.is_latched_folder().cmp(&a.is_latched_folder()))
            .then_with(|| b.needs_action().cmp(&a.needs_action()))
            .then_with(|| a.app_name.cmp(&b.app_name))
            .then_with(|| a.id.cmp(&b.id))
    });
    merged
}

/// Strictly validates a macOS System Settings deep link before passing it to `/usr/bin/open`.
/// Rejects any non-`x-apple.systempreferences:com.apple.` URL, traversal (`..` / `//`),
/// oversized string, non-ASCII / forbidden characters, or whitespace/control characters.
pub(crate) fn validate_system_settings_url(raw: &str) -> Result<&str, &'static str> {
    const PREFIX: &str = "x-apple.systempreferences:";
    if raw.len() > 256 {
        return Err("System Settings deep link length is invalid");
    }
    let Some(rest) = raw.strip_prefix(PREFIX) else {
        return Err("deep link must use x-apple.systempreferences: scheme");
    };
    if !rest.starts_with("com.apple.") || rest.contains("..") || rest.contains("//") {
        return Err("System Settings deep link must target a com.apple.* pane without traversal");
    }
    if !rest
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'?' | b'=' | b'-'))
    {
        return Err("System Settings deep link contains forbidden characters");
    }
    Ok(raw)
}

/// Parses an `owo-authd` `auth.perm_guide` JSON result into a [`PermissionGuideState`].
#[must_use]
pub(crate) fn parse_perm_guide_response(
    payload: &Map<String, Value>,
    unlock_folder: Option<String>,
    dr_blocked: bool,
    status_note: Option<String>,
) -> Option<PermissionGuideState> {
    let bundle_id = payload
        .get("bundle_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let permission = payload
        .get("permission")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let app_name = payload
        .get("app_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| app_display_name_for_bundle(&bundle_id), str::to_owned);
    let canonical_lbl = canonical_permission_label(&permission);
    let label = payload
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if canonical_lbl.is_empty() {
            permission.as_str()
        } else {
            canonical_lbl
        })
        .to_owned();
    let settings_url = payload
        .get("settings_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let settings_pane = payload
        .get("settings_pane")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Privacy & Security")
        .to_owned();
    let current_status = payload
        .get("current_status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_ascii_lowercase();
    let dr_stable = payload.get("dr_stable").and_then(Value::as_bool);
    let requires_app_restart = payload
        .get("requires_app_restart")
        .or_else(|| payload.get("requires_restart"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let steps: Vec<String> = payload
        .get("steps")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some(PermissionGuideState {
        why: permission_why_copy(&permission).to_owned(),
        bundle_id,
        app_name,
        permission,
        label,
        settings_url,
        settings_pane,
        current_status,
        dr_stable,
        requires_app_restart,
        steps,
        unlock_folder,
        dr_blocked,
        status_note,
    })
}

/// Builds a DR-blocked walkthrough when `Unlock <Folder> Access` detects an unstable bundle or
/// bare-daemon Designated Requirement during pre-unlock `auth.perm_audit`.
#[must_use]
pub(crate) fn build_dr_blocked_unlock_guide(
    bundle_id: &str,
    permission: &str,
    folder_label: &str,
    offenders: &[String],
) -> PermissionGuideState {
    let app_name = app_display_name_for_bundle(bundle_id);
    let target_desc = if offenders.is_empty() {
        app_name.clone()
    } else {
        offenders.join(", ")
    };
    let canonical_lbl = canonical_permission_label(permission);
    PermissionGuideState {
        bundle_id: bundle_id.to_owned(),
        app_name,
        permission: permission.to_owned(),
        label: if canonical_lbl.is_empty() {
            format!("{folder_label} Folder")
        } else {
            canonical_lbl.to_owned()
        },
        settings_url: "x-apple.systempreferences:com.apple.preference.security?Privacy".to_owned(),
        settings_pane: "Privacy & Security -> Files & Folders".to_owned(),
        current_status: "paused".to_owned(),
        dr_stable: Some(false),
        requires_app_restart: false,
        why: permission_why_copy(permission).to_owned(),
        steps: vec![
            format!(
                "Blocked unlocking {folder_label}: unstable Designated Requirement on {target_desc}."
            ),
            "Re-sign OwO apps and daemons with your Apple Team ID (`scripts/codesign-owo.sh`) so macOS retains folder grants across updates."
                .to_owned(),
            "Click 'Re-Audit DR' to confirm healthy signatures before opening System Settings."
                .to_owned(),
        ],
        unlock_folder: Some(folder_label.to_owned()),
        dr_blocked: true,
        status_note: Some("Unlock paused until code-signing DR is stable.".to_owned()),
    }
}

/// Builds a verified Files & Folders walkthrough when `owo-authd` has not yet added folder slugs
/// to its catalog (after DR health has already been verified).
#[must_use]
pub(crate) fn build_fallback_folder_unlock_guide(
    bundle_id: &str,
    permission: &str,
    folder_label: &str,
    status_note: Option<String>,
) -> PermissionGuideState {
    let app_name = app_display_name_for_bundle(bundle_id);
    let canonical_lbl = canonical_permission_label(permission);
    PermissionGuideState {
        bundle_id: bundle_id.to_owned(),
        app_name: app_name.clone(),
        permission: permission.to_owned(),
        label: if canonical_lbl.is_empty() {
            format!("{folder_label} Folder")
        } else {
            canonical_lbl.to_owned()
        },
        settings_url:
            "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders"
                .to_owned(),
        settings_pane: "Privacy & Security -> Files & Folders".to_owned(),
        current_status: "paused".to_owned(),
        dr_stable: Some(true),
        requires_app_restart: false,
        why: permission_why_copy(permission).to_owned(),
        steps: vec![
            format!("Verified healthy Designated Requirement for {app_name}."),
            "Open System Settings -> Privacy & Security -> Files & Folders.".to_owned(),
            format!("Enable {folder_label} Folder under {app_name} ({bundle_id})."),
            "Click 'Re-check' once enabled to clear the pause latch and resume workspace scans."
                .to_owned(),
        ],
        unlock_folder: Some(folder_label.to_owned()),
        dr_blocked: false,
        status_note,
    }
}

/// Builds an inline error walkthrough when `auth.perm_guide` cannot be fetched (avoiding silent
/// dead-end clicks in Settings or `⌘M`).
#[must_use]
pub(crate) fn build_perm_guide_error_state(
    bundle_id: &str,
    permission: &str,
    error_detail: &str,
) -> PermissionGuideState {
    let app_name = app_display_name_for_bundle(bundle_id);
    let canonical_lbl = canonical_permission_label(permission);
    PermissionGuideState {
        bundle_id: bundle_id.to_owned(),
        app_name,
        permission: permission.to_owned(),
        label: if canonical_lbl.is_empty() {
            permission.to_owned()
        } else {
            canonical_lbl.to_owned()
        },
        settings_url: "x-apple.systempreferences:com.apple.preference.security?Privacy".to_owned(),
        settings_pane: "Privacy & Security".to_owned(),
        current_status: "unknown".to_owned(),
        dr_stable: None,
        requires_app_restart: false,
        why: permission_why_copy(permission).to_owned(),
        steps: vec![
            format!("Could not load guided approval from owo-authd: {error_detail}"),
            "Confirm owo-authd is online in ⌘M System Health and click 'Re-check'.".to_owned(),
        ],
        unlock_folder: None,
        dr_blocked: false,
        status_note: Some(format!("auth.perm_guide unavailable: {error_detail}")),
    }
}

/// Pure classifier mapping raw macOS non-prompting preflight values into [`MuxTccProbeEntry`]
/// items for `auth.perm_report` (`dev.owo.mux`).
///
/// Only affirmatively observed `granted` states are emitted by default so clean installs never
/// surface false-positive alerts for optional permissions `OwO Mux` does not require.
#[must_use]
pub(crate) fn classify_mux_tcc_preflight(
    input_monitoring_access: u32,
    accessibility_trusted: bool,
    screen_capture_preflight: bool,
) -> Vec<MuxTccProbeEntry> {
    let mut out = Vec::new();
    if input_monitoring_access == 0 {
        out.push(MuxTccProbeEntry {
            permission: "input_monitoring".to_owned(),
            status: "granted".to_owned(),
        });
    }
    if accessibility_trusted {
        out.push(MuxTccProbeEntry {
            permission: "accessibility".to_owned(),
            status: "granted".to_owned(),
        });
    }
    if screen_capture_preflight {
        out.push(MuxTccProbeEntry {
            permission: "screen_recording".to_owned(),
            status: "granted".to_owned(),
        });
    }
    out
}

/// Appends `"not_determined"` revocations for any optional Mux preflight permission that was
/// previously reported `"granted"` in `auth:permissions.local` and is no longer granted.
#[must_use]
pub(crate) fn reconcile_mux_tcc_revocations(
    mut current: Vec<MuxTccProbeEntry>,
    existing_rows: &[PermissionHealthRow],
) -> Vec<MuxTccProbeEntry> {
    const PREFLIGHT_SLUGS: [&str; 3] = ["input_monitoring", "accessibility", "screen_recording"];
    for slug in PREFLIGHT_SLUGS {
        let was_granted = existing_rows
            .iter()
            .any(|r| r.bundle_id == "dev.owo.mux" && r.id == slug && r.status == "granted");
        let still_present = current.iter().any(|e| e.permission == slug);
        if was_granted && !still_present {
            current.push(MuxTccProbeEntry {
                permission: slug.to_owned(),
                status: "not_determined".to_owned(),
            });
        }
    }
    current
}

/// Fail-closed verifier for pre-unlock `auth.perm_audit` responses: returns `Ok(())` ONLY when
/// `target_bundle_id` is affirmatively audited with `dr_stable == true` AND zero unstable
/// target/bare-daemon bundles are reported.
pub(crate) fn verify_unlock_dr_audit(
    audit_payload: &Map<String, Value>,
    target_bundle_id: &str,
) -> Result<(), Vec<String>> {
    let mut offenders = std::collections::BTreeSet::new();
    let mut target_verified_stable = false;
    let target_canonical =
        canonical_bundle_id_for_service(&service_id_for_bundle(target_bundle_id));

    if let Some(bundles) = audit_payload.get("bundles").and_then(Value::as_array) {
        for obj in bundles.iter().filter_map(Value::as_object) {
            let bid = obj
                .get("bundle_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if bid.is_empty() {
                continue;
            }
            let matches_target = bid == target_bundle_id
                || canonical_bundle_id_for_service(&service_id_for_bundle(bid)) == target_canonical;
            let bare = detect_bare_daemon(obj, bid);
            let stable = obj.get("dr_stable").and_then(Value::as_bool) == Some(true);
            if matches_target && stable {
                target_verified_stable = true;
            }
            if !stable && (matches_target || bare) {
                offenders.insert(app_display_name_for_bundle(bid));
            }
        }
    }
    if let Some(items) = audit_payload.get("items").and_then(Value::as_array) {
        for obj in items.iter().filter_map(Value::as_object) {
            let bid = obj
                .get("bundle_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if bid.is_empty() {
                continue;
            }
            let id = obj
                .get("id")
                .or_else(|| obj.get("permission"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let matches_target = bid == target_bundle_id
                || canonical_bundle_id_for_service(&service_id_for_bundle(bid)) == target_canonical;
            let bare = detect_bare_daemon(obj, bid);
            let has_fp = obj
                .get("dr_fingerprint")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            match parse_dr_stable_field(obj, id, has_fp) {
                Some(true) if matches_target => target_verified_stable = true,
                Some(false) if matches_target || bare => {
                    offenders.insert(app_display_name_for_bundle(bid));
                }
                _ => {}
            }
        }
    }
    if !target_verified_stable {
        offenders.insert(format!(
            "{} (not audited with stable DR)",
            app_display_name_for_bundle(target_bundle_id)
        ));
    }
    if offenders.is_empty() {
        Ok(())
    } else {
        Err(offenders.into_iter().collect())
    }
}

/// Normalizes legacy/daemon service-id aliases (`hw-broker` -> `hw`, `printd` -> `print`).
fn normalize_daemon_service_id(raw: &str) -> &str {
    match raw {
        "hw-broker" => "hw",
        "printd" => "print",
        other => other,
    }
}

/// Enriches daemon rows with `service.component.list` versions and `updater:status`
/// `installed_commits`, adding any dynamically discovered components not in `CANONICAL_DAEMONS`
/// and marking `version_mismatch` whenever an online service's `build_commit` differs from
/// its installed release commit.
pub(crate) fn reconcile_daemon_versions(
    daemons: &mut Vec<DaemonHealthRow>,
    components: &BTreeMap<String, ComponentHealthMeta>,
    installed_commits: &BTreeMap<String, String>,
) {
    // Append any discovered component not already present in the daemon list.
    for meta in components.values() {
        let canonical_sid = normalize_daemon_service_id(&meta.service_id);
        if !daemons
            .iter()
            .any(|d| normalize_daemon_service_id(&d.service_id) == canonical_sid)
        {
            let online = meta
                .state
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("running"));
            let display = if canonical_sid == "print" {
                "owo-printd".to_owned()
            } else {
                meta.display_name.clone()
            };
            daemons.push(DaemonHealthRow {
                service_id: canonical_sid.to_owned(),
                name: display,
                online,
                cpu_pct: 0.0,
                mem_mb: 0,
                version: meta.version.clone(),
                build_commit: None,
                version_mismatch: false,
            });
        }
    }

    for row in daemons.iter_mut() {
        if row.version.is_none() {
            if let Some(meta) = components.get(&row.service_id).or_else(|| {
                let norm = normalize_daemon_service_id(&row.service_id);
                components
                    .values()
                    .find(|m| normalize_daemon_service_id(&m.service_id) == norm)
            }) {
                row.version.clone_from(&meta.version);
            }
        }
        let prod = product_key_for_service(&row.service_id);
        let expected = installed_commits.get(prod);
        row.version_mismatch = row.online
            && match (row.build_commit.as_deref(), expected.map(String::as_str)) {
                (Some(running), Some(exp)) => !commits_match_prefix(running, exp),
                _ => false,
            };
    }
}

/// Maps an `owod` `service.health` JSON result onto the canonical OwO v2 daemon rows, optionally
/// sampling live per-daemon CPU% and `mem_mb` via [`DaemonProcessSampler`] + [`HostProbePort`]
/// at monotonic timestamp `now_ms` (failing closed to `0.0%` / `0 MB` on `EPERM` or invalid PIDs).
#[must_use]
pub(crate) fn map_service_health_to_daemons_with_sampler<P: HostProbePort + ?Sized>(
    result: &Map<String, Value>,
    owod_online: bool,
    mut sampler: Option<(&mut DaemonProcessSampler, &P, u64)>,
) -> (Vec<DaemonHealthRow>, bool) {
    type HealthTuple = (bool, f32, u32, Option<u32>, Option<String>, Option<String>);
    let mut by_id: BTreeMap<String, HealthTuple> = BTreeMap::new();
    if let Some(services) = result.get("services").and_then(Value::as_array) {
        for svc in services {
            let Some(obj) = svc.as_object() else {
                continue;
            };
            let Some(raw_sid) = obj
                .get("service_id")
                .or_else(|| obj.get("id"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let sid = normalize_daemon_service_id(raw_sid);
            let online = obj.get("online").and_then(Value::as_bool).unwrap_or(false);
            let cpu_pct = obj
                .get("cpu_pct")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map_or(0.0, |v| v as f32);
            let mem_mb = obj
                .get("mem_mb")
                .or_else(|| obj.get("rss_mb"))
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0);
            let pid = obj
                .get("owner")
                .and_then(|o| o.get("pid"))
                .or_else(|| obj.get("pid"))
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&p| p > 0);
            let version = obj
                .get("version")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let build_commit = obj
                .get("build_commit")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);

            let replace = raw_sid == sid
                || by_id
                    .get(sid)
                    .is_none_or(|(prev_online, ..)| !*prev_online && online);
            if replace {
                by_id.insert(
                    sid.to_owned(),
                    (online, cpu_pct, mem_mb, pid, version, build_commit),
                );
            }
        }
    }

    let hub_pid = result
        .get("hub_pid")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&p| p > 0);
    let hub_version = result
        .get("version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let hub_commit = result
        .get("build_commit")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let mut live_pids: HashSet<u32> = HashSet::new();
    let mut seen_sids: HashSet<String> = HashSet::new();

    let mut rows = Vec::with_capacity(CANONICAL_DAEMONS.len());
    let mut sample_and_push =
        |sid: String,
         display: String,
         online: bool,
         mut cpu_pct: f32,
         mut mem_mb: u32,
         pid: Option<u32>,
         version: Option<String>,
         build_commit: Option<String>| {
            if online {
                if let (Some(pid), Some((proc_sampler, probe, now_ms))) =
                    (pid, sampler.as_mut())
                {
                    live_pids.insert(pid);
                    let (sampled_cpu, sampled_mem) =
                        proc_sampler.sample_pid_with_probe(*probe, pid, *now_ms);
                    if sampled_mem > 0 || sampled_cpu > 0.0 {
                        if cpu_pct == 0.0 {
                            cpu_pct = sampled_cpu;
                        }
                        if mem_mb == 0 {
                            mem_mb = sampled_mem;
                        }
                    }
                }
            } else {
                cpu_pct = 0.0;
                mem_mb = 0;
            }
            rows.push(DaemonHealthRow {
                service_id: sid,
                name: display,
                online,
                cpu_pct,
                mem_mb,
                version,
                build_commit,
                version_mismatch: false,
            });
        };

    let self_pid = Some(std::process::id()).filter(|&p| p > 0);
    let self_version = Some(env!("CARGO_PKG_VERSION").to_owned());
    let self_commit = owo_ctl::compiled_build_commit().map(str::to_owned);

    for (sid, display) in CANONICAL_DAEMONS {
        seen_sids.insert(sid.to_owned());
        let (online, cpu_pct, mem_mb, pid, version, build_commit) = if sid == "owod" {
            by_id.get("owod").cloned().map_or_else(
                || {
                    (
                        owod_online,
                        0.0,
                        0,
                        hub_pid,
                        hub_version.clone(),
                        hub_commit.clone(),
                    )
                },
                |(on, c, m, p, v, bc)| {
                    (
                        on,
                        c,
                        m,
                        p.or(hub_pid),
                        v.or_else(|| hub_version.clone()),
                        bc.or_else(|| hub_commit.clone()),
                    )
                },
            )
        } else {
            by_id
                .get(sid)
                .cloned()
                .unwrap_or((false, 0.0, 0, None, None, None))
        };
        sample_and_push(
            sid.to_owned(),
            display.to_owned(),
            online,
            cpu_pct,
            mem_mb,
            pid,
            version,
            build_commit,
        );
    }

    // Always include live `owo-mux` self process and `owo-printd` in sampled fleet health.
    seen_sids.insert("mux".to_owned());
    let (mux_cpu, mux_mem, mux_pid, mux_ver, mux_commit) = by_id.get("mux").cloned().map_or_else(
        || (0.0, 0, self_pid, self_version.clone(), self_commit.clone()),
        |(_, c, m, p, v, bc)| {
            (
                c,
                m,
                p.or(self_pid),
                v.or_else(|| self_version.clone()),
                bc.or_else(|| self_commit.clone()),
            )
        },
    );
    sample_and_push(
        "mux".to_owned(),
        "owo-mux".to_owned(),
        true,
        mux_cpu,
        mux_mem,
        mux_pid,
        mux_ver,
        mux_commit,
    );

    seen_sids.insert("print".to_owned());
    let (print_on, print_cpu, print_mem, print_pid, print_ver, print_commit) = by_id
        .get("print")
        .cloned()
        .unwrap_or((false, 0.0, 0, None, None, None));
    sample_and_push(
        "print".to_owned(),
        "owo-printd".to_owned(),
        print_on,
        print_cpu,
        print_mem,
        print_pid,
        print_ver,
        print_commit,
    );

    // Include any dynamically registered non-canonical services (e.g. `updater`, `stats`, `harness`)
    // so `SYSTEM HEALTH & VERSIONS` reflects full live fleet state.
    for (sid, (online, cpu_pct, mem_mb, pid, version, build_commit)) in &by_id {
        if seen_sids.contains(sid.as_str()) {
            continue;
        }
        sample_and_push(
            sid.clone(),
            format!("owo-{sid}"),
            *online,
            *cpu_pct,
            *mem_mb,
            *pid,
            version.clone(),
            build_commit.clone(),
        );
    }

    if let Some((proc_sampler, _, _)) = sampler {
        proc_sampler.retain_pids(&live_pids);
    }
    let speak_online = by_id.get("speak").is_some_and(|(on, ..)| *on);
    (rows, speak_online)
}

/// Formats an unknown auth provider slug into a readable title-cased chip label,
/// falling back to `"Auth"` when no alphanumeric segments exist.
#[must_use]
pub(crate) fn title_case_provider_id(id: &str) -> String {
    let label = id
        .trim()
        .to_ascii_lowercase()
        .split(['_', '-'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => {
                    let mut word = first.to_uppercase().to_string();
                    word.push_str(chars.as_str());
                    word
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    if label.is_empty() {
        "Auth".to_owned()
    } else {
        label
    }
}

fn auth_provider_meta(id: &str) -> (String, &'static str, AuthSwitchTier) {
    let lower = id.trim().to_ascii_lowercase();
    let (label, desc): (String, &'static str) = match lower.as_str() {
        "gh" | "github" => ("GH".to_owned(), "GitHub CLI & SSH signing"),
        "aws" => ("AWS".to_owned(), "AWS SSO / STS session"),
        "ts" | "tailscale" => ("TS".to_owned(), "Tailscale mesh identity"),
        "anthropic" => ("Anthropic".to_owned(), "Anthropic API key"),
        "openai" => ("OpenAI".to_owned(), "OpenAI API key"),
        "google" => ("Google".to_owned(), "Google AI API key"),
        "bedrock" => ("Bedrock".to_owned(), "AWS Bedrock IAM / SSO"),
        "vertex" => ("Vertex".to_owned(), "Google Cloud Vertex ADC"),
        "openrouter" => ("OpenRouter".to_owned(), "OpenRouter API key"),
        "xai" => ("xAI".to_owned(), "xAI API key"),
        "local" => ("Local".to_owned(), "Local OpenAI-compatible endpoint"),
        "agy" => ("AGY".to_owned(), "Antigravity agent OAuth"),
        "gemini" => ("Gemini".to_owned(), "Gemini CLI session"),
        "claude" => ("Claude".to_owned(), "Claude Code CLI session"),
        "codex" => ("Codex".to_owned(), "OpenAI Codex CLI token"),
        "kimi" => ("Kimi".to_owned(), "Kimi agent CLI token"),
        "grok" => ("Grok".to_owned(), "Grok agent CLI token"),
        other => (title_case_provider_id(other), "Fleet auth provider"),
    };
    (label, desc, AuthSwitchTier::default_for_provider(id))
}

/// Normalizes fleet auth provider aliases (`gh`/`github`, `ts`/`tailscale`) case-insensitively
/// while keeping distinct providers (`agy` vs `gemini`, plus decoupled `ModelApi` providers)
/// separate so owner projections, `owo-authd`, and Settings `auth.enabled_providers` never collide.
#[must_use]
pub fn canonical_auth_provider_key(id: &str) -> String {
    match id.trim().to_ascii_lowercase().as_str() {
        "gh" | "github" => "github".to_owned(),
        "ts" | "tailscale" => "tailscale".to_owned(),
        other => other.to_owned(),
    }
}

/// Merges CLI-probed providers with `owo-authd` `auth.list` providers without duplicates.
/// Matches canonical provider aliases (`github`/`gh`, `tailscale`/`ts`) case-insensitively while
/// keeping `agy` and `gemini` distinct, letting `owo-authd` entries override matching CLI entries.
#[must_use]
pub(crate) fn merge_auth_providers(
    cli_providers: &[AuthProviderSummary],
    authd_providers: &[AuthProviderSummary],
) -> Vec<AuthProviderSummary> {
    let mut merged: Vec<AuthProviderSummary> =
        Vec::with_capacity(cli_providers.len().saturating_add(authd_providers.len()));
    let mut index_by_key: BTreeMap<String, usize> = BTreeMap::new();

    for prov in cli_providers {
        let key = canonical_auth_provider_key(&prov.id);
        if let Some(&idx) = index_by_key.get(&key) {
            if let Some(slot) = merged.get_mut(idx) {
                *slot = prov.clone();
            }
        } else {
            index_by_key.insert(key, merged.len());
            merged.push(prov.clone());
        }
    }

    for prov in authd_providers {
        let key = canonical_auth_provider_key(&prov.id);
        if let Some(&idx) = index_by_key.get(&key) {
            if let Some(slot) = merged.get_mut(idx) {
                *slot = prov.clone();
            }
        } else {
            index_by_key.insert(key, merged.len());
            merged.push(prov.clone());
        }
    }

    merged
}

/// Parses `ps -Ao pid=,ppid=,args=` stdout into structured [`PsProcEntry`] rows.
#[cfg(test)]
#[must_use]
pub(crate) fn parse_ps_table(stdout: &str) -> Vec<PsProcEntry> {
    let mut out = Vec::new();
    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(pid_str) = parts.next() else {
            continue;
        };
        let Some(ppid_str) = parts.next() else {
            continue;
        };
        let (Ok(pid), Ok(ppid)) = (pid_str.parse::<u32>(), ppid_str.parse::<u32>()) else {
            continue;
        };
        let Some(program) = parts.next() else {
            continue;
        };
        let args: Vec<String> = parts.map(str::to_owned).collect();
        out.push(PsProcEntry {
            pid,
            ppid,
            program: program.to_owned(),
            args,
        });
    }
    out
}

/// Live OS metadata inspected for an active agent process (CWD, start time, open transcript paths).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessRuntimeMeta {
    /// Live working directory from `PROC_PIDVNODEPATHINFO`.
    pub cwd: Option<PathBuf>,
    /// Process start time from `PROC_PIDTBSDINFO`.
    pub start_time: Option<std::time::SystemTime>,
    /// Open `.json`/`.jsonl` vnode paths from `PROC_PIDLISTFDS` + `PROC_PIDFDVNODEPATHINFO`.
    pub open_paths: Vec<PathBuf>,
}

/// Returns `true` when `path` is empty or the root placeholder `"/"` (reported before `OSC 7`).
#[must_use]
pub(crate) fn is_placeholder_cwd(path: &Path) -> bool {
    path.as_os_str().is_empty() || path == Path::new("/")
}

/// Walks `procs` breadth-first starting at `root_pid` and returns the shallowest descendant
/// process matching a specific coding-agent [`AgentProfile`], along with its `agent_pid` and argv
/// (for `--resume` / `--conversation` extraction). Returns `None` when the subtree contains only
/// plain shells/utilities.
#[must_use]
pub(crate) fn resolve_descendant_agent_process(
    root_pid: u32,
    procs: &[PsProcEntry],
) -> Option<(u32, &'static dyn AgentProfile, Vec<String>)> {
    if root_pid == 0 {
        return None;
    }
    let mut by_pid: HashMap<u32, &PsProcEntry> = HashMap::with_capacity(procs.len());
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in procs {
        by_pid.insert(entry.pid, entry);
        children_by_ppid
            .entry(entry.ppid)
            .or_default()
            .push(entry.pid);
    }
    for kids in children_by_ppid.values_mut() {
        kids.sort_unstable();
    }

    let mut queue = std::collections::VecDeque::new();
    let mut visited = HashSet::new();
    queue.push_back(root_pid);
    visited.insert(root_pid);

    let mut steps = 0usize;
    while let Some(pid) = queue.pop_front() {
        steps += 1;
        if steps > 128 {
            break;
        }
        if let Some(entry) = by_pid.get(&pid) {
            let profile = detect_agent_profile(&entry.program, &entry.args, None);
            if profile.id() != "generic_shell" {
                return Some((entry.pid, profile, entry.args.clone()));
            }
        }
        if let Some(kids) = children_by_ppid.get(&pid) {
            for &kid in kids {
                if visited.insert(kid) {
                    queue.push_back(kid);
                }
            }
        }
    }
    None
}

/// Pure testable Layer B session telemetry probe using a pre-captured `ps` snapshot and explicit
/// directory overrides (zero subprocesses, zero OS process queries, zero credentials).
#[cfg(test)]
#[must_use]
pub(crate) fn probe_sessions_agent_telemetry_with_ps(
    targets: &[SessionPollTarget],
    ps_procs: &[PsProcEntry],
    home_dir: Option<&Path>,
    codex_home: Option<&Path>,
    claude_config_dir: Option<&Path>,
    now_unix_ms: u64,
) -> Vec<LiveDataUpdate> {
    probe_sessions_agent_telemetry_with_meta(
        targets,
        ps_procs,
        home_dir,
        codex_home,
        claude_config_dir,
        now_unix_ms,
        |_| ProcessRuntimeMeta::default(),
    )
}

struct TelemetryProbes<'a> {
    full_meta: &'a mut dyn FnMut(u32) -> ProcessRuntimeMeta,
    cwd_only: Option<&'a mut dyn FnMut(u32) -> Option<PathBuf>>,
    canonicalize: &'a mut dyn FnMut(&Path) -> PathBuf,
}

/// Testable Layer B session telemetry probe parameterized by a per-PID [`ProcessRuntimeMeta`]
/// seam (live CWD, process start time, open transcript FDs) plus cross-session ambiguity refusal
/// when multiple live sessions share the same `(profile, canonical_cwd)`.
#[cfg(test)]
#[must_use]
pub(crate) fn probe_sessions_agent_telemetry_with_meta<F>(
    targets: &[SessionPollTarget],
    ps_procs: &[PsProcEntry],
    home_dir: Option<&Path>,
    codex_home: Option<&Path>,
    claude_config_dir: Option<&Path>,
    now_unix_ms: u64,
    mut resolve_proc_meta: F,
) -> Vec<LiveDataUpdate>
where
    F: FnMut(u32) -> ProcessRuntimeMeta,
{
    let mut canon = |p: &Path| {
        LiveMacOsHostProbe
            .canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
    };
    let mut probes = TelemetryProbes {
        full_meta: &mut resolve_proc_meta,
        cwd_only: None,
        canonicalize: &mut canon,
    };
    probe_sessions_agent_telemetry_with_probes(
        targets,
        ps_procs,
        home_dir,
        codex_home,
        claude_config_dir,
        now_unix_ms,
        &mut probes,
    )
}

fn probe_sessions_agent_telemetry_with_probes(
    targets: &[SessionPollTarget],
    ps_procs: &[PsProcEntry],
    home_dir: Option<&Path>,
    codex_home: Option<&Path>,
    claude_config_dir: Option<&Path>,
    now_unix_ms: u64,
    probes: &mut TelemetryProbes<'_>,
) -> Vec<LiveDataUpdate> {
    struct ResolvedTarget {
        session_id: String,
        profile_id: String,
        fg_args: Vec<String>,
        supports_ctx: bool,
        effective_cwd: Option<PathBuf>,
        canonical_cwd: Option<PathBuf>,
        live_cwd: Option<PathBuf>,
        proc_meta: ProcessRuntimeMeta,
    }

    let mut resolved_targets = Vec::with_capacity(targets.len());
    let mut cwd_group_counts: HashMap<(String, PathBuf), usize> = HashMap::new();

    for target in targets {
        if target.explicit_telemetry_active {
            continue;
        }
        let resolved: Option<(Option<u32>, &'static dyn AgentProfile, Vec<String>)> = target
            .child_pid
            .and_then(|pid| {
                resolve_descendant_agent_process(pid, ps_procs)
                    .map(|(agent_pid, profile, args)| (Some(agent_pid), profile, args))
            })
            .or_else(|| {
                if target.child_pid.is_some() && !ps_procs.is_empty() {
                    // Live `ps` snapshot ran and found no agent child under this PTY PID.
                    let (prog, args) = target
                        .command
                        .as_deref()
                        .map(split_command_line)
                        .unwrap_or_default();
                    let p = detect_agent_profile(&prog, &args, None);
                    if p.id() != "generic_shell" {
                        Some((target.child_pid, p, args))
                    } else {
                        None
                    }
                } else {
                    target
                        .command
                        .as_deref()
                        .map(split_command_line)
                        .and_then(|(prog, args)| {
                            let p = detect_agent_profile(&prog, &args, None);
                            (p.id() != "generic_shell").then_some((target.child_pid, p, args))
                        })
                        .or_else(|| {
                            target
                                .agent_profile
                                .as_deref()
                                .map(canonical_profile_id)
                                .filter(|id| *id != "generic_shell")
                                .and_then(profile_by_id)
                                .map(|p| (target.child_pid, p, Vec::new()))
                        })
                }
            });

        let (agent_pid, profile_id, fg_args, supports_ctx) = match resolved {
            Some((pid, profile, args)) => (
                pid,
                profile.id().to_owned(),
                args,
                profile.capabilities().supports_ctx,
            ),
            None => {
                // Preserve open custom agent slugs (e.g. `pi`) reported by `ptyd` when no built-in
                // adapter matches, instead of downgrading them to `"generic_shell"`.
                let preserved = target
                    .agent_profile
                    .as_deref()
                    .map(owo_ctl::agent_profile::normalize_agent_slug)
                    .filter(|s| {
                        s != "shell"
                            && s != "print"
                            && canonical_profile_id(s) == "generic_shell"
                    });
                (
                    None,
                    preserved.unwrap_or_else(|| "generic_shell".to_owned()),
                    Vec::new(),
                    false,
                )
            }
        };

        let has_layer_b_probe =
            matches!(profile_id.as_str(), "agy" | "claude" | "codex" | "gemini");
        let proc_meta = if has_layer_b_probe {
            agent_pid.map(&mut *probes.full_meta).unwrap_or_default()
        } else {
            ProcessRuntimeMeta::default()
        };
        let probed_live_cwd = proc_meta
            .cwd
            .clone()
            .filter(|p| !is_placeholder_cwd(p))
            .or_else(|| {
                let child_pid = target.child_pid?;
                if has_layer_b_probe && agent_pid == Some(child_pid) {
                    return None;
                }
                let cwd = if let Some(ref mut cwd_fn) = probes.cwd_only {
                    cwd_fn(child_pid)
                } else {
                    (probes.full_meta)(child_pid).cwd
                };
                cwd.filter(|p| !is_placeholder_cwd(p))
            });
        let effective_cwd = probed_live_cwd
            .clone()
            .or_else(|| proc_meta.cwd.clone())
            .or_else(|| target.cwd.clone());
        let canonical_cwd = effective_cwd
            .as_deref()
            .map(|p| (probes.canonicalize)(p));

        if supports_ctx {
            if let Some(ref canon) = canonical_cwd {
                *cwd_group_counts
                    .entry((profile_id.clone(), canon.clone()))
                    .or_insert(0) += 1;
            }
        }

        resolved_targets.push(ResolvedTarget {
            session_id: target.session_id.clone(),
            profile_id,
            fg_args,
            supports_ctx,
            effective_cwd,
            canonical_cwd,
            live_cwd: probed_live_cwd,
            proc_meta,
        });
    }

    let mut updates = Vec::with_capacity(resolved_targets.len());
    for item in resolved_targets {
        let shared_cwd_ambiguous = item.supports_ctx
            && item.canonical_cwd.as_ref().is_some_and(|canon| {
                cwd_group_counts
                    .get(&(item.profile_id.clone(), canon.clone()))
                    .copied()
                    .unwrap_or(0)
                    > 1
            });

        let reading = if item.supports_ctx {
            let probe = LocalSessionProbe {
                cwd: item.effective_cwd.as_deref(),
                fg_args: &item.fg_args,
                home_dir,
                codex_home,
                claude_config_dir,
                now_unix_ms,
                agent_start_time: item.proc_meta.start_time,
                open_paths: &item.proc_meta.open_paths,
                shared_cwd_ambiguous,
            };
            probe_local_ctx_for_profile(&item.profile_id, &probe)
        } else {
            None
        };

        updates.push(LiveDataUpdate::SessionAgentTelemetry {
            session_id: item.session_id,
            agent_profile: item.profile_id,
            ctx_pct: reading.as_ref().map(|r| r.ctx_pct),
            model: reading.as_ref().and_then(|r| r.model.clone()),
            quota: reading.and_then(|r| r.quota),
            live_cwd: item.live_cwd,
        });
    }
    updates
}

/// Parses a macOS `sysctl(CTL_KERN, KERN_PROCARGS2, pid)` buffer into `(program, args)`.
///
/// Layout: `argc: i32` (native endian), NUL-terminated `exec_path`, zero or more NUL padding
/// bytes, then `argc` NUL-terminated `argv[]` strings.
#[must_use]
pub(crate) fn parse_kern_procargs2(buf: &[u8]) -> Option<(String, Vec<String>)> {
    if buf.len() < 4 {
        return None;
    }
    let argc = i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if argc <= 0 {
        return None;
    }
    let max_args = usize::try_from(argc).ok()?.min(256);

    // Skip `exec_path` up to its terminating NUL; reject truncated/zeroed buffers (`buf[4] == 0`).
    let mut pos = 4usize;
    if pos >= buf.len() || buf[pos] == 0 {
        return None;
    }
    while pos < buf.len() && buf[pos] != 0 {
        pos += 1;
    }
    // Skip padding NULs between `exec_path` and `argv[0]`.
    while pos < buf.len() && buf[pos] == 0 {
        pos += 1;
    }
    if pos >= buf.len() {
        return None;
    }

    let mut argv = Vec::with_capacity(max_args.min(16));
    for _ in 0..max_args {
        if pos >= buf.len() {
            break;
        }
        let start = pos;
        while pos < buf.len() && buf[pos] != 0 {
            pos += 1;
        }
        let arg = String::from_utf8_lossy(&buf[start..pos]).into_owned();
        argv.push(arg);
        // Advance past the terminating NUL.
        if pos < buf.len() {
            pos += 1;
        }
    }
    let mut iter = argv.into_iter();
    let program = iter.next().filter(|s| !s.is_empty())?;
    let args: Vec<String> = iter.collect();
    Some((program, args))
}

/// Captures a descendant process snapshot via [`HostProbePort`] and probes Layer B local
/// transcript telemetry for tracked PTYs.
#[must_use]
pub(crate) fn probe_sessions_agent_telemetry_with_port<P: HostProbePort + ?Sized>(
    probe: &P,
    targets: &[SessionPollTarget],
) -> Vec<LiveDataUpdate> {
    if targets.is_empty() {
        return Vec::new();
    }
    let root_pids: Vec<u32> = targets
        .iter()
        .filter(|t| !t.explicit_telemetry_active)
        .filter_map(|t| t.child_pid)
        .collect();
    let ps_procs = if root_pids.is_empty() {
        Vec::new()
    } else {
        probe.sample_descendant_proc_table(&root_pids)
    };
    let home = user_home_dir_with_probe(probe);
    let codex_home = probe.env_var_os("CODEX_HOME").map(PathBuf::from);
    let claude_dir = probe.env_var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
    let mut full_meta = |pid| probe.inspect_process_runtime_meta(pid);
    let mut cwd_only = |pid| probe.probe_process_cwd(pid);
    let mut canon = |p: &Path| probe.canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let mut probes = TelemetryProbes {
        full_meta: &mut full_meta,
        cwd_only: Some(&mut cwd_only),
        canonicalize: &mut canon,
    };
    probe_sessions_agent_telemetry_with_probes(
        targets,
        &ps_procs,
        home.as_deref(),
        codex_home.as_deref(),
        claude_dir.as_deref(),
        probe.unix_now_ms(),
        &mut probes,
    )
}

fn parse_auth_status(raw: &str) -> AuthProviderStatus {
    match raw.trim().to_ascii_lowercase().as_str() {
        "fresh" | "ok" | "active" => AuthProviderStatus::Fresh,
        "expiring" | "reconnecting" => AuthProviderStatus::Expiring,
        "switching" => AuthProviderStatus::Switching,
        _ => AuthProviderStatus::NeedsLogin,
    }
}

/// Maps an `owo-authd` `auth.list` JSON result into [`AuthProviderSummary`] entries.
/// Returns an empty `Vec` when no auth profiles are configured (zero fake providers).
#[must_use]
pub(crate) fn map_auth_list_to_providers(
    result: &Map<String, Value>,
    now_unix_ms: u64,
) -> Vec<AuthProviderSummary> {
    let enabled_set: HashSet<String> = result
        .get("enabled_providers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(canonical_auth_provider_key)
                .collect()
        })
        .unwrap_or_default();

    let Some(profiles) = result.get("profiles").and_then(Value::as_array) else {
        return Vec::new();
    };
    if profiles.is_empty() {
        return Vec::new();
    }

    let mut grouped: BTreeMap<String, Vec<&Map<String, Value>>> = BTreeMap::new();
    for item in profiles {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(prov) = obj.get("provider").and_then(Value::as_str) else {
            continue;
        };
        let prov_lower = prov.trim().to_ascii_lowercase();
        if prov_lower == "shell"
            || !owo_ctl::session_presets::is_valid_agent_kind(&prov_lower)
            || owo_ctl::contains_raw_secret(&prov_lower)
        {
            continue;
        }
        grouped.entry(prov_lower).or_default().push(obj);
    }

    let mut out = Vec::with_capacity(grouped.len());
    for (prov_id, rows) in grouped {
        let (label, desc, default_tier) = auth_provider_meta(&prov_id);
        let active_row = rows
            .iter()
            .copied()
            .find(|r| r.get("is_active").and_then(Value::as_bool) == Some(true))
            .or_else(|| rows.first().copied());
        let Some(active) = active_row else {
            continue;
        };
        let mut prof_names: Vec<String> = rows
            .iter()
            .filter_map(|r| {
                r.get("profile")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .collect();
        prof_names.sort();
        prof_names.dedup();
        let active_profile = active
            .get("profile")
            .and_then(Value::as_str)
            .unwrap_or("default")
            .to_owned();
        let status = active
            .get("status")
            .and_then(Value::as_str)
            .map_or(AuthProviderStatus::NeedsLogin, parse_auth_status);
        let expires_at = active.get("expires_at_unix_ms").and_then(Value::as_u64);
        let tier = active
            .get("tier")
            .and_then(Value::as_str)
            .and_then(|t| AuthSwitchTier::from_str(t).ok())
            .unwrap_or(default_tier)
            .tier_number();
        let enabled =
            enabled_set.is_empty() || enabled_set.contains(&canonical_auth_provider_key(&prov_id));
        out.push(AuthProviderSummary {
            id: prov_id,
            label,
            description: desc.to_owned(),
            tier,
            profile: active_profile,
            profiles: prof_names,
            status,
            ttl_label: format_ttl_remaining(expires_at, now_unix_ms),
            enabled,
        });
    }
    out
}

/// Minimum timestamp (2001-09-09 UTC) treated as Unix epoch milliseconds rather than
/// monotonic uptime (`CLOCK_UPTIME_RAW` ms emitted by `owo-speak`).
const MIN_UNIX_EPOCH_MS: u64 = 1_000_000_000_000;

/// Maps an `owo-speak` `speak.dictation_list` JSON result into [`DictationEntry`] records,
/// ordered newest-first when numeric timestamps are present.
#[must_use]
pub(crate) fn map_speak_dictations(result: &Map<String, Value>, now_unix_ms: u64) -> Vec<DictationEntry> {
    let Some(items) = ["dictations", "records", "items", "entries"]
        .into_iter()
        .find_map(|key| result.get(key).and_then(Value::as_array))
    else {
        return Vec::new();
    };
    let mut out: Vec<(Option<u64>, DictationEntry)> = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let text = ["text", "transcript"]
            .into_iter()
            .find_map(|key| obj.get(key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(text) = text else {
            continue;
        };
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .map_or_else(|| format!("dict-{}", idx + 1), ToOwned::to_owned);
        let created_ts_ms = ["created_at_unix_ms", "created_at_ms", "ts_ms"]
            .into_iter()
            .find_map(|key| obj.get(key).and_then(Value::as_u64));
        let time_label = obj
            .get("time_label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                created_ts_ms.map(|ts| {
                    if (now_unix_ms >= MIN_UNIX_EPOCH_MS) != (ts >= MIN_UNIX_EPOCH_MS) {
                        "recent".to_owned()
                    } else {
                        let age_secs = now_unix_ms.saturating_sub(ts) / 1_000;
                        format_relative_age(age_secs)
                    }
                })
            })
            .unwrap_or_else(|| "just now".to_owned());
        let duration_label = obj
            .get("duration_label")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| {
                obj.get("duration_ms")
                    .and_then(Value::as_u64)
                    .map(|ms| format!("{:.1}s", (ms as f64) / 1000.0))
            })
            .or_else(|| {
                obj.get("duration_secs")
                    .and_then(Value::as_f64)
                    .filter(|s| s.is_finite() && *s >= 0.0)
                    .map(|s| format!("{s:.1}s"))
            })
            .unwrap_or_else(|| "—".to_owned());
        out.push((
            created_ts_ms,
            DictationEntry {
                id,
                time_label,
                duration_label,
                text: text.to_owned(),
            },
        ));
    }
    // `OwoeVault.listRecords` sorts ascending by `created_at_ms`; order newest-first stably so
    // the most recent dictations lead under `N RECENT` while untimestamped items keep input order.
    out.sort_by_key(|(ts, _)| std::cmp::Reverse(*ts));
    out.into_iter().map(|(_, entry)| entry).collect()
}

/// Parses an `owo-ptyd` `session_list` JSON result into live [`LivePtySessionMeta`] entries for
/// seamless `owo-mux` hot-reload re-attachment.
#[must_use]
pub fn map_ptyd_sessions(
    result: &Map<String, Value>,
    fallback_host: &str,
) -> Vec<LivePtySessionMeta> {
    let Some(items) = result.get("sessions").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let live = obj.get("live").and_then(Value::as_bool).unwrap_or(false);
        if !live {
            continue;
        }
        let rec = obj.get("session").and_then(Value::as_object).unwrap_or(obj);
        if rec
            .get("session_role")
            .and_then(Value::as_str)
            .is_some_and(|role| role.eq_ignore_ascii_case("contextual"))
        {
            continue;
        }
        let Some(session_id) = rec
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let cwd = rec
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let workspace = cwd
            .as_deref()
            .map(workspace_name_from_cwd)
            .unwrap_or_else(|| "shell".to_owned());
        let title = rec
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| workspace.clone(), ToOwned::to_owned);
        let folder_id = rec
            .get("folder_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let host = rec
            .get("host_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "local")
            .map_or_else(|| fallback_host.to_owned(), ToOwned::to_owned);
        let link_state = parse_ptyd_link_state(obj.get("link_state").and_then(Value::as_str));
        let disconnected = link_state == SessionLinkState::Disconnected;
        let child_pid = obj
            .get("child_pid")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&p| p > 0);
        let command = rec
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let agent_profile = obj
            .get("agent_profile")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let title_pinned = obj
            .get("title_pinned")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        out.push(LivePtySessionMeta {
            session_id: session_id.to_owned(),
            title,
            folder_id,
            host,
            workspace,
            cwd,
            live,
            disconnected,
            link_state,
            child_pid,
            command,
            agent_profile,
            title_pinned,
        });
    }
    out
}

/// Parses an `owo-ptyd` `folder_list` JSON result into authoritative [`LivePtyFolderMeta`] entries.
#[must_use]
pub(crate) fn map_ptyd_folders(result: &Map<String, Value>) -> Vec<LivePtyFolderMeta> {
    let Some(items) = result.get("folders").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(folder_id) = obj
            .get("folder_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(folder_id);
        let sort_order = obj.get("sort_order").and_then(Value::as_i64).unwrap_or(0);
        out.push(LivePtyFolderMeta {
            folder_id: folder_id.to_owned(),
            name: name.to_owned(),
            sort_order,
        });
    }
    out
}

/// Snapshot tuple returned by host metrics sampling.
pub type SystemMetricsSnapshot = (
    Option<CpuSample>,
    Option<MemorySample>,
    Option<VolumesSample>,
);

/// Read-only inputs supplied to [`LivePollSchedule`] on each tick.
#[derive(Debug, Clone, Copy)]
pub struct LivePollInputs<'a> {
    pub session_targets: &'a [SessionPollTarget],
    pub active_workspace: Option<(&'a str, &'a Path)>,
    /// Unique canonical workspace roots across open sessions polled in offline mode (`#684`).
    pub ticket_workspaces: &'a [PathBuf],
    pub artifacts_dir: &'a str,
    pub auth_owner_online: bool,
    pub ptyd_owner_online: bool,
}

/// Deterministic `Clock`-driven poll scheduler for host metrics, local agent telemetry,
/// workspace artifacts, and workspace tickets (`#604`).
///
/// Driven strictly by monotonic `now_ms: u64` timestamps from [`Clock`] (zero wall-clock `Instant`,
/// zero threads, zero `thread::sleep`), shared identically between synchronous
/// [`crate::workspace_data_engine::WorkspaceDataEngine::tick`] and background [`LiveDataPoller`].
#[derive(Debug)]
pub struct LivePollSchedule {
    prev_cpu_ticks: Option<Vec<[u32; 4]>>,
    last_metrics_ms: Option<u64>,
    last_agent_telemetry_ms: Option<u64>,
    last_artifacts_ms: Option<u64>,
    last_artifacts_key: Option<(String, PathBuf, String)>,
    last_tickets_ms: Option<u64>,
    last_tickets_key: Option<(String, PathBuf)>,
    last_tickets_ms_by_root: HashMap<PathBuf, u64>,
    last_paused_by_root: HashMap<PathBuf, (TccProtectedFolder, TccGateBlockReason)>,
    last_paused_key: Option<(String, PathBuf, TccProtectedFolder, TccGateBlockReason)>,
    metrics_interval_ms: u64,
    poll_workspace: bool,
}

impl LivePollSchedule {
    /// Creates a fresh poll schedule with `metrics_interval` and optional workspace polling.
    #[must_use]
    pub fn new(metrics_interval: Duration, poll_workspace: bool) -> Self {
        let metrics_interval_ms =
            u64::try_from(metrics_interval.as_millis()).unwrap_or(u64::MAX);
        Self {
            prev_cpu_ticks: None,
            last_metrics_ms: None,
            last_agent_telemetry_ms: None,
            last_artifacts_ms: None,
            last_artifacts_key: None,
            last_tickets_ms: None,
            last_tickets_key: None,
            last_tickets_ms_by_root: HashMap::new(),
            last_paused_by_root: HashMap::new(),
            last_paused_key: None,
            metrics_interval_ms,
            poll_workspace,
        }
    }

    /// Samples host CPU, RAM, and volume metrics immediately through `probe`, sharing this
    /// schedule's `prev_cpu_ticks` baseline.
    pub fn sample_metrics_now<P: HostProbePort + ?Sized>(
        &mut self,
        probe: &P,
    ) -> SystemMetricsSnapshot {
        let cpu = sample_cpu_cores_with_probe(probe, &mut self.prev_cpu_ticks);
        let memory = probe.sample_memory();
        let volumes = sample_volumes_with_probe(probe);
        (cpu, memory, volumes)
    }

    /// Samples host CPU, RAM, and volume metrics when due at `now_ms` (or on `force_refresh`).
    pub fn tick_metrics<P: HostProbePort + ?Sized>(
        &mut self,
        probe: &P,
        now_ms: u64,
        force_refresh: bool,
    ) -> Option<LiveDataUpdate> {
        let due = force_refresh
            || self
                .last_metrics_ms
                .is_none_or(|t| now_ms.saturating_sub(t) >= self.metrics_interval_ms);
        if !due {
            return None;
        }
        let (cpu, memory, volumes) = self.sample_metrics_now(probe);
        self.last_metrics_ms = Some(now_ms);
        Some(LiveDataUpdate::SystemMetrics {
            cpu,
            memory,
            volumes,
        })
    }

    /// Samples descendant agent telemetry when due at `now_ms` (or on `force_refresh`).
    pub fn tick_agent_telemetry<P: HostProbePort + ?Sized>(
        &mut self,
        probe: &P,
        now_ms: u64,
        force_refresh: bool,
        session_targets: &[SessionPollTarget],
    ) -> Vec<LiveDataUpdate> {
        let agent_interval_ms =
            u64::try_from(AGENT_TELEMETRY_INTERVAL.as_millis()).unwrap_or(u64::MAX);
        let due = force_refresh
            || self
                .last_agent_telemetry_ms
                .is_none_or(|t| now_ms.saturating_sub(t) >= agent_interval_ms);
        if !due {
            return Vec::new();
        }
        let updates = if session_targets.is_empty() {
            Vec::new()
        } else {
            probe_sessions_agent_telemetry_with_port(probe, session_targets)
        };
        self.last_agent_telemetry_ms = Some(now_ms);
        updates
    }

    fn emit_tcc_paused_dedup(
        &mut self,
        session_id: &str,
        cwd: &Path,
        folder: TccProtectedFolder,
        reason: TccGateBlockReason,
    ) -> Option<LiveDataUpdate> {
        let key = (session_id.to_owned(), cwd.to_path_buf(), folder, reason);
        if self.last_paused_key.as_ref() != Some(&key) {
            self.last_paused_key = Some(key);
            return Some(LiveDataUpdate::TccScopePaused {
                session_id: session_id.to_owned(),
                cwd: cwd.to_path_buf(),
                folder,
                reason,
            });
        }
        None
    }

    fn is_still_paused_for(
        &self,
        session_id: &str,
        cwd: &Path,
        tcc_gate: &TccScopeGate,
    ) -> bool {
        self.last_paused_key.as_ref().is_some_and(|(s, c, folder, _)| {
            s == session_id && c == cwd && !tcc_gate.check_folder(*folder).is_allowed()
        })
    }

    pub(crate) fn record_artifacts_completed_ms(&mut self, done_ms: u64) {
        self.last_artifacts_ms = Some(done_ms);
    }

    pub(crate) fn record_tickets_completed_ms(&mut self, done_ms: u64) {
        self.last_tickets_ms = Some(done_ms);
    }

    pub(crate) fn record_root_tickets_completed_ms(&mut self, root: &Path, done_ms: u64) {
        if let Some(entry) = self.last_tickets_ms_by_root.get_mut(root) {
            *entry = done_ms;
        }
        if self
            .last_tickets_key
            .as_ref()
            .is_some_and(|(_, p)| p.as_path() == root)
        {
            self.last_tickets_ms = Some(done_ms);
        }
    }

    fn emit_root_paused_dedup(
        &mut self,
        root: &Path,
        active_ws: Option<(&str, &Path)>,
        folder: TccProtectedFolder,
        reason: TccGateBlockReason,
    ) -> Option<LiveDataUpdate> {
        let key = (folder, reason);
        if self.last_paused_by_root.get(root) == Some(&key) {
            return None;
        }
        self.last_paused_by_root.insert(root.to_path_buf(), key);
        let sid = active_ws
            .filter(|(_, p)| *p == root)
            .map_or_else(String::new, |(s, _)| s.to_owned());
        Some(LiveDataUpdate::TccScopePaused {
            session_id: sid,
            cwd: root.to_path_buf(),
            folder,
            reason,
        })
    }

    /// Polls workspace artifacts when due at `now_ms` (gated by `tcc_gate` and `ptyd_owner_online`).
    pub fn tick_workspace_artifacts<P: HostProbePort + ?Sized>(
        &mut self,
        probe: &P,
        now_ms: u64,
        force_refresh: bool,
        inputs: &LivePollInputs<'_>,
        tcc_gate: &mut TccScopeGate,
    ) -> Option<LiveDataUpdate> {
        let (session_id, cwd) = inputs.active_workspace?;
        if !self.poll_workspace || is_placeholder_cwd(cwd) {
            return None;
        }
        if let TccGateDecision::Paused { folder, reason } = tcc_gate.gate_path(cwd) {
            return self.emit_tcc_paused_dedup(session_id, cwd, folder, reason);
        }
        if !force_refresh && self.is_still_paused_for(session_id, cwd, tcc_gate) {
            return None;
        }
        if inputs.ptyd_owner_online {
            return None;
        }
        let interval_ms =
            u64::try_from(WORKSPACE_ARTIFACTS_INTERVAL.as_millis()).unwrap_or(u64::MAX);
        let art_key = (
            session_id.to_owned(),
            cwd.to_path_buf(),
            inputs.artifacts_dir.to_owned(),
        );
        let due = force_refresh
            || self.last_artifacts_key.as_ref() != Some(&art_key)
            || self
                .last_artifacts_ms
                .is_none_or(|t| now_ms.saturating_sub(t) >= interval_ms);
        if !due {
            return None;
        }
        match scan_workspace_artifacts_with_probe(
            probe,
            cwd,
            inputs.artifacts_dir,
            DEFAULT_MAX_ARTIFACTS,
            Some(tcc_gate),
        ) {
            Ok(files) => {
                tcc_gate.observe_success(cwd);
                self.last_paused_key = None;
                self.last_artifacts_key = Some(art_key);
                self.last_artifacts_ms = Some(now_ms);
                Some(LiveDataUpdate::SessionArtifacts {
                    session_id: session_id.to_owned(),
                    cwd: cwd.to_path_buf(),
                    files,
                })
            }
            Err((folder, reason)) => {
                if reason == TccGateBlockReason::EpermLatched {
                    tcc_gate.latch_eperm(folder);
                }
                self.emit_tcc_paused_dedup(session_id, cwd, folder, reason)
            }
        }
    }

    /// Polls workspace tickets when due at `now_ms` (gated by `tcc_gate` and `auth_owner_online`).
    pub fn tick_workspace_tickets<P: HostProbePort + ?Sized>(
        &mut self,
        probe: &P,
        now_ms: u64,
        force_refresh: bool,
        inputs: &LivePollInputs<'_>,
        tcc_gate: &mut TccScopeGate,
    ) -> Option<LiveDataUpdate> {
        let (session_id, cwd) = inputs.active_workspace?;
        if !self.poll_workspace || is_placeholder_cwd(cwd) || inputs.auth_owner_online {
            return None;
        }
        if !tcc_gate.check_path(cwd).is_allowed() {
            return None;
        }
        if !force_refresh && self.is_still_paused_for(session_id, cwd, tcc_gate) {
            return None;
        }
        let interval_ms = u64::try_from(GITHUB_ISSUES_INTERVAL.as_millis()).unwrap_or(u64::MAX);
        let tkt_key = (session_id.to_owned(), cwd.to_path_buf());
        let due = force_refresh
            || self.last_tickets_key.as_ref() != Some(&tkt_key)
            || self
                .last_tickets_ms
                .is_none_or(|t| now_ms.saturating_sub(t) >= interval_ms);
        if !due {
            return None;
        }
        match fetch_workspace_tickets_with_probe(probe, cwd, Some(tcc_gate)) {
            Ok(refresh) => {
                tcc_gate.observe_success(cwd);
                self.last_paused_key = None;
                self.last_tickets_key = Some(tkt_key);
                self.last_tickets_ms = Some(now_ms);
                Some(LiveDataUpdate::SessionGithubIssues {
                    session_id: session_id.to_owned(),
                    cwd: cwd.to_path_buf(),
                    refresh,
                    updated_unix_ms: probe.unix_now_ms(),
                })
            }
            Err((folder, reason)) => {
                if reason == TccGateBlockReason::EpermLatched {
                    tcc_gate.latch_eperm(folder);
                }
                self.emit_tcc_paused_dedup(session_id, cwd, folder, reason)
            }
        }
    }

    /// Polls all due TCC-allowed roots in [`LivePollInputs::ticket_workspaces`] when offline,
    /// falling back to [`Self::tick_workspace_tickets`] when `ticket_workspaces` is empty.
    pub fn tick_workspace_tickets_all<P: HostProbePort + ?Sized>(
        &mut self,
        probe: &P,
        now_ms: u64,
        force_refresh: bool,
        inputs: &LivePollInputs<'_>,
        tcc_gate: &mut TccScopeGate,
    ) -> Vec<LiveDataUpdate> {
        if !self.poll_workspace || inputs.auth_owner_online {
            return Vec::new();
        }
        if inputs.ticket_workspaces.is_empty() {
            self.last_tickets_ms_by_root.clear();
            self.last_paused_by_root.clear();
            return self
                .tick_workspace_tickets(probe, now_ms, force_refresh, inputs, tcc_gate)
                .into_iter()
                .collect();
        }
        let capped = &inputs.ticket_workspaces
            [..inputs
                .ticket_workspaces
                .len()
                .min(crate::workspace_data_engine::MAX_TICKET_ROOTS)];
        self.last_tickets_ms_by_root
            .retain(|r, _| capped.contains(r));
        self.last_paused_by_root.retain(|r, _| capped.contains(r));
        let interval_ms = u64::try_from(GITHUB_ISSUES_INTERVAL.as_millis()).unwrap_or(u64::MAX);
        let active_ws = inputs.active_workspace;
        let mut updates = Vec::new();
        for root in capped {
            if is_placeholder_cwd(root) || crate::session_ledger::is_workspace_uri(root) {
                continue;
            }
            if let TccGateDecision::Paused { folder, reason } = tcc_gate.gate_path(root) {
                if let Some(upd) = self.emit_root_paused_dedup(root, active_ws, folder, reason) {
                    updates.push(upd);
                }
                continue;
            }
            let due = force_refresh
                || self
                    .last_tickets_ms_by_root
                    .get(root)
                    .is_none_or(|t| now_ms.saturating_sub(*t) >= interval_ms);
            if !due {
                continue;
            }
            match fetch_workspace_tickets_with_probe(probe, root, Some(tcc_gate)) {
                Ok(refresh) => {
                    tcc_gate.observe_success(root);
                    self.last_paused_by_root.remove(root);
                    self.last_tickets_ms_by_root.insert(root.clone(), now_ms);
                    let updated_unix_ms = probe.unix_now_ms();
                    if let Some((active_sid, active_cwd)) = active_ws {
                        if active_cwd == root.as_path() {
                            self.last_paused_key = None;
                            self.last_tickets_key = Some((active_sid.to_owned(), root.clone()));
                            self.last_tickets_ms = Some(now_ms);
                            updates.push(LiveDataUpdate::SessionGithubIssues {
                                session_id: active_sid.to_owned(),
                                cwd: root.clone(),
                                refresh,
                                updated_unix_ms,
                            });
                            continue;
                        }
                    }
                    updates.push(LiveDataUpdate::GithubIssues {
                        cwd: root.clone(),
                        refresh,
                        updated_unix_ms,
                    });
                }
                Err((folder, reason)) => {
                    if reason == TccGateBlockReason::EpermLatched {
                        tcc_gate.latch_eperm(folder);
                    }
                    if let Some(upd) = self.emit_root_paused_dedup(root, active_ws, folder, reason)
                    {
                        updates.push(upd);
                    }
                }
            }
        }
        updates
    }

    /// Runs one deterministic synchronous scheduling tick at `now_ms`, returning all emitted updates.
    pub fn tick<P: HostProbePort + ?Sized>(
        &mut self,
        probe: &P,
        now_ms: u64,
        force_refresh: bool,
        inputs: &LivePollInputs<'_>,
        tcc_gate: &mut TccScopeGate,
    ) -> Vec<LiveDataUpdate> {
        let mut updates = Vec::new();
        if let Some(metrics) = self.tick_metrics(probe, now_ms, force_refresh) {
            updates.push(metrics);
        }
        updates.extend(self.tick_agent_telemetry(
            probe,
            now_ms,
            force_refresh,
            inputs.session_targets,
        ));
        let art = self.tick_workspace_artifacts(probe, now_ms, force_refresh, inputs, tcc_gate);
        let art_paused = matches!(art, Some(LiveDataUpdate::TccScopePaused { .. }));
        if let Some(upd) = art {
            updates.push(upd);
        }
        if !inputs.ticket_workspaces.is_empty() || !art_paused {
            updates.extend(self.tick_workspace_tickets_all(
                probe,
                now_ms,
                force_refresh,
                inputs,
                tcc_gate,
            ));
        }
        updates
    }
}

struct PollerSignal {
    shutdown: bool,
    paused: bool,
    refresh_gen: u64,
    wake_gen: u64,
}

pub type LiveWakeCallback = Arc<dyn Fn() + Send + Sync>;

struct PollerSharedState {
    session_targets: Mutex<Vec<SessionPollTarget>>,
    active_workspace: Mutex<Option<(String, PathBuf)>>,
    ticket_workspaces: Mutex<Vec<PathBuf>>,
    artifacts_dir: Mutex<String>,
    tcc_gate: Mutex<TccScopeGate>,
    single_owner_online: Mutex<(bool, bool)>,
    wake_callback: Mutex<Option<LiveWakeCallback>>,
    signal: (Mutex<PollerSignal>, Condvar),
}

/// Initial state applied to [`LiveDataPoller`] atomically before the worker thread starts,
/// eliminating startup races when a window starts paused/occluded (`#596`) or with pre-synced
/// TCC/owner state (`#597`).
pub(crate) struct LivePollerInit {
    pub tcc_gate: TccScopeGate,
    pub poll_workspace: bool,
    pub metrics_interval: Duration,
    pub paused: bool,
    pub single_owner_online: (bool, bool),
    pub active_workspace: Option<(String, PathBuf)>,
    pub ticket_workspaces: Vec<PathBuf>,
    pub artifacts_dir: String,
    pub session_targets: Vec<SessionPollTarget>,
    pub wake_callback: Option<LiveWakeCallback>,
}

impl PollerSharedState {
    fn from_init(init: LivePollerInit) -> Self {
        let artifacts_dir = {
            let trimmed = init.artifacts_dir.trim();
            if trimmed.is_empty() {
                DEFAULT_ARTIFACTS_DIR.to_owned()
            } else {
                trimmed.to_owned()
            }
        };
        Self {
            session_targets: Mutex::new(init.session_targets),
            active_workspace: Mutex::new(init.active_workspace),
            ticket_workspaces: Mutex::new(init.ticket_workspaces),
            artifacts_dir: Mutex::new(artifacts_dir),
            tcc_gate: Mutex::new(init.tcc_gate),
            single_owner_online: Mutex::new(init.single_owner_online),
            wake_callback: Mutex::new(init.wake_callback),
            signal: (
                Mutex::new(PollerSignal {
                    shutdown: false,
                    paused: init.paused,
                    refresh_gen: 0,
                    wake_gen: 0,
                }),
                Condvar::new(),
            ),
        }
    }

    fn is_shutdown(&self) -> bool {
        self.signal.0.lock().ok().is_none_or(|g| g.shutdown)
    }
}

/// Background live-data poller for host metrics, local agent-session telemetry, workspace
/// artifacts (configurable `mux.artifacts_dir`), and workspace tickets (local or GitHub)
/// without ever stalling the render loop.
///
/// Driven through [`HostProbePort`] and [`Clock`] (zero wall-clock `Instant`), preserving the `#596`
/// `0.0%` idle Condvar pause gate and `#597` tri-state TCC scope gating.
pub struct LiveDataPoller {
    rx: mpsc::Receiver<LiveDataUpdate>,
    shared: Arc<PollerSharedState>,
    handle: Option<JoinHandle<()>>,
}

impl LiveDataPoller {
    /// Spawns the background live-data sampler backed by [`LiveMacOsHostProbe`] and [`UptimeClock`].
    #[must_use]
    pub fn spawn(_initial_cwd: PathBuf) -> Self {
        Self::spawn_with_probe_and_clock(
            Arc::new(LiveMacOsHostProbe),
            Arc::new(UptimeClock::new()),
            TccScopeGate::new(),
            true,
            SYSTEM_METRICS_INTERVAL,
        )
    }

    /// Spawns the background sampler with an explicit [`HostProbePort`], [`Clock`], initial
    /// [`TccScopeGate`], workspace polling toggle, and metrics cadence.
    #[must_use]
    pub fn spawn_with_probe_and_clock(
        probe: Arc<dyn HostProbePort>,
        clock: Arc<dyn Clock + Send + Sync>,
        initial_tcc_gate: TccScopeGate,
        poll_workspace: bool,
        metrics_interval: Duration,
    ) -> Self {
        Self::spawn_with_init(
            probe,
            clock,
            LivePollerInit {
                tcc_gate: initial_tcc_gate,
                poll_workspace,
                metrics_interval,
                paused: false,
                single_owner_online: (false, false),
                active_workspace: None,
                ticket_workspaces: Vec::new(),
                artifacts_dir: DEFAULT_ARTIFACTS_DIR.to_owned(),
                session_targets: Vec::new(),
                wake_callback: None,
            },
        )
    }

    /// Spawns the background sampler with all initial state populated before the thread starts.
    #[must_use]
    pub(crate) fn spawn_with_init(
        probe: Arc<dyn HostProbePort>,
        clock: Arc<dyn Clock + Send + Sync>,
        init: LivePollerInit,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let schedule = LivePollSchedule::new(init.metrics_interval, init.poll_workspace);
        let shared = Arc::new(PollerSharedState::from_init(init));
        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("owo-mux-live-data".to_owned())
            .spawn(move || {
                run_live_data_loop(tx, worker_shared, probe, clock, schedule);
            })
            .ok();
        Self { rx, shared, handle }
    }

    /// Registers a coalesced host wake callback invoked whenever a fresh live metrics update is
    /// enqueued so a visible parked Biome #1 window repaints immediately (`#596`).
    pub fn set_wake_callback(&self, callback: Option<LiveWakeCallback>) {
        if let Ok(mut guard) = self.shared.wake_callback.lock() {
            *guard = callback;
        }
    }

    /// Overrides `$HOME` on the poller's [`TccScopeGate`] (tests).
    pub fn set_tcc_home_override(&self, home: Option<PathBuf>) {
        if let Ok(mut gate) = self.shared.tcc_gate.lock() {
            gate.set_home_override(home);
        }
    }

    /// Updates tri-state DR status on the poller's [`TccScopeGate`].
    pub fn set_tcc_dr_state(&self, dr_state: TccDrState) {
        if let Ok(mut gate) = self.shared.tcc_gate.lock() {
            gate.set_dr_state(dr_state);
        }
    }

    /// Synchronizes the poller's [`TccScopeGate`] from merged `permissions.local` rows.
    pub fn sync_tcc_from_permissions(&self, rows: &[PermissionHealthRow]) {
        if let Ok(mut gate) = self.shared.tcc_gate.lock() {
            sync_tcc_gate_from_permissions(&mut gate, rows);
        }
    }

    /// Explicitly unlocks a paused TCC folder scope (only when `dr_stable == true`) and wakes
    /// the poller immediately so workspace scans resume cleanly.
    pub fn unlock_tcc_scope(&self, folder: TccProtectedFolder) -> bool {
        let unlocked = self
            .shared
            .tcc_gate
            .lock()
            .ok()
            .is_some_and(|mut gate| gate.unlock_scope(folder));
        if unlocked {
            self.trigger_refresh();
        }
        unlocked
    }

    /// Configures single-owner consolidation: when `auth_online == true`, `owo-authd` owns
    /// workspace git/ticket probes; when `ptyd_online == true`, signed `owo-ptyd` owns workspace
    /// artifact scans so `OwO Mux` never triggers duplicate parallel TCC probes.
    pub fn set_single_owner_online(&self, auth_online: bool, ptyd_online: bool) {
        if let Ok(mut owners) = self.shared.single_owner_online.lock() {
            *owners = (auth_online, ptyd_online);
        }
    }

    /// Updates the active session `(session_id, cwd)` used for workspace artifacts and tickets
    /// polling, waking the background poller immediately when changed.
    pub fn set_active_workspace(&self, session_id: String, cwd: PathBuf) {
        let next = Some((session_id, cwd));
        if let Ok(mut guard) = self.shared.active_workspace.lock() {
            if *guard != next {
                *guard = next;
                drop(guard);
                self.trigger_refresh();
            }
        }
    }

    /// Clears the poller's active workspace (e.g. when switching to an `ExternalApp` without a
    /// repo) while preserving multi-root [`Self::set_ticket_workspaces`] polling.
    pub fn clear_active_workspace(&self) {
        if let Ok(mut guard) = self.shared.active_workspace.lock() {
            *guard = None;
        }
    }

    /// Updates the unique canonical workspace roots polled for cross-session offline tickets.
    pub fn set_ticket_workspaces(&self, workspaces: Vec<PathBuf>) {
        if let Ok(mut guard) = self.shared.ticket_workspaces.lock() {
            if *guard != workspaces {
                let has_new_root = workspaces.iter().any(|w| !guard.contains(w));
                *guard = workspaces;
                drop(guard);
                if has_new_root {
                    let (lock, cvar) = &self.shared.signal;
                    if let Ok(mut sig) = lock.lock() {
                        sig.wake_gen = sig.wake_gen.wrapping_add(1);
                        cvar.notify_all();
                    }
                }
            }
        }
    }

    /// Updates the configured workspace artifacts directory (`mux.artifacts_dir`), waking the
    /// background poller immediately when changed.
    pub fn set_artifacts_dir(&self, dir: String) {
        let normalized = {
            let t = dir.trim();
            if t.is_empty() {
                DEFAULT_ARTIFACTS_DIR.to_owned()
            } else {
                t.to_owned()
            }
        };
        if let Ok(mut guard) = self.shared.artifacts_dir.lock() {
            if *guard != normalized {
                *guard = normalized;
                drop(guard);
                self.trigger_refresh();
            }
        }
    }

    /// Replaces the tracked live PTY sessions polled every ~2s for descendant agent detection
    /// and Layer B local transcript CTX.
    pub fn set_session_targets(&self, targets: Vec<SessionPollTarget>) {
        if let Ok(mut guard) = self.shared.session_targets.lock() {
            if *guard != targets {
                *guard = targets;
            }
        }
    }

    /// Request immediate local sampling. The Control bridge handles explicit owner refreshes.
    pub fn trigger_refresh(&self) {
        let (lock, cvar) = &self.shared.signal;
        if let Ok(mut guard) = lock.lock() {
            guard.refresh_gen = guard.refresh_gen.wrapping_add(1);
            cvar.notify_all();
        }
    }

    /// Pauses or resumes background OS/metrics polling when the Mux window is occluded,
    /// hidden, or minimized (`#596` `0.0%` idle CPU gate). While paused the worker parks
    /// unconditionally on a `Condvar` with zero timer wakeups; resuming triggers an immediate
    /// refresh so live metrics snap current on window reveal.
    pub fn set_paused(&self, paused: bool) {
        let (lock, cvar) = &self.shared.signal;
        if let Ok(mut guard) = lock.lock() {
            if guard.paused != paused {
                guard.paused = paused;
                if !paused {
                    guard.refresh_gen = guard.refresh_gen.wrapping_add(1);
                }
                cvar.notify_all();
            }
        }
    }

    /// Returns `true` when background polling is currently parked for window occlusion/hide.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.shared.signal.0.lock().ok().is_some_and(|g| g.paused)
    }

    /// Non-blocking drain of all pending [`LiveDataUpdate`] messages ready for the UI.
    #[must_use]
    pub fn drain_updates(&self) -> Vec<LiveDataUpdate> {
        let mut out = Vec::new();
        while let Ok(msg) = self.rx.try_recv() {
            out.push(msg);
        }
        out
    }
}

impl Drop for LiveDataPoller {
    fn drop(&mut self) {
        let (lock, cvar) = &self.shared.signal;
        if let Ok(mut guard) = lock.lock() {
            guard.shutdown = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn fail_closed_lock_gate() -> TccScopeGate {
    let mut gate = TccScopeGate::new();
    gate.set_dr_state(TccDrState::Unstable);
    gate
}

fn sync_tcc_outcome_back(
    shared_gate: &Mutex<TccScopeGate>,
    cwd: &Path,
    update: Option<&LiveDataUpdate>,
) {
    let Ok(mut gate) = shared_gate.lock() else {
        return;
    };
    match update {
        Some(
            LiveDataUpdate::SessionArtifacts { .. }
            | LiveDataUpdate::SessionGithubIssues { .. }
            | LiveDataUpdate::GithubIssues { .. },
        ) => {
            gate.observe_success(cwd);
        }
        Some(LiveDataUpdate::TccScopePaused {
            folder,
            reason: TccGateBlockReason::EpermLatched,
            ..
        }) => {
            gate.latch_eperm(*folder);
        }
        _ => {}
    }
}

fn run_live_data_loop(
    tx: mpsc::Sender<LiveDataUpdate>,
    shared: Arc<PollerSharedState>,
    probe: Arc<dyn HostProbePort>,
    clock: Arc<dyn Clock + Send + Sync>,
    mut schedule: LivePollSchedule,
) {
    let mut seen_refresh_gen: u64 = 0;

    loop {
        let (shutdown, current_refresh_gen, seen_wake_gen) = {
            let (lock, cvar) = &shared.signal;
            let Ok(mut guard) = lock.lock() else {
                break;
            };
            while guard.paused && !guard.shutdown {
                guard = match cvar.wait(guard) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
            (guard.shutdown, guard.refresh_gen, guard.wake_gen)
        };
        if shutdown {
            break;
        }
        let force_refresh = current_refresh_gen != seen_refresh_gen;
        seen_refresh_gen = current_refresh_gen;

        let now_ms = clock.now_ms();
        if let Some(metrics) = schedule.tick_metrics(&probe, now_ms, force_refresh) {
            if tx.send(metrics).is_err() {
                break;
            }
            if let Some(cb) = shared.wake_callback.lock().ok().and_then(|g| g.clone()) {
                cb();
            }
        }

        if shared.is_shutdown() {
            break;
        }

        let targets_snap = shared
            .session_targets
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();
        for update in schedule.tick_agent_telemetry(&probe, clock.now_ms(), force_refresh, &targets_snap) {
            if tx.send(update).is_err() {
                return;
            }
        }

        if shared.is_shutdown() {
            break;
        }

        if schedule.poll_workspace {
            let ws_snap = shared
                .active_workspace
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .filter(|(_, p)| !is_placeholder_cwd(p));
            let ticket_roots = shared
                .ticket_workspaces
                .lock()
                .ok()
                .map(|g| g.clone())
                .unwrap_or_default();
            if ws_snap.is_some() || !ticket_roots.is_empty() {
                let (auth_owner_online, ptyd_owner_online) = shared
                    .single_owner_online
                    .lock()
                    .ok()
                    .map(|g| *g)
                    .unwrap_or((false, false));
                let art_dir = shared
                    .artifacts_dir
                    .lock()
                    .ok()
                    .map(|g| g.clone())
                    .unwrap_or_else(|| DEFAULT_ARTIFACTS_DIR.to_owned());
                let active_ref = ws_snap
                    .as_ref()
                    .map(|(sid, p)| (sid.as_str(), p.as_path()));
                let poll_inputs = LivePollInputs {
                    session_targets: &[],
                    active_workspace: active_ref,
                    ticket_workspaces: &ticket_roots,
                    artifacts_dir: &art_dir,
                    auth_owner_online,
                    ptyd_owner_online,
                };

                let mut art_paused = false;
                if let Some((_, ref cwd)) = ws_snap {
                    // Never hold `shared.tcc_gate.lock()` across filesystem scans or CLI subprocesses.
                    let mut local_gate = shared
                        .tcc_gate
                        .lock()
                        .map_or_else(|_| fail_closed_lock_gate(), |g| g.clone());
                    let art_upd = schedule.tick_workspace_artifacts(
                        &probe,
                        clock.now_ms(),
                        force_refresh,
                        &poll_inputs,
                        &mut local_gate,
                    );
                    if matches!(art_upd, Some(LiveDataUpdate::SessionArtifacts { .. })) {
                        schedule.record_artifacts_completed_ms(clock.now_ms());
                    }
                    art_paused = matches!(art_upd, Some(LiveDataUpdate::TccScopePaused { .. }));
                    sync_tcc_outcome_back(&shared.tcc_gate, cwd, art_upd.as_ref());
                    if let Some(upd) = art_upd {
                        if tx.send(upd).is_err() {
                            break;
                        }
                    }
                }

                if shared.is_shutdown() {
                    break;
                }

                if !ticket_roots.is_empty() || (!art_paused && ws_snap.is_some()) {
                    let mut ticket_gate = shared
                        .tcc_gate
                        .lock()
                        .map_or_else(|_| fail_closed_lock_gate(), |g| g.clone());
                    let tkt_updates = schedule.tick_workspace_tickets_all(
                        &probe,
                        clock.now_ms(),
                        force_refresh,
                        &poll_inputs,
                        &mut ticket_gate,
                    );
                    let completed_ms = clock.now_ms();
                    for upd in tkt_updates {
                        match &upd {
                            LiveDataUpdate::SessionGithubIssues { cwd, .. } => {
                                schedule.record_tickets_completed_ms(completed_ms);
                                schedule.record_root_tickets_completed_ms(cwd, completed_ms);
                                sync_tcc_outcome_back(&shared.tcc_gate, cwd, Some(&upd));
                            }
                            LiveDataUpdate::GithubIssues { cwd, .. } => {
                                schedule.record_root_tickets_completed_ms(cwd, completed_ms);
                                sync_tcc_outcome_back(&shared.tcc_gate, cwd, Some(&upd));
                            }
                            LiveDataUpdate::TccScopePaused { cwd, .. } => {
                                sync_tcc_outcome_back(&shared.tcc_gate, cwd, Some(&upd));
                            }
                            _ => {}
                        }
                        if tx.send(upd).is_err() {
                            return;
                        }
                    }
                }
            }
        }

        if shared.is_shutdown() {
            break;
        }

        let (lock, cvar) = &shared.signal;
        if let Ok(guard) = lock.lock() {
            let _ = cvar.wait_timeout_while(guard, POLLER_SLEEP_SLICE, |s| {
                !s.shutdown
                    && !s.paused
                    && s.refresh_gen == seen_refresh_gen
                    && s.wake_gen == seen_wake_gen
            });
        }
    }
}

/// Filesystem identity snapshot of an executable binary on disk (`dev`, `ino`, `mtime`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BinaryIdentity {
    pub dev: u64,
    pub ino: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
}

/// Inspects `path` (following symlinks) via [`HostProbePort`] and returns its [`BinaryIdentity`]
/// if it is an existing, executable regular file.
#[must_use]
pub(crate) fn inspect_executable_identity_with_probe<P: HostProbePort + ?Sized>(
    probe: &P,
    path: &Path,
) -> Option<BinaryIdentity> {
    let meta = probe.metadata(path).ok()?;
    meta.is_executable_file().then(|| meta.to_binary_identity())
}

/// Resolves `$OWO_HOME/global/releases/current/owo-mux` via [`HostProbePort`] without hardcoding
/// any machine paths.
#[must_use]
pub(crate) fn resolve_release_current_binary_with_probe<P: HostProbePort + ?Sized>(
    probe: &P,
    owo_home_override: Option<&Path>,
) -> Option<PathBuf> {
    let base = owo_home_override
        .map(PathBuf::from)
        .or_else(|| probe.env_var_os("OWO_HOME").map(PathBuf::from))
        .or_else(|| user_home_dir_with_probe(probe).map(|h| h.join(".owo")))?;
    Some(
        base.join("global")
            .join("releases")
            .join("current")
            .join("owo-mux"),
    )
}

/// Resolves `$OWO_HOME/global/releases/current/owo-mux` without hardcoding any machine paths.
#[must_use]
pub fn resolve_release_current_binary(owo_home_override: Option<&Path>) -> Option<PathBuf> {
    resolve_release_current_binary_with_probe(&LiveMacOsHostProbe, owo_home_override)
}

#[derive(Debug, Clone)]
struct WatchedBinary {
    path: PathBuf,
    startup_identity: Option<BinaryIdentity>,
}

impl WatchedBinary {
    fn capture<P: HostProbePort + ?Sized>(probe: &P, path: PathBuf) -> Self {
        let startup_identity = inspect_executable_identity_with_probe(probe, &path);
        Self {
            path,
            startup_identity,
        }
    }

    fn has_changed<P: HostProbePort + ?Sized>(&self, probe: &P) -> bool {
        let Some(start) = self.startup_identity else {
            return false;
        };
        inspect_executable_identity_with_probe(probe, &self.path).is_some_and(|now| now != start)
    }

    fn is_executable_now<P: HostProbePort + ?Sized>(&self, probe: &P) -> bool {
        inspect_executable_identity_with_probe(probe, &self.path).is_some()
    }
}

/// Tracks startup `(dev, ino, mtime)` of `current_exe` and the release-channel symlink
/// (`$OWO_HOME/global/releases/current/owo-mux`) through [`HostProbePort`] to detect on-disk
/// binary updates for `Cmd+R` and resolve the target binary for `Cmd+Shift+R`.
#[derive(Debug, Clone)]
pub struct BinaryWatch<P: HostProbePort = LiveMacOsHostProbe> {
    probe: P,
    primary_exe: Option<WatchedBinary>,
    release_exe: Option<WatchedBinary>,
}

impl BinaryWatch<LiveMacOsHostProbe> {
    /// Snapshots executable identities at process startup using [`LiveMacOsHostProbe`].
    #[must_use]
    pub fn capture(current_exe: Option<PathBuf>, release_exe: Option<PathBuf>) -> Self {
        Self::capture_with_probe(LiveMacOsHostProbe, current_exe, release_exe)
    }
}

impl<P: HostProbePort> BinaryWatch<P> {
    /// Snapshots executable identities using an explicit [`HostProbePort`] (zero disk I/O in tests).
    #[must_use]
    pub fn capture_with_probe(
        probe: P,
        current_exe: Option<PathBuf>,
        release_exe: Option<PathBuf>,
    ) -> Self {
        let dedup_release = match (&current_exe, release_exe) {
            (Some(cur), Some(rel)) if cur == &rel => None,
            (_, rel) => rel,
        };
        let primary_exe = current_exe.map(|p| WatchedBinary::capture(&probe, p));
        let release_exe = dedup_release.map(|p| WatchedBinary::capture(&probe, p));
        Self {
            probe,
            primary_exe,
            release_exe,
        }
    }

    /// Returns the path to re-exec if a watched executable's `(dev, ino, mtime)` changed since
    /// startup (e.g., atomic `mv` replacement or `releases/current` symlink swap).
    #[must_use]
    pub fn updated_binary_path(&self) -> Option<PathBuf> {
        if let Some(ref rel) = self.release_exe {
            if rel.has_changed(&self.probe) {
                return Some(rel.path.clone());
            }
        }
        if let Some(ref primary) = self.primary_exe {
            if primary.has_changed(&self.probe) {
                return Some(primary.path.clone());
            }
        }
        None
    }

    /// Returns the preferred executable target for unconditional `Cmd+Shift+R` reload:
    /// an updated binary if present, else `current_exe`, else `releases/current/owo-mux`.
    #[must_use]
    pub fn force_reload_target(&self) -> Option<PathBuf> {
        if let Some(updated) = self.updated_binary_path() {
            return Some(updated);
        }
        if let Some(ref primary) = self.primary_exe {
            if primary.is_executable_now(&self.probe) {
                return Some(primary.path.clone());
            }
        }
        if let Some(ref rel) = self.release_exe {
            if rel.is_executable_now(&self.probe) {
                return Some(rel.path.clone());
            }
        }
        None
    }
}

#[cfg(test)]
mod daemon_health_tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::clock::ManualClock;
    use crate::host_probe::FakeHostProbe;
    use serde_json::json;

    #[test]
    fn service_health_sampler_populates_live_pid_hw_alias_and_fails_closed_on_invalid_pids(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let my_pid = std::process::id();
        let health_val = json!({
            "hub_pid": my_pid,
            "services": [
                { "service_id": "ptyd", "online": true, "owner": { "pid": my_pid, "pidversion": 1 } },
                { "service_id": "hw", "online": true, "owner": { "pid": 999_999_999u32, "pidversion": 1 } },
                { "service_id": "auth", "online": false, "owner": { "pid": my_pid, "pidversion": 1 } }
            ]
        });
        let health_map = health_val
            .as_object()
            .ok_or("expected JSON object for health snapshot")?;

        let clock = ManualClock::new(10_000);
        let mut sampler = DaemonProcessSampler::default();
        let (rows0, speak_on) = map_service_health_to_daemons_with_sampler(
            health_map,
            true,
            Some((&mut sampler, &LiveMacOsHostProbe, clock.now_ms())),
        );
        assert!(!speak_on);

        let owod = rows0
            .iter()
            .find(|r| r.name == "owod")
            .ok_or("missing owod row")?;
        assert!(owod.online);
        let ptyd = rows0
            .iter()
            .find(|r| r.name == "owo-ptyd")
            .ok_or("missing owo-ptyd row")?;
        assert!(ptyd.online);
        let hw = rows0
            .iter()
            .find(|r| r.name == "owo-hw-broker")
            .ok_or("missing owo-hw-broker row")?;
        assert!(hw.online, "service_id=\"hw\" must map to owo-hw-broker");
        assert_eq!(hw.cpu_pct, 0.0, "invalid PID must fail closed to 0.0% CPU");
        assert_eq!(hw.mem_mb, 0, "invalid PID must fail closed to 0 MB RAM");

        let auth = rows0
            .iter()
            .find(|r| r.name == "owo-authd")
            .ok_or("missing owo-authd row")?;
        assert!(!auth.online);
        assert_eq!(auth.cpu_pct, 0.0, "offline daemon must report 0.0% CPU");
        assert_eq!(auth.mem_mb, 0, "offline daemon must report 0 MB RAM");

        #[cfg(target_os = "macos")]
        {
            assert!(
                owod.mem_mb > 0,
                "live hub_pid must sample non-zero physical RAM on macOS"
            );
            assert!(
                ptyd.mem_mb > 0,
                "live service owner.pid must sample non-zero physical RAM on macOS"
            );
            // Burn a tiny slice of CPU then sample again to exercise delta CPU%.
            let mut acc: u64 = 0;
            for i in 0..250_000u64 {
                acc = acc.wrapping_add(i.wrapping_mul(31));
            }
            std::hint::black_box(acc);
            clock.advance_ms(20);
            let (rows1, _) = map_service_health_to_daemons_with_sampler(
                health_map,
                true,
                Some((&mut sampler, &LiveMacOsHostProbe, clock.now_ms())),
            );
            let owod1 = rows1
                .iter()
                .find(|r| r.name == "owod")
                .ok_or("missing owod row on second sample")?;
            assert!(owod1.mem_mb > 0);
            assert!(
                owod1.cpu_pct.is_finite() && owod1.cpu_pct >= 0.0,
                "delta cpu_pct must be finite and non-negative (got {})",
                owod1.cpu_pct
            );
        }

        // Legacy `service_id = "hw-broker"` alias still maps to `owo-hw-broker`.
        let legacy_val = json!({
            "services": [
                { "service_id": "hw-broker", "online": true }
            ]
        });
        let legacy_map = legacy_val.as_object().ok_or("expected legacy map")?;
        let (legacy_rows, _) = map_service_health_to_daemons(legacy_map, true);
        assert!(legacy_rows
            .iter()
            .any(|r| r.name == "owo-hw-broker" && r.online));

        Ok(())
    }

    #[test]
    fn session_artifacts_and_poller_session_switch_isolate_sessions_cleanly(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root =
            std::env::temp_dir().join(format!("owo-210-unit-{}-{nanos}", std::process::id()));
        let owo_home = root.join("owo-home");
        let shared_repo = root.join("shared-repo");
        let shared_sub = shared_repo.join("src");
        fs::create_dir_all(shared_repo.join(".git"))?;
        fs::create_dir_all(&shared_sub)?;
        fs::create_dir_all(owo_home.join("artifacts").join("sess-a"))?;
        fs::create_dir_all(owo_home.join("artifacts").join("sess-b"))?;
        fs::create_dir_all(shared_repo.join(".owo").join("artifacts").join("sess-a"))?;
        fs::create_dir_all(shared_repo.join(".owo").join("artifacts").join("sess-b"))?;
        fs::create_dir_all(shared_repo.join(".owo").join("artifacts"))?;

        fs::write(
            owo_home.join("artifacts").join("global-unrelated.md"),
            "# Global\n",
        )?;
        fs::write(
            owo_home.join("artifacts").join("sess-a").join("a-home.md"),
            "# A home\n",
        )?;
        fs::write(
            owo_home.join("artifacts").join("sess-b").join("b-home.md"),
            "# B home\n",
        )?;
        fs::write(
            shared_repo
                .join(".owo")
                .join("artifacts")
                .join("sess-a")
                .join("a-local.json"),
            "{}",
        )?;
        fs::write(
            shared_repo
                .join(".owo")
                .join("artifacts")
                .join("sess-b")
                .join("b-local.json"),
            "{}",
        )?;
        fs::write(
            shared_repo
                .join(".owo")
                .join("artifacts")
                .join("repo-shared.md"),
            "# Repo\n",
        )?;

        assert_eq!(
            resolve_git_repo_root_with_probe(&LiveMacOsHostProbe, &shared_sub),
            Some(fs::canonicalize(&shared_repo)?)
        );

        // Two sessions in the SAME cwd stay isolated on their own session subdirs while seeing top-level global artifacts.
        use owo_ptyd::artifacts::scan_session_artifacts;
        let a_titles: Vec<String> =
            scan_session_artifacts("sess-a", &shared_sub, Some(&owo_home), 25)
                .into_iter()
                .map(|a| a.title)
                .collect();
        assert!(a_titles.iter().any(|t| t == "a-home.md"));
        assert!(a_titles.iter().any(|t| t == "a-local.json"));
        assert!(a_titles.iter().any(|t| t == "repo-shared.md"));
        assert!(a_titles.iter().any(|t| t == "global-unrelated.md"));
        assert!(!a_titles
            .iter()
            .any(|t| matches!(t.as_str(), "b-home.md" | "b-local.json")));

        let b_titles: Vec<String> =
            scan_session_artifacts("sess-b", &shared_sub, Some(&owo_home), 25)
                .into_iter()
                .map(|a| a.title)
                .collect();
        assert!(b_titles.iter().any(|t| t == "b-home.md"));
        assert!(b_titles.iter().any(|t| t == "b-local.json"));
        assert!(b_titles.iter().any(|t| t == "repo-shared.md"));
        assert!(b_titles.iter().any(|t| t == "global-unrelated.md"));
        assert!(!b_titles
            .iter()
            .any(|t| matches!(t.as_str(), "a-home.md" | "a-local.json")));

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn issue_391_shallowest_agent_pid_live_cwd_and_shared_cwd_ambiguity_refusal(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "owo-mux-live-data-391-{}-{}",
            std::process::id(),
            current_unix_ms()
        ));
        let repo_a = root.join("repo-a");
        let repo_b = root.join("repo-b");
        fs::create_dir_all(&repo_a)?;
        fs::create_dir_all(&repo_b)?;

        // 1. Shallowest matching agent process wins over deeper subagent child, returning agent_pid.
        let ps = parse_ps_table(
            "100 1 /bin/zsh\n\
             101 100 /usr/local/bin/agy --conversation conv-main\n\
             102 101 /usr/local/bin/claude --resume subagent-child\n",
        );
        let resolved = resolve_descendant_agent_process(100, &ps);
        assert!(resolved.is_some());
        if let Some((agent_pid, profile, args)) = resolved {
            assert_eq!(agent_pid, 101);
            assert_eq!(profile.id(), "agy");
            assert_eq!(args, vec!["--conversation", "conv-main"]);
        }

        // 2. Two live Claude sessions sharing the same canonical CWD without `--resume` or open-FD
        //    must BOTH return `None` (refuse to guess), whereas a third session in a different live
        //    process CWD (`PROC_PIDVNODEPATHINFO`) or with an open-FD disambiguator resolves cleanly.
        let canon_a = fs::canonicalize(&repo_a)?;
        let canon_b = fs::canonicalize(&repo_b)?;
        let slug_of = |p: &Path| -> String {
            p.to_string_lossy()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
                .collect()
        };
        let claude_a = root.join(".claude/projects").join(slug_of(&canon_a));
        let claude_b = root.join(".claude/projects").join(slug_of(&canon_b));
        fs::create_dir_all(&claude_a)?;
        fs::create_dir_all(&claude_b)?;
        let file_a1 = claude_a.join("sess-a1.jsonl");
        let file_b1 = claude_b.join("sess-b1.jsonl");
        fs::write(
            &file_a1,
            "{\"type\":\"assistant\",\"isSidechain\":false,\"message\":{\"model\":\"claude-opus-4-6\",\"usage\":{\"input_tokens\":60000}}}\n",
        )?;
        fs::write(
            &file_b1,
            "{\"type\":\"assistant\",\"isSidechain\":false,\"message\":{\"model\":\"claude-opus-4-6\",\"usage\":{\"input_tokens\":100000}}}\n",
        )?;

        let procs = parse_ps_table(
            "200 1 /bin/zsh\n\
             201 200 /usr/local/bin/claude\n\
             300 1 /bin/zsh\n\
             301 300 /usr/local/bin/claude\n\
             400 1 /bin/zsh\n\
             401 400 /usr/local/bin/claude\n",
        );
        let targets = vec![
            SessionPollTarget {
                session_id: "s-a1".into(),
                child_pid: Some(200),
                cwd: Some(repo_a.clone()),
                command: Some("/bin/zsh".into()),
                agent_profile: None,
                explicit_telemetry_active: false,
            },
            SessionPollTarget {
                session_id: "s-a2".into(),
                child_pid: Some(300),
                cwd: Some(repo_a.clone()),
                command: Some("/bin/zsh".into()),
                agent_profile: None,
                explicit_telemetry_active: false,
            },
            SessionPollTarget {
                session_id: "s-b-cd".into(),
                child_pid: Some(400),
                // Spawn CWD was repo_a, but live process CWD moved to repo_b!
                cwd: Some(repo_a.clone()),
                command: Some("/bin/zsh".into()),
                agent_profile: None,
                explicit_telemetry_active: false,
            },
        ];

        let updates = probe_sessions_agent_telemetry_with_meta(
            &targets,
            &procs,
            Some(&root),
            None,
            None,
            1_800_000_000_000,
            |pid| match pid {
                201 => ProcessRuntimeMeta {
                    cwd: Some(repo_a.clone()),
                    start_time: Some(UNIX_EPOCH),
                    open_paths: Vec::new(),
                },
                301 => ProcessRuntimeMeta {
                    cwd: Some(repo_a.clone()),
                    start_time: Some(UNIX_EPOCH),
                    open_paths: vec![file_a1.clone()],
                },
                401 => ProcessRuntimeMeta {
                    cwd: Some(repo_b.clone()),
                    start_time: Some(UNIX_EPOCH),
                    open_paths: Vec::new(),
                },
                _ => ProcessRuntimeMeta::default(),
            },
        );

        let ctx_for = |sid: &str| -> Option<u8> {
            updates.iter().find_map(|u| match u {
                LiveDataUpdate::SessionAgentTelemetry {
                    session_id,
                    ctx_pct,
                    ..
                } if session_id == sid => *ctx_pct,
                _ => None,
            })
        };
        // s-a1 has NO open-FD / `--resume` while sharing (claude, repo_a) with s-a2 => refuses to guess!
        assert_eq!(ctx_for("s-a1"), None);
        // s-a2 HAS an open-FD disambiguator => resolves 30% cleanly!
        assert_eq!(ctx_for("s-a2"), Some(30));
        // s-b-cd's live process CWD is repo_b (not shared!) => resolves 50% cleanly!
        assert_eq!(ctx_for("s-b-cd"), Some(50));

        #[cfg(target_os = "macos")]
        {
            let open_probe_file = root.join("live-open-fd-check.jsonl");
            let _held = fs::File::create(&open_probe_file)?;
            let self_cwd = LiveMacOsHostProbe.probe_process_cwd(std::process::id());
            assert!(
                self_cwd.is_some(),
                "probe_process_cwd must resolve live CWD for current process"
            );
            let self_meta = LiveMacOsHostProbe.inspect_process_runtime_meta(std::process::id());
            assert_eq!(self_meta.cwd, self_cwd);
            assert!(
                self_meta.start_time.is_some(),
                "PROC_PIDTBSDINFO must resolve process start_time for current process"
            );
            let canon_probe = fs::canonicalize(&open_probe_file)?;
            assert!(
                self_meta.open_paths.iter().any(|p| {
                    p == &open_probe_file
                        || fs::canonicalize(p).ok().as_ref() == Some(&canon_probe)
                }),
                "PROC_PIDLISTFDS + PROC_PIDFDVNODEPATHINFO must detect open .jsonl FD (got {:?})",
                self_meta.open_paths
            );
        }

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn generic_shell_placeholder_cwd_uses_cwd_only_probe_without_fd_scan() {
        let mut full_meta_calls = 0usize;
        let mut cwd_only_calls = 0usize;
        let targets = vec![SessionPollTarget {
            session_id: "s-shell".into(),
            child_pid: Some(777),
            cwd: Some(PathBuf::from("/")),
            command: Some("/bin/zsh".into()),
            agent_profile: None,
            explicit_telemetry_active: false,
        }];
        let mut full_meta = |_pid: u32| -> ProcessRuntimeMeta {
            full_meta_calls += 1;
            ProcessRuntimeMeta::default()
        };
        let mut cwd_only = |pid: u32| -> Option<PathBuf> {
            cwd_only_calls += 1;
            (pid == 777).then(|| PathBuf::from("/tmp/owo-410-shell-repo"))
        };
        let mut canon = |p: &Path| p.to_path_buf();
        let mut probes = TelemetryProbes {
            full_meta: &mut full_meta,
            cwd_only: Some(&mut cwd_only),
            canonicalize: &mut canon,
        };
        let updates = probe_sessions_agent_telemetry_with_probes(
            &targets,
            &[],
            None,
            None,
            None,
            0,
            &mut probes,
        );
        assert_eq!(full_meta_calls, 0, "generic_shell must not run full 512-FD scan");
        assert_eq!(cwd_only_calls, 1, "generic_shell placeholder CWD must use 1-syscall probe");
        assert_eq!(updates.len(), 1);
        match &updates[0] {
            LiveDataUpdate::SessionAgentTelemetry {
                session_id,
                live_cwd,
                ..
            } => {
                assert_eq!(session_id, "s-shell");
                assert_eq!(live_cwd.as_deref(), Some(Path::new("/tmp/owo-410-shell-repo")));
            }
            other => assert_eq!(format!("{other:?}"), "SessionAgentTelemetry"),
        }
    }

    #[test]
    fn generic_shell_non_placeholder_home_cwd_still_probes_live_cwd_without_fd_scan() {
        let mut full_meta_calls = 0usize;
        let mut cwd_only_calls = 0usize;
        let targets = vec![SessionPollTarget {
            session_id: "s-home-shell".into(),
            child_pid: Some(888),
            cwd: Some(PathBuf::from("/tmp/fake-home-dir")),
            command: Some("/bin/zsh -l".into()),
            agent_profile: None,
            explicit_telemetry_active: false,
        }];
        let mut full_meta = |_pid: u32| -> ProcessRuntimeMeta {
            full_meta_calls += 1;
            ProcessRuntimeMeta::default()
        };
        let mut cwd_only = |pid: u32| -> Option<PathBuf> {
            cwd_only_calls += 1;
            (pid == 888).then(|| PathBuf::from("/tmp/owo-453-cd-repo"))
        };
        let mut canon = |p: &Path| p.to_path_buf();
        let mut probes = TelemetryProbes {
            full_meta: &mut full_meta,
            cwd_only: Some(&mut cwd_only),
            canonicalize: &mut canon,
        };
        let updates = probe_sessions_agent_telemetry_with_probes(
            &targets,
            &[],
            None,
            None,
            None,
            0,
            &mut probes,
        );
        assert_eq!(full_meta_calls, 0, "generic_shell must not run full 512-FD scan");
        assert_eq!(cwd_only_calls, 1, "non-placeholder $HOME shell must still probe live CWD");
        assert_eq!(updates.len(), 1);
        match &updates[0] {
            LiveDataUpdate::SessionAgentTelemetry {
                session_id,
                live_cwd,
                ..
            } => {
                assert_eq!(session_id, "s-home-shell");
                assert_eq!(live_cwd.as_deref(), Some(Path::new("/tmp/owo-453-cd-repo")));
            }
            other => assert_eq!(format!("{other:?}"), "SessionAgentTelemetry"),
        }
    }

    #[test]
    fn explicit_telemetry_skips_layer_b_ps_fd_and_jsonl_while_legacy_fallback_stays_intact(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "owo-480-layer-b-skip-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("repo");
        fs::create_dir_all(&repo)?;
        let canon = fs::canonicalize(&repo)?;
        let encoded: String = canon
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let proj = root.join(".claude").join("projects").join(encoded);
        fs::create_dir_all(&proj)?;
        fs::write(
            proj.join("legacy.jsonl"),
            "{\"type\":\"assistant\",\"isSidechain\":false,\"message\":{\"model\":\"claude-opus-4-6\",\"usage\":{\"input_tokens\":60000}}}\n",
        )?;

        let procs = parse_ps_table(
            "200 1 /bin/zsh\n\
             201 200 /usr/local/bin/claude\n\
             300 1 /bin/zsh\n\
             301 300 /usr/local/bin/claude\n",
        );
        let targets = vec![
            SessionPollTarget {
                session_id: "s-explicit".into(),
                child_pid: Some(200),
                // Placeholder CWD proves even cwd_only probe is skipped when explicit telemetry is active.
                cwd: Some(PathBuf::from("/")),
                command: Some("/bin/zsh".into()),
                agent_profile: Some("pi".into()),
                explicit_telemetry_active: true,
            },
            SessionPollTarget {
                session_id: "s-legacy".into(),
                child_pid: Some(300),
                cwd: Some(repo.clone()),
                command: Some("/bin/zsh".into()),
                agent_profile: None,
                explicit_telemetry_active: false,
            },
        ];

        let mut full_meta_pids = Vec::new();
        let mut cwd_only_pids = Vec::new();
        let mut full_meta = |pid: u32| -> ProcessRuntimeMeta {
            full_meta_pids.push(pid);
            ProcessRuntimeMeta {
                cwd: Some(repo.clone()),
                start_time: Some(UNIX_EPOCH),
                open_paths: Vec::new(),
            }
        };
        let mut cwd_only = |pid: u32| -> Option<PathBuf> {
            cwd_only_pids.push(pid);
            Some(repo.clone())
        };
        let mut canon = |p: &Path| p.to_path_buf();
        let mut probes = TelemetryProbes {
            full_meta: &mut full_meta,
            cwd_only: Some(&mut cwd_only),
            canonicalize: &mut canon,
        };

        let updates = probe_sessions_agent_telemetry_with_probes(
            &targets,
            &procs,
            Some(&root),
            None,
            None,
            1_800_000_000_000,
            &mut probes,
        );

        // Explicit session is completely skipped (zero PID/FD/JSONL probes, zero updates, and
        // does not cause false shared-CWD ambiguity for the legacy session in the same repo!).
        assert!(
            !full_meta_pids.contains(&200)
                && !full_meta_pids.contains(&201)
                && !cwd_only_pids.contains(&200)
                && !cwd_only_pids.contains(&201),
            "explicit telemetry session must not run FD/CWD probes: full={full_meta_pids:?}, cwd={cwd_only_pids:?}"
        );
        assert_eq!(updates.len(), 1);
        match &updates[0] {
            LiveDataUpdate::SessionAgentTelemetry {
                session_id,
                agent_profile,
                ctx_pct,
                ..
            } => {
                assert_eq!(session_id, "s-legacy");
                assert_eq!(agent_profile, "claude");
                assert_eq!(*ctx_pct, Some(30));
            }
            other => return Err(format!("unexpected update: {other:?}").into()),
        }

        // Direct entry point returns empty with zero `ps` spawns when all targets are explicit.
        let explicit_only =
            probe_sessions_agent_telemetry_with_port(&LiveMacOsHostProbe, &targets[..1]);
        assert!(explicit_only.is_empty());

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn scan_workspace_artifacts_supports_default_and_custom_dirs() -> Result<(), std::io::Error> {
        let root = std::env::temp_dir().join(format!(
            "owo-mux-427-artifacts-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("artifacts"))?;
        fs::create_dir_all(root.join("docs").join("out"))?;
        fs::write(root.join("artifacts").join("report.md"), "# Report")?;
        fs::write(root.join("artifacts").join(".hidden.md"), "hidden")?;
        fs::write(root.join("docs").join("out").join("diagram.png"), [0u8; 8])?;

        let default_entries = scan_workspace_artifacts_with_probe(
            &LiveMacOsHostProbe,
            &root,
            DEFAULT_ARTIFACTS_DIR,
            10,
            None,
        )
        .unwrap_or_default();
        assert_eq!(default_entries.len(), 1);
        assert_eq!(default_entries[0].title, "report.md");
        assert_eq!(default_entries[0].kind, "Markdown");

        let custom_entries =
            scan_workspace_artifacts_with_probe(&LiveMacOsHostProbe, &root, "docs/out", 10, None)
                .unwrap_or_default();
        assert_eq!(custom_entries.len(), 1);
        assert_eq!(custom_entries[0].title, "diagram.png");
        assert_eq!(custom_entries[0].kind, "PNG");

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn live_data_poller_gates_protected_folders_with_zero_probes_and_consolidates_owners() {
        let fake_home = Path::new("/").join("home").join("alice");
        let docs_repo = fake_home.join("Documents").join("workspace").join("repo");
        let probe = FakeHostProbe::new();
        probe.add_file(docs_repo.join("artifacts/plan.md"), "# Plan", 1_700_000_000);
        probe.add_file(
            docs_repo.join("docs/agents/issue-tracker.md"),
            "- [ ] #99 Protected ticket\n",
            1_700_000_000,
        );
        probe.set_path_error(&docs_repo, Some(std::io::ErrorKind::PermissionDenied));

        let clock = ManualClock::new(10_000);
        let mut gate = TccScopeGate::with_home(Some(fake_home));
        let mut schedule = LivePollSchedule::new(SYSTEM_METRICS_INTERVAL, true);

        let tick_once = |sched: &mut LivePollSchedule,
                         gate: &mut TccScopeGate,
                         force: bool,
                         auth_on: bool,
                         ptyd_on: bool| {
            let inputs = LivePollInputs {
                session_targets: &[],
                active_workspace: Some(("s1", docs_repo.as_path())),
                ticket_workspaces: &[],
                artifacts_dir: DEFAULT_ARTIFACTS_DIR,
                auth_owner_online: auth_on,
                ptyd_owner_online: ptyd_on,
            };
            sched.tick(&probe, clock.now_ms(), force, &inputs, gate)
        };

        let has_pause = |updates: &[LiveDataUpdate], expected: TccGateBlockReason| {
            updates.iter().any(|u| {
                matches!(
                    u,
                    LiveDataUpdate::TccScopePaused {
                        folder: TccProtectedFolder::Documents,
                        reason,
                        ..
                    } if *reason == expected
                )
            })
        };

        let u0 = tick_once(&mut schedule, &mut gate, false, false, false);
        assert!(has_pause(&u0, TccGateBlockReason::DrUnaudited));
        assert_eq!(probe.counts().read_dir, 0);
        assert_eq!(probe.counts().read_to_string, 0);

        gate.set_dr_state(TccDrState::Unstable);
        let u1 = tick_once(&mut schedule, &mut gate, true, false, false);
        assert!(has_pause(&u1, TccGateBlockReason::DrUnstable));
        assert_eq!(probe.counts().read_dir, 0);

        gate.set_dr_state(TccDrState::Stable);
        let u2 = tick_once(&mut schedule, &mut gate, true, false, false);
        assert!(has_pause(&u2, TccGateBlockReason::PermissionUnapproved));
        assert_eq!(probe.counts().read_dir, 0);

        assert!(gate.unlock_scope(TccProtectedFolder::Documents));
        let u3 = tick_once(&mut schedule, &mut gate, true, false, false);
        assert!(has_pause(&u3, TccGateBlockReason::EpermLatched));
        let canon_after_eperm = probe.counts().canonicalize;
        assert!(canon_after_eperm >= 1);
        // Subsequent ticks while EpermLatched must execute ZERO additional FS probes.
        clock.advance_ms(30_000);
        let _ = tick_once(&mut schedule, &mut gate, true, false, false);
        assert_eq!(probe.counts().canonicalize, canon_after_eperm);
        assert_eq!(probe.counts().read_dir, 0);
        assert_eq!(probe.counts().read_to_string, 0);

        // Clear fault and unlock: both artifacts and tickets scan cleanly.
        probe.set_path_error(&docs_repo, None);
        assert!(gate.unlock_scope(TccProtectedFolder::Documents));
        let u4 = tick_once(&mut schedule, &mut gate, true, false, false);
        assert!(u4.iter().any(|u| matches!(u, LiveDataUpdate::SessionArtifacts { files, .. } if files.len() == 1)));
        assert!(u4.iter().any(|u| matches!(u, LiveDataUpdate::SessionGithubIssues { refresh, .. } if refresh.tickets.len() == 1)));

        // Single-owner consolidation: auth_online skips tickets; ptyd_online skips artifacts.
        let rdir_before = probe.counts().read_dir;
        let rstr_before = probe.counts().read_to_string;
        let u5 = tick_once(&mut schedule, &mut gate, true, true, false);
        assert!(u5.iter().any(|u| matches!(u, LiveDataUpdate::SessionArtifacts { .. })));
        assert!(!u5.iter().any(|u| matches!(u, LiveDataUpdate::SessionGithubIssues { .. })));
        assert!(probe.counts().read_dir > rdir_before);
        assert_eq!(probe.counts().read_to_string, rstr_before);

        let rdir_mid = probe.counts().read_dir;
        let u6 = tick_once(&mut schedule, &mut gate, true, false, true);
        assert!(!u6.iter().any(|u| matches!(u, LiveDataUpdate::SessionArtifacts { .. })));
        assert!(u6.iter().any(|u| matches!(u, LiveDataUpdate::SessionGithubIssues { .. })));
        assert_eq!(probe.counts().read_dir, rdir_mid);
        assert!(probe.counts().read_to_string > rstr_before);

        let rdir_end = probe.counts().read_dir;
        let rstr_end = probe.counts().read_to_string;
        let u7 = tick_once(&mut schedule, &mut gate, true, true, true);
        assert!(!u7.iter().any(|u| matches!(u, LiveDataUpdate::SessionArtifacts { .. })));
        assert!(!u7.iter().any(|u| matches!(u, LiveDataUpdate::SessionGithubIssues { .. })));
        assert_eq!(probe.counts().read_dir, rdir_end);
        assert_eq!(probe.counts().read_to_string, rstr_end);
    }

    #[test]
    fn gated_mux_workspace_scanners_and_permission_sync_fail_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let root = std::env::temp_dir().join(format!(
            "owo-mux-tcc-scanners-470-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let _guard = TempDirGuard(root.clone());
        let fake_home = root.join("home");
        let docs_repo = fake_home.join("Documents").join("workspace").join("repo");
        let sym_into_docs = root.join("sym-docs");
        fs::create_dir_all(docs_repo.join("artifacts"))?;
        fs::create_dir_all(docs_repo.join("docs/agents"))?;
        fs::write(docs_repo.join("artifacts/plan.md"), "# Plan")?;
        fs::write(
            docs_repo.join("docs/agents/issue-tracker.md"),
            "- [ ] #99 Protected ticket\n",
        )?;
        std::os::unix::fs::symlink(&docs_repo, &sym_into_docs)?;

        let mut gate = TccScopeGate::with_home(Some(fake_home));
        assert_eq!(
            scan_workspace_artifacts_with_probe(
                &LiveMacOsHostProbe,
                &docs_repo,
                DEFAULT_ARTIFACTS_DIR,
                10,
                Some(&mut gate),
            ),
            Err((TccProtectedFolder::Documents, TccGateBlockReason::DrUnaudited))
        );
        assert_eq!(
            scan_workspace_artifacts_with_probe(
                &LiveMacOsHostProbe,
                &sym_into_docs,
                DEFAULT_ARTIFACTS_DIR,
                10,
                Some(&mut gate),
            ),
            Err((TccProtectedFolder::Documents, TccGateBlockReason::DrUnaudited))
        );
        assert_eq!(
            fetch_workspace_tickets_with_probe(&LiveMacOsHostProbe, &docs_repo, Some(&mut gate)),
            Err((TccProtectedFolder::Documents, TccGateBlockReason::DrUnaudited))
        );
        assert_eq!(
            fetch_workspace_tickets_with_probe(
                &LiveMacOsHostProbe,
                &sym_into_docs,
                Some(&mut gate),
            ),
            Err((TccProtectedFolder::Documents, TccGateBlockReason::DrUnaudited))
        );

        gate.set_dr_state(TccDrState::Unstable);
        assert_eq!(
            fetch_workspace_tickets_with_probe(&LiveMacOsHostProbe, &docs_repo, Some(&mut gate)),
            Err((TccProtectedFolder::Documents, TccGateBlockReason::DrUnstable))
        );

        let partial_rows = parse_auth_permissions_local(
            serde_json::json!({
                "items": [
                    { "bundle_id": "dev.owo.ptyd", "id": "code_signing", "status": "granted", "dr_stable": true }
                ]
            })
            .as_object()
            .ok_or("obj")?,
        );
        sync_tcc_gate_from_permissions(&mut gate, &partial_rows);
        assert_eq!(gate.dr_state(), TccDrState::Unaudited);
        assert!(!gate.dr_stable());

        let conflicted_rows = parse_auth_permissions_local(
            serde_json::json!({
                "items": [
                    { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "granted", "dr_stable": true },
                    { "bundle_id": "dev.owo.authd", "id": "documents_folder", "status": "denied", "dr_stable": true },
                    { "bundle_id": "dev.owo.mux", "id": "documents_folder", "status": "granted", "dr_stable": true }
                ]
            })
            .as_object()
            .ok_or("obj")?,
        );
        sync_tcc_gate_from_permissions(&mut gate, &conflicted_rows);
        assert!(gate.dr_stable());
        assert_eq!(
            fetch_workspace_tickets_with_probe(&LiveMacOsHostProbe, &docs_repo, Some(&mut gate)),
            Err((TccProtectedFolder::Documents, TccGateBlockReason::PermissionDenied))
        );

        let granted_rows = parse_auth_permissions_local(
            serde_json::json!({
                "items": [
                    { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "granted", "dr_stable": true },
                    { "bundle_id": "dev.owo.mux", "id": "documents_folder", "status": "granted", "dr_stable": true }
                ]
            })
            .as_object()
            .ok_or("obj")?,
        );
        sync_tcc_gate_from_permissions(&mut gate, &granted_rows);
        let arts = scan_workspace_artifacts_with_probe(
            &LiveMacOsHostProbe,
            &docs_repo,
            DEFAULT_ARTIFACTS_DIR,
            10,
            Some(&mut gate),
        )
        .map_err(|e| format!("unexpected pause: {e:?}"))?;
        assert_eq!(arts.len(), 1);
        let tkts =
            fetch_workspace_tickets_with_probe(&LiveMacOsHostProbe, &docs_repo, Some(&mut gate))
                .map_err(|e| format!("unexpected pause: {e:?}"))?;
        assert_eq!(tkts.tickets.len(), 1);
        assert!(
            format_tcc_paused_status(
                TccProtectedFolder::Documents,
                TccGateBlockReason::DrUnaudited
            )
            .contains("code signature not yet verified")
        );
        assert!(
            format_tcc_paused_status(TccProtectedFolder::Documents, TccGateBlockReason::DrUnstable)
                .contains("unstable code signature")
        );
        assert!(
            format_tcc_paused_status(
                TccProtectedFolder::Documents,
                TccGateBlockReason::EpermLatched
            )
            .contains("unlock Documents Access")
        );
        Ok(())
    }

    #[test]
    fn parse_local_ticket_tracker_and_tickets_dir() -> Result<(), std::io::Error> {
        let root = std::env::temp_dir().join(format!(
            "owo-mux-427-tickets-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let tracker_dir = root.join("docs").join("agents");
        fs::create_dir_all(&tracker_dir)?;
        fs::write(
            tracker_dir.join("issue-tracker.md"),
            "\
| ID | Title | Status | Labels |
| --- | --- | --- | --- |
| #10 | Add workspace artifacts | open | mux, ui |
| #11 | Blocked migration | open | blocked |
- [ ] #12 Wire local tickets
- [x] #13 Shipped item
",
        )?;

        let local = scan_local_tickets_with_probe(&LiveMacOsHostProbe, &root);
        assert!(local.is_some());
        let tickets = local.unwrap_or_default();
        assert_eq!(tickets.len(), 4);
        assert_eq!(tickets[0].id, "#10");
        assert_eq!(tickets[0].status, "open");
        assert_eq!(tickets[0].labels, vec!["mux", "ui"]);
        assert_eq!(tickets[1].id, "#11");
        assert_eq!(tickets[1].status, "blocked");
        assert_eq!(tickets[2].id, "#12");
        assert_eq!(tickets[2].status, "open");
        assert_eq!(tickets[3].id, "#13");
        assert_eq!(tickets[3].status, "closed");

        // Now test `tickets/*.md` fallback when `docs/agents/issue-tracker.md` is absent.
        fs::remove_dir_all(root.join("docs"))?;
        fs::create_dir_all(root.join("tickets"))?;
        fs::write(
            root.join("tickets").join("42.md"),
            "# Fix right panel\nstatus: in_progress\nlabels: [mux, p1]\nDetails here.\n",
        )?;
        let dir_tickets = scan_local_tickets_with_probe(&LiveMacOsHostProbe, &root).unwrap_or_default();
        assert_eq!(dir_tickets.len(), 1);
        assert_eq!(dir_tickets[0].id, "#42");
        assert_eq!(dir_tickets[0].title, "Fix right panel");
        assert_eq!(dir_tickets[0].status, "in_progress");
        assert_eq!(dir_tickets[0].labels, vec!["mux", "p1"]);

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn parse_github_remote_url_and_gh_issue_list_json() {
        assert_eq!(
            parse_github_remote_url("git@github.com:OwO-Workshop/owo-core-v2.git").as_deref(),
            Some("OwO-Workshop/owo-core-v2")
        );
        assert_eq!(
            parse_github_remote_url("https://github.com/OwO-Workshop/owo-core-v2.git").as_deref(),
            Some("OwO-Workshop/owo-core-v2")
        );
        assert_eq!(
            parse_github_remote_url("ssh://git@github.com/OwO-Workshop/owo-core-v2.git").as_deref(),
            Some("OwO-Workshop/owo-core-v2")
        );
        assert_eq!(
            parse_github_remote_url("https://gitlab.com/org/repo.git"),
            None
        );

        let sample_json = r#"[
            {
                "number": 427,
                "title": "populate workspace artifacts and tickets",
                "state": "OPEN",
                "labels": [{"name": "bug"}, {"name": "in-progress"}],
                "url": "https://github.com/OwO-Workshop/owo-core-v2/issues/427"
            }
        ]"#;
        let parsed = parse_gh_issues_json(sample_json, Some("OwO-Workshop/owo-core-v2"));
        assert!(parsed.is_ok());
        let tickets = parsed.unwrap_or_default();
        assert_eq!(tickets.len(), 1);
        assert_eq!(tickets[0].id, "#427");
        assert_eq!(tickets[0].status, "in_progress");
        assert_eq!(tickets[0].repo, "OwO-Workshop/owo-core-v2");
    }

    #[test]
    fn parse_permissions_reads_items_with_legacy_fallback_and_frame_product_key() {
        let items_payload: Map<String, Value> = match serde_json::json!({
            "schema_version": 1,
            "service_id": "frame",
            "gui_capable": true,
            "items": [
                {
                    "id": "accessibility",
                    "label": "Accessibility",
                    "required": true,
                    "status": "denied",
                    "requires_restart": false
                },
                {
                    "id": "screen_recording",
                    "label": "Screen Recording",
                    "required": true,
                    "status": "granted",
                    "requires_restart": true
                },
                {
                    "id": "optional_probe",
                    "label": "Optional Probe",
                    "required": false,
                    "status": "not_determined",
                    "requires_restart": false
                },
                {
                    "id": "ready_perm",
                    "label": "Ready",
                    "required": true,
                    "status": "granted",
                    "requires_restart": false
                }
            ]
        }) {
            Value::Object(m) => m,
            _ => Map::new(),
        };

        let rows = parse_permissions_state_entry("frame", &items_payload);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].service_id, "frame");
        assert_eq!(rows[0].id, "accessibility");
        assert!(rows[0].needs_action());
        assert_eq!(rows[1].id, "screen_recording");
        assert!(rows[1].requires_restart);
        assert!(rows[1].needs_action());
        assert_eq!(rows[2].id, "optional_probe");
        assert!(!rows[2].needs_action());
        assert_eq!(rows[3].id, "ready_perm");
        assert!(!rows[3].needs_action());

        // Legacy "permissions" key still parses when "items" is absent.
        let legacy_payload: Map<String, Value> = match serde_json::json!({
            "permissions": [
                {
                    "id": "input_monitoring",
                    "label": "Input Monitoring",
                    "required": true,
                    "status": "denied",
                    "requires_restart": false
                }
            ]
        }) {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        let legacy_rows = parse_permissions_state_entry("hw", &legacy_payload);
        assert_eq!(legacy_rows.len(), 1);
        assert_eq!(legacy_rows[0].id, "input_monitoring");
        assert!(legacy_rows[0].needs_action());

        // "frame" maps to its own independent commit key, never "core".
        assert_eq!(product_key_for_service("frame"), "frame");
    }

    #[test]
    fn map_auth_list_uses_canonical_auth_switch_tier_and_aligns_kimi_grok_tier3() {
        let payload: Map<String, Value> = match serde_json::json!({
            "enabled_providers": ["gh", "claude", "gemini", "codex", "kimi", "grok"],
            "profiles": [
                { "provider": "gh", "profile": "work", "status": "fresh", "tier": "tier1_instant", "is_active": true },
                { "provider": "claude", "profile": "team", "status": "fresh", "tier": "tier2_handoff", "is_active": true },
                { "provider": "gemini", "profile": "legacy", "status": "fresh", "tier": "tier2_resume", "is_active": true },
                { "provider": "codex", "profile": "main", "status": "fresh", "tier": "tier3_handoff", "is_active": true },
                { "provider": "kimi", "profile": "default", "status": "fresh", "is_active": true },
                { "provider": "grok", "profile": "default", "status": "fresh", "tier": "tier3_handoff", "is_active": true }
            ]
        }) {
            Value::Object(m) => m,
            _ => Map::new(),
        };

        let mapped = map_auth_list_to_providers(&payload, 1_700_000_000_000);
        let tier_of = |id: &str| mapped.iter().find(|p| p.id == id).map(|p| p.tier);
        assert_eq!(tier_of("gh"), Some(1));
        assert_eq!(tier_of("claude"), Some(2));
        assert_eq!(tier_of("gemini"), Some(2));
        assert_eq!(tier_of("codex"), Some(3));
        assert_eq!(tier_of("kimi"), Some(3));
        assert_eq!(tier_of("grok"), Some(3));
    }

    #[test]
    fn pe_cluster_cpu_activity_monitor_ram_zero_ps_and_full_fleet_sampling(
    ) -> Result<(), Box<dyn std::error::Error>> {
        // 1. 4 pegged E-cores + 8 idle P-cores -> overall 33%, P:0% E:100%.
        let prev = [[50u32, 0, 50, 0]; 12];
        let mut curr = prev;
        for c in &mut curr[0..4] {
            c[0] += 100;
        }
        for c in &mut curr[4..12] {
            c[2] += 100;
        }
        let sample = compute_cpu_sample_with_topology(&curr, Some(&prev), 8, 4)
            .ok_or("expected cluster CpuSample")?;
        assert_eq!(sample.overall_pct, 33);
        assert_eq!(sample.p_core_count, 8);
        assert_eq!(sample.e_core_count, 4);
        assert_eq!(sample.p_core_pct, Some(0));
        assert_eq!(sample.e_core_pct, Some(100));
        assert_eq!(
            compute_cluster_pcts_from_per_core(&sample.per_core, 8, 4),
            Some((0, 100))
        );
        // Homogeneous single-perf-level VM (`p_cores=4, e_cores=0` or `0, 0`): falls back to
        // aggregate CPU% with `None` cluster splits and `(0, 0)` counts.
        let vm_sample = compute_cpu_sample_with_topology(&curr[..4], Some(&prev[..4]), 4, 0)
            .ok_or("expected homogeneous VM CpuSample")?;
        assert_eq!(vm_sample.overall_pct, 100);
        assert_eq!(vm_sample.p_core_count, 0);
        assert_eq!(vm_sample.e_core_count, 0);
        assert_eq!(vm_sample.p_core_pct, None);
        assert_eq!(vm_sample.e_core_pct, None);

        // 2. Activity Monitor RAM formula: app = (internal - purgeable) * page,
        //    used = app + wired + compressed.
        let page = 16_384u64;
        let total = 16 * 1024 * 1024 * 1024u64; // 16 GiB
        let gi_pages = (1024 * 1024 * 1024 / page) as u32;
        let mem = compute_activity_monitor_memory(
            total,
            5 * gi_pages, // internal = 5 GiB
            gi_pages,     // purgeable = 1 GiB => app = 4 GiB
            2 * gi_pages, // wired = 2 GiB
            2 * gi_pages, // compressed = 2 GiB => used = 8 GiB = 50%
            page,
        )
        .ok_or("expected MemorySample")?;
        assert_eq!(mem.used_pct, 50);
        assert!((mem.active_gb - 4.0).abs() < 0.05);
        assert!((mem.wired_gb - 2.0).abs() < 0.05);
        assert!((mem.cached_gb - 2.0).abs() < 0.05);
        assert!((mem.total_gb - 16.0).abs() < 0.05);

        // 3. `KERN_PROCARGS2` parser + live `proc_listallpids`/`PROC_PIDTBSDINFO` + zero `ps` forks.
        let mut raw = Vec::new();
        raw.extend_from_slice(&3i32.to_ne_bytes());
        raw.extend_from_slice(b"/usr/local/bin/claude\0\0\0claude\0--resume\0abc-123\0ENV=1\0");
        let (prog, args) = parse_kern_procargs2(&raw).ok_or("expected parsed procargs2")?;
        assert_eq!(prog, "claude");
        assert_eq!(args, vec!["--resume".to_owned(), "abc-123".to_owned()]);
        assert!(parse_kern_procargs2(&[]).is_none());
        assert!(parse_kern_procargs2(&0i32.to_ne_bytes()).is_none());
        // Edge cases: zeroed exec_path (`buf[4] == 0`), negative argc, huge argc.
        let mut zero_exec = Vec::new();
        zero_exec.extend_from_slice(&1i32.to_ne_bytes());
        zero_exec.extend_from_slice(b"\0\0claude\0");
        assert!(parse_kern_procargs2(&zero_exec).is_none());
        let mut neg_argc = Vec::new();
        neg_argc.extend_from_slice(&(-1i32).to_ne_bytes());
        neg_argc.extend_from_slice(b"/bin/sh\0sh\0");
        assert!(parse_kern_procargs2(&neg_argc).is_none());
        let mut huge_argc = Vec::new();
        huge_argc.extend_from_slice(&100_000i32.to_ne_bytes());
        huge_argc.extend_from_slice(b"/bin/sh\0sh\0-c\0");
        let (huge_prog, huge_args) =
            parse_kern_procargs2(&huge_argc).ok_or("expected clamped huge argc")?;
        assert_eq!(huge_prog, "sh");
        assert_eq!(huge_args, vec!["-c".to_owned()]);

        #[cfg(target_os = "macos")]
        {
            struct ChildGuard(std::process::Child);
            impl Drop for ChildGuard {
                fn drop(&mut self) {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
            let self_pid = std::process::id();
            let child = ChildGuard(std::process::Command::new("/bin/sleep").arg("5").spawn()?);
            let child_pid = child.0.id();
            let procs = LiveMacOsHostProbe.sample_descendant_proc_table(&[self_pid]);
            assert!(
                procs.iter().any(|p| p.pid == self_pid),
                "proc_listallpids + PROC_PIDTBSDINFO must discover self pid without forking ps"
            );
            assert!(
                procs.iter().any(|p| p.pid == child_pid && p.ppid == self_pid),
                "proc_listallpids must discover live child pid {child_pid} of {self_pid}"
            );
            // Also verify older same-user ancestor PID (`getppid()`) is not truncated by PID-count math.
            // SAFETY: `getppid` is a read-only POSIX syscall with no preconditions.
            let parent_pid = u32::try_from(unsafe { libc::getppid() }).unwrap_or(0);
            if parent_pid > 1 {
                let ancestor_procs = LiveMacOsHostProbe.sample_descendant_proc_table(&[parent_pid]);
                assert!(
                    ancestor_procs.iter().any(|p| p.pid == parent_pid)
                        && ancestor_procs.iter().any(|p| p.pid == self_pid)
                        && ancestor_procs.iter().any(|p| p.pid == child_pid),
                    "proc_listallpids must preserve older same-user ancestor pid {parent_pid} and descendants"
                );
            }
        }

        let live_src = include_str!("live_data.rs");
        let prod_src = live_src
            .split_once("\n#[cfg(test)]\nmod daemon_health_tests")
            .map_or(live_src, |(head, _)| head);
        let forbidden_ps = concat!("run_readonly_cli(\"p", "s\"");
        let forbidden_cmd = concat!("Command::", "new(");
        let forbidden_instant = concat!("Instant::", "now(");
        let forbidden_fs = concat!("std::", "fs::");
        let forbidden_libc = concat!("libc", "::");
        assert!(!prod_src.contains(forbidden_ps), "live_data.rs must not fork ps");
        assert!(!prod_src.contains(forbidden_cmd), "live_data.rs must isolate subprocesses behind HostProbePort");
        assert!(!prod_src.contains(forbidden_instant), "live_data.rs must route time through Clock, never Instant::now()");
        assert!(!prod_src.contains(forbidden_fs), "live_data.rs must isolate filesystem probes behind HostProbePort");
        assert!(!prod_src.contains(forbidden_libc), "live_data.rs must isolate libc FFI behind HostProbePort");
        assert!(!prod_src.contains("unsafe "), "live_data.rs production code must contain zero unsafe blocks");

        // 4. Fleet health includes `owo-mux` self (live PID sampled) and `owo-printd` (`print` & `printd`),
        //    and `reconcile_daemon_versions` normalizes `"printd"` without duplicating `"print"`.
        let my_pid = std::process::id();
        let health = serde_json::json!({
            "hub_pid": my_pid,
            "services": [
                { "service_id": "printd", "online": true, "owner": { "pid": my_pid, "pidversion": 1 } }
            ]
        });
        let health_map = health.as_object().ok_or("health object")?;
        let mut sampler = DaemonProcessSampler::default();
        let (mut rows, _) = map_service_health_to_daemons_with_sampler(
            health_map,
            true,
            Some((&mut sampler, &LiveMacOsHostProbe, 10_000)),
        );
        let mut components = BTreeMap::new();
        components.insert(
            "printd".to_owned(),
            ComponentHealthMeta {
                service_id: "printd".to_owned(),
                display_name: "OwO Print".to_owned(),
                version: Some("2.1.0".to_owned()),
                state: Some("running".to_owned()),
            },
        );
        reconcile_daemon_versions(&mut rows, &components, &BTreeMap::new());
        assert_eq!(
            rows.iter().filter(|r| r.service_id == "print").count(),
            1,
            "reconcile_daemon_versions must not duplicate print/printd rows"
        );
        let mux_row = rows
            .iter()
            .find(|r| r.service_id == "mux" && r.name == "owo-mux")
            .ok_or("missing owo-mux self row")?;
        assert!(mux_row.online, "owo-mux self must be online");
        let print_row = rows
            .iter()
            .find(|r| r.service_id == "print" && r.name == "owo-printd")
            .ok_or("missing owo-printd row")?;
        assert!(print_row.online, "printd alias must normalize to owo-printd");
        assert_eq!(print_row.version.as_deref(), Some("2.1.0"));
        #[cfg(target_os = "macos")]
        {
            assert!(mux_row.mem_mb > 0, "owo-mux self must sample live memory footprint");
            assert!(print_row.mem_mb > 0, "owo-printd must sample live memory footprint");
        }
        assert_eq!(product_key_for_service("print"), "print");
        assert_eq!(product_key_for_service("printd"), "print");
        Ok(())
    }

    #[test]
    fn parse_gh_issues_json_preserves_local_ticket_id_and_repo_and_detects_ticket_sources(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let raw = serde_json::json!([
            {
                "number": 1,
                "id": "T-17",
                "title": "Local markdown ticket",
                "state": "in_progress",
                "labels": [{"name": "local"}],
                "body": "Body preview",
                "repo": "my-local-repo",
                "url": null
            },
            {
                "number": 572,
                "title": "GitHub ticket",
                "state": "OPEN",
                "labels": [{"name": "bug"}],
                "body": "GH body",
                "url": "https://github.com/OwO-Workshop/owo-core/issues/572"
            }
        ])
        .to_string();
        let tickets = parse_gh_issues_json(&raw, None)?;
        assert_eq!(tickets.len(), 2);
        assert_eq!(tickets[0].id, "T-17");
        assert_eq!(tickets[0].repo, "my-local-repo");
        assert_eq!(tickets[0].status, "in_progress");
        assert_eq!(tickets[0].url, None);
        assert_eq!(tickets[1].id, "#572");
        assert_eq!(tickets[1].repo, "OwO-Workshop/owo-core");

        let base = std::env::temp_dir().join(format!(
            "owo-mux-ticket-source-572-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let plain = base.join("plain");
        let with_tracker = base.join("with-tracker");
        let with_tickets_dir = base.join("with-tickets-dir");
        fs::create_dir_all(&plain)?;
        fs::create_dir_all(with_tracker.join("docs").join("agents"))?;
        fs::write(
            with_tracker
                .join("docs")
                .join("agents")
                .join("issue-tracker.md"),
            "- [ ] #1 Item\n",
        )?;
        fs::create_dir_all(with_tickets_dir.join("tickets"))?;
        fs::write(with_tickets_dir.join("tickets").join("001.md"), "# Item\n")?;

        assert!(!workspace_has_ticket_source_with_probe(&LiveMacOsHostProbe, &plain));
        assert!(workspace_has_ticket_source_with_probe(&LiveMacOsHostProbe, &with_tracker));
        assert!(workspace_has_ticket_source_with_probe(&LiveMacOsHostProbe, &with_tickets_dir));
        assert!(
            format_tcc_paused_status(
                TccProtectedFolder::Documents,
                TccGateBlockReason::PermissionUnapproved
            )
            .contains("⌘R")
        );

        let _ = fs::remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn ticket_596_live_data_poller_pause_gate_emits_zero_polls_and_resumes_immediately(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let probe = FakeHostProbe::new();
        probe.set_cpu_topology(1, 1);
        probe.set_cpu_ticks(Some(vec![[25, 0, 75, 0], [25, 0, 75, 0]]));
        let wake_calls = Arc::new(AtomicUsize::new(0));
        let wake_counter = Arc::clone(&wake_calls);
        let clock = Arc::new(UptimeClock::new());
        // Use a 50ms test interval so pausing for 260ms spans >5 poll periods while staying fast.
        let poller = LiveDataPoller::spawn_with_probe_and_clock(
            Arc::new(probe.clone()),
            Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
            TccScopeGate::new(),
            false,
            Duration::from_millis(50),
        );
        poller.set_wake_callback(Some(Arc::new(move || {
            wake_counter.fetch_add(1, Ordering::SeqCst);
        })));

        // Wait for initial sample to land.
        let deadline_ms = clock.now_ms().saturating_add(2_000);
        while probe.counts().cpu_ticks == 0 && clock.now_ms() < deadline_ms {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(probe.counts().cpu_ticks >= 1);
        let _ = poller.drain_updates();

        // Pause poller (`window occluded / minimized`): must park across >5 poll intervals with zero wakeups.
        poller.set_paused(true);
        assert!(poller.is_paused());
        thread::sleep(Duration::from_millis(30));
        let count_while_paused = probe.counts().cpu_ticks;
        let wakes_while_paused = wake_calls.load(Ordering::SeqCst);
        // Triggering refresh while paused must NOT wake sampling until resumed.
        poller.trigger_refresh();
        thread::sleep(Duration::from_millis(260));
        assert_eq!(
            probe.counts().cpu_ticks,
            count_while_paused,
            "paused LiveDataPoller must execute zero sample_metrics polls across >5 intervals while occluded"
        );
        assert_eq!(
            wake_calls.load(Ordering::SeqCst),
            wakes_while_paused,
            "paused LiveDataPoller must trigger zero host wakes while occluded"
        );
        assert!(poller.drain_updates().is_empty());

        // Resume poller (`window revealed`): must immediately wake, sample fresh metrics, and notify host wake.
        poller.set_paused(false);
        assert!(!poller.is_paused());
        let resume_deadline_ms = clock.now_ms().saturating_add(2_000);
        while (probe.counts().cpu_ticks == count_while_paused
            || wake_calls.load(Ordering::SeqCst) == wakes_while_paused)
            && clock.now_ms() < resume_deadline_ms
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            probe.counts().cpu_ticks > count_while_paused,
            "resuming LiveDataPoller must immediately sample fresh host metrics"
        );
        assert!(
            wake_calls.load(Ordering::SeqCst) > wakes_while_paused,
            "fresh live metrics must invoke host wake callback so parked Biome #1 repaints"
        );
        Ok(())
    }

    #[test]
    fn mac_permissions_parser_url_boundary_and_dr_verification() -> Result<(), Box<dyn std::error::Error>> {
        // 1. Validate strict System Settings deep-link boundary (positive + negative cases).
        assert!(validate_system_settings_url(
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
        )
        .is_ok());
        assert!(validate_system_settings_url("https://evil.example/phish").is_err());
        assert!(validate_system_settings_url("file:///etc/passwd").is_err());
        assert!(validate_system_settings_url("x-apple.systempreferences:").is_err());
        assert!(validate_system_settings_url("x-apple.systempreferences://evil.com").is_err());
        assert!(
            validate_system_settings_url("x-apple.systempreferences:com.apple.foo/../bar").is_err()
        );
        assert!(validate_system_settings_url("x-apple.systempreferences:org.other.pane").is_err());
        assert!(validate_system_settings_url(
            "x-apple.systempreferences:com.apple.preference.security?Privacy\n"
        )
        .is_err());

        // 2. Fail-closed DR audit verification.
        assert!(verify_unlock_dr_audit(
            serde_json::json!({ "bundles": [], "items": [] })
                .as_object()
                .ok_or("obj")?,
            "dev.owo.mux"
        )
        .is_err());
        assert!(verify_unlock_dr_audit(
            serde_json::json!({ "bundles": [{ "bundle_id": "dev.owo.mux" }], "items": [] })
                .as_object()
                .ok_or("obj")?,
            "dev.owo.mux"
        )
        .is_err());
        assert!(verify_unlock_dr_audit(
            serde_json::json!({
                "bundles": [{ "bundle_id": "dev.owo.speak", "dr_stable": true }],
                "items": []
            })
            .as_object()
            .ok_or("obj")?,
            "dev.owo.mux"
        )
        .is_err());
        assert!(verify_unlock_dr_audit(
            serde_json::json!({
                "bundles": [{ "bundle_id": "dev.owo.mux", "dr_stable": true }],
                "items": []
            })
            .as_object()
            .ok_or("obj")?,
            "dev.owo.mux"
        )
        .is_ok());

        // 3. Non-prompting Mux TCC preflight & revocation reconciliation.
        assert!(classify_mux_tcc_preflight(1, false, false).is_empty());
        assert!(classify_mux_tcc_preflight(2, false, false).is_empty());
        let observed = classify_mux_tcc_preflight(0, true, false);
        assert_eq!(observed.len(), 2);
        assert_eq!(observed[0].permission, "input_monitoring");
        assert_eq!(observed[0].status, "granted");
        assert_eq!(observed[1].permission, "accessibility");
        assert_eq!(observed[1].status, "granted");
        let prev_auth = parse_auth_permissions_local(
            serde_json::json!({
                "items": [
                    { "bundle_id": "dev.owo.mux", "id": "accessibility", "status": "granted", "dr_stable": true }
                ]
            })
            .as_object()
            .ok_or("prev auth obj")?,
        );
        let revocations = reconcile_mux_tcc_revocations(Vec::new(), &prev_auth);
        assert_eq!(revocations.len(), 1);
        assert_eq!(revocations[0].permission, "accessibility");
        assert_eq!(revocations[0].status, "not_determined");

        // 4. Unify auth:permissions.local with <svc>:permissions and bundle aliases.
        let hw_payload = serde_json::json!({
            "schema_version": 1,
            "items": [{
                "id": "input_monitoring",
                "label": "Input Monitoring",
                "required": true,
                "status": "granted",
                "requires_restart": true
            }]
        });
        let speak_payload = serde_json::json!({
            "schema_version": 1,
            "items": [{
                "id": "microphone",
                "label": "Microphone",
                "required": true,
                "status": "granted",
                "requires_restart": false
            }]
        });
        let auth_payload = serde_json::json!({
            "schema_version": 1,
            "host_id": "local",
            "items": [
                { "bundle_id": "dev.owo.hardware", "id": "input_monitoring", "status": "denied", "dr_stable": true },
                { "bundle_id": "dev.owo-workshop.owo-speak", "id": "microphone", "status": "granted", "dr_stable": true },
                { "bundle_id": "dev.owo.authd", "id": "local_network", "status": "granted", "dr_stable": false },
                { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "denied", "dr_stable": false, "dr_fingerprint": "cdhash:deadbeef" },
                { "bundle_id": "dev.owo.ptyd", "id": "code_signing", "status": "denied", "dr_stable": false, "dr_fingerprint": "cdhash:feedface", "target_kind": "daemon" },
                { "bundle_id": "dev.owo.mux", "id": "documents_folder", "status": "paused", "latched": true, "dr_stable": true }
            ]
        });
        let mut svc_rows = parse_permissions_state_entry("hw", hw_payload.as_object().ok_or("hw")?);
        svc_rows.extend(parse_permissions_state_entry(
            "speak",
            speak_payload.as_object().ok_or("speak")?,
        ));
        let auth_rows =
            parse_auth_permissions_local(auth_payload.as_object().ok_or("auth")?);
        let merged = merge_permission_health_rows(&auth_rows, &svc_rows);
        assert_eq!(merged.len(), 6);
        let hw_merged = merged
            .iter()
            .find(|r| r.id == "input_monitoring")
            .ok_or("missing merged hw row")?;
        assert!(hw_merged.from_service_permissions);
        assert!(hw_merged.from_auth_registry);
        assert_eq!(hw_merged.status, "granted");
        assert!(hw_merged.requires_restart);
        let unaudited_authd = merged
            .iter()
            .find(|r| r.bundle_id == "dev.owo.authd" && r.id == "local_network")
            .ok_or("missing unaudited authd row")?;
        assert!(!unaudited_authd.has_unstable_dr());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn real_macos_samplers_return_sane_non_zero_metrics() {
        let mut prev = None;
        let cpu1 = sample_cpu_cores_with_probe(&LiveMacOsHostProbe, &mut prev);
        assert!(cpu1.is_some(), "sample_cpu_cores must succeed on macOS");
        if let Some(c) = cpu1 {
            assert!(!c.per_core.is_empty(), "must detect >= 1 CPU core");
            assert!(c.overall_pct <= 100);
            assert!(c.per_core.iter().all(|&p| p <= 100));
        }
        let cpu2 = sample_cpu_cores_with_probe(&LiveMacOsHostProbe, &mut prev);
        assert!(cpu2.is_some(), "second delta sample_cpu_cores must succeed");

        let mem = LiveMacOsHostProbe.sample_memory();
        assert!(mem.is_some(), "sample_memory must succeed on macOS");
        if let Some(m) = mem {
            assert!(m.total_gb >= 1.0, "total RAM must be >= 1 GiB");
            assert!(m.active_gb > 0.0, "active RAM must be > 0 GiB");
            assert!(m.wired_gb > 0.0, "wired RAM must be > 0 GiB");
            assert!(m.used_pct <= 100);
        }

        let vols = sample_volumes_with_probe(&LiveMacOsHostProbe);
        assert!(vols.is_some(), "sample_volumes must succeed on macOS");
        if let Some(v) = vols {
            assert!(v.sys_ssd_total_gb > 1.0, "system SSD total must be > 1 GB");
            assert!(v.ssd_used_pct <= 100);
        }

        assert!(!local_hostname().is_empty());
    }

    #[test]
    fn compute_cpu_sample_handles_deltas_and_empty_safely() {
        assert!(compute_cpu_sample(&[], None).is_none());
        let t0 = vec![[100u32, 50, 850, 0], [200, 100, 700, 0]];
        let s0 = compute_cpu_sample(&t0, None);
        assert!(matches!(s0, Some(ref c) if c.per_core == vec![15, 30] && c.overall_pct == 22));

        let t1 = vec![[150u32, 100, 950, 0], [300, 100, 800, 0]];
        let s1 = compute_cpu_sample(&t1, Some(&t0));
        assert!(matches!(s1, Some(ref c) if c.per_core == vec![50, 50] && c.overall_pct == 50));
    }

    #[test]
    fn gh_issues_json_and_label_classification_unit_tests() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(GITHUB_ISSUES_INTERVAL, Duration::from_secs(10));
        assert_eq!(
            classify_ticket_status("OPEN", &["runbook:06-test".into()]),
            TicketStatus::InProgress
        );
        assert_eq!(
            classify_ticket_status("OPEN", &["runbook:08-sign-off".into()]),
            TicketStatus::InProgress
        );
        assert_eq!(classify_ticket_status("OPEN", &["WIP".into()]), TicketStatus::InProgress);
        assert_eq!(classify_ticket_status("OPEN", &["working".into()]), TicketStatus::InProgress);
        assert_eq!(
            classify_ticket_status("OPEN", &["in-progress".into()]),
            TicketStatus::InProgress
        );
        assert_eq!(
            classify_ticket_status("OPEN", &["in_progress".into()]),
            TicketStatus::InProgress
        );
        assert_eq!(classify_ticket_status("OPEN", &["blocked".into()]), TicketStatus::Blocked);
        assert_eq!(
            classify_ticket_status("OPEN", &["runbook:06-test".into(), "needs-human".into()]),
            TicketStatus::Blocked
        );
        assert_eq!(
            classify_ticket_status("CLOSED", &["runbook:08-sign-off".into()]),
            TicketStatus::Done
        );
        assert_eq!(classify_ticket_status("OPEN", &["bug".into()]), TicketStatus::Open);

        let raw = r#"[
          {
            "number": 95,
            "title": "Remove placeholder demo data",
            "state": "OPEN",
            "labels": [{"name": "dogfood"}, {"name": "runbook:03-implement"}],
            "body": "Wire real workspace data across live mode.",
            "url": "https://github.com/OwO-Workshop/owo-core-v2/issues/95"
          },
          {
            "number": 96,
            "title": "Crisp retina text",
            "state": "OPEN",
            "labels": [],
            "body": "",
            "url": "https://github.com/OwO-Workshop/owo-core-v2/issues/96"
          },
          {
            "number": 123,
            "title": "Blocked ticket",
            "state": "OPEN",
            "labels": [{"name": "runbook:08-sign-off"}, {"name": "needs-human"}],
            "body": "Needs human approval.",
            "url": "https://github.com/OwO-Workshop/owo-core-v2/issues/123"
          }
        ]"#;
        let tickets = parse_gh_issues_json(raw, None)?;
        assert_eq!(tickets.len(), 3);
        assert_eq!(tickets[0].id, "#95");
        assert_eq!(tickets[0].repo, "OwO-Workshop/owo-core-v2");
        assert_eq!(tickets[0].status, "in_progress");
        assert_eq!(tickets[0].labels, vec!["dogfood", "runbook:03-implement"]);
        assert_eq!(
            tickets[0].url.as_deref(),
            Some("https://github.com/OwO-Workshop/owo-core-v2/issues/95")
        );
        assert_eq!(tickets[1].status, "open");
        assert_eq!(tickets[1].body, "No description provided.");
        assert_eq!(tickets[2].status, "blocked");
        assert!(parse_gh_issues_json("not json", None).is_err());
        assert!(parse_gh_issues_json("{}", None).is_err());
        assert!(parse_gh_issues_json("[]", None)?.is_empty());
        Ok(())
    }

    #[test]
    fn artifact_helpers_and_workspace_root_resolution_via_fake_probe(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let probe = FakeHostProbe::new();
        probe.set_env("OWO_HOME", "/fake/owo");
        assert_eq!(
            resolve_artifacts_dir_with_probe(&probe, None),
            Some(PathBuf::from("/fake/owo/artifacts"))
        );
        assert_eq!(
            resolve_artifacts_dir_with_probe(&probe, Some(Path::new("/override/owo"))),
            Some(PathBuf::from("/override/owo/artifacts"))
        );

        let ws_alpha = PathBuf::from("/fake/ws_alpha");
        let ws_alpha_sub = ws_alpha.join("crates/core");
        let ws_beta = PathBuf::from("/fake/ws_beta");
        let ws_beta_sub = ws_beta.join("src");
        let non_git = PathBuf::from("/fake/scratch-no-git");
        probe.add_dir(ws_alpha.join(".git"));
        probe.add_dir(&ws_alpha_sub);
        probe.add_file(
            ws_beta.join(".git"),
            "gitdir: /tmp/fake-worktree\n",
            1,
        );
        probe.add_dir(&ws_beta_sub);
        probe.add_dir(&non_git);
        assert_eq!(
            resolve_git_repo_root_with_probe(&probe, &ws_alpha_sub),
            Some(ws_alpha.clone())
        );
        assert_eq!(
            resolve_git_repo_root_with_probe(&probe, &ws_beta_sub),
            Some(ws_beta.clone())
        );
        assert!(resolve_git_repo_root_with_probe(&probe, &non_git).is_none());
        assert_eq!(resolve_workspace_root_with_probe(&probe, &non_git), non_git);

        let valid_ref = owo_ctl::ArtifactRef {
            artifact_id: "art_live_shot_01".into(),
            path: "/fake/owo/global/captures/shot.png".into(),
            mime_type: "image/png".into(),
            byte_len: 1024,
            sha256: "a".repeat(64),
            expires_at_unix_ms: None,
            host_id: None,
            kind: Some(owo_ctl::ArtifactKind::Screenshot),
            extra: serde_json::Map::new(),
        };
        let ref_entry =
            artifact_entry_from_ref(&valid_ref, Some(1_000), 121_000).ok_or("valid ArtifactRef")?;
        assert_eq!(ref_entry.title, "shot.png");
        assert_eq!(ref_entry.kind, "PNG");
        assert_eq!(ref_entry.updated_label, "2m");

        let bad_ref = serde_json::json!({
            "artifact": {
                "artifact_id": "art_bad",
                "path": "/tmp/../etc/passwd",
                "mime_type": "text/plain",
                "byte_len": 10,
                "sha256": "b".repeat(64)
            }
        });
        assert!(extract_artifact_refs(bad_ref.as_object().ok_or("bad")?).is_empty());

        let base_entry = ArtifactEntry {
            title: "design-notes.md".into(),
            path: Some(PathBuf::from("/fake/owo/artifacts/design-notes.md")),
            kind: "Markdown".into(),
            updated_label: "1m".into(),
            preview: String::new(),
            remote_ref: None,
        };
        let merged = merge_artifacts(&[base_entry], std::slice::from_ref(&ref_entry), 25);
        assert_eq!(merged[0].title, "shot.png");
        assert_eq!(merged[1].title, "design-notes.md");
        Ok(())
    }

    #[test]
    fn service_health_auth_merge_and_speak_dictations_unit_tests(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let now_ms = 1_776_000_000_000u64;
        let health_val = serde_json::json!({
            "services": [
                { "service_id": "ptyd", "online": true },
                { "service_id": "auth", "online": true },
                { "service_id": "speak", "online": false }
            ]
        });
        let (daemons, speak_on) =
            map_service_health_to_daemons(health_val.as_object().ok_or("health")?, true);
        assert!(!speak_on);
        assert!(daemons.iter().any(|d| d.name == "owod" && d.online));
        assert!(daemons.iter().any(|d| d.name == "owo-ptyd" && d.online));
        assert!(daemons.iter().any(|d| d.name == "owo-authd" && d.online));
        assert!(daemons.iter().any(|d| d.name == "owo-speak" && !d.online));
        assert!(daemons.iter().any(|d| d.name == "owo-macros" && !d.online));

        let empty_auth = serde_json::json!({ "enabled_providers": ["gh"], "profiles": [] });
        assert!(
            map_auth_list_to_providers(empty_auth.as_object().ok_or("empty")?, 10_000).is_empty()
        );
        let authd_json = serde_json::json!({
            "enabled_providers": ["gh", "agy", "gemini", "claude"],
            "profiles": [
                { "provider": "gh", "profile": "work-org", "status": "fresh", "tier": "tier1_instant", "is_active": true, "expires_at_unix_ms": now_ms + 3_600_000 },
                { "provider": "agy", "profile": "team-agy", "status": "expiring", "tier": "tier2_handoff", "is_active": true, "expires_at_unix_ms": now_ms + 600_000 },
                { "provider": "claude", "profile": "personal", "status": "fresh", "tier": "tier2_handoff", "is_active": true, "expires_at_unix_ms": now_ms + 7_200_000 }
            ]
        });
        let authd = map_auth_list_to_providers(authd_json.as_object().ok_or("authd")?, now_ms);
        assert_eq!(authd.len(), 3);
        assert_eq!(format_ttl_remaining(None, now_ms), "—");
        assert_eq!(format_ttl_remaining(Some(now_ms - 1), now_ms), "expired");
        let cli = vec![
            AuthProviderSummary {
                id: "gemini".into(),
                label: "Gemini".into(),
                description: String::new(),
                tier: 2,
                profile: "dev@example.com".into(),
                profiles: vec!["dev@example.com".into()],
                status: AuthProviderStatus::Fresh,
                ttl_label: "cli".into(),
                enabled: true,
            },
            AuthProviderSummary {
                id: "github".into(),
                label: "GitHub".into(),
                description: String::new(),
                tier: 1,
                profile: "octocat".into(),
                profiles: vec!["octocat".into()],
                status: AuthProviderStatus::Fresh,
                ttl_label: "cli".into(),
                enabled: true,
            },
            AuthProviderSummary {
                id: "tailscale".into(),
                label: "Tailscale".into(),
                description: String::new(),
                tier: 1,
                profile: "mbp".into(),
                profiles: vec!["mbp".into()],
                status: AuthProviderStatus::Fresh,
                ttl_label: "cli".into(),
                enabled: true,
            },
        ];
        assert_eq!(merge_auth_providers(&cli, &[]).len(), 3);
        let merged = merge_auth_providers(&cli, &authd);
        assert_eq!(merged.len(), 5);
        assert_eq!(merged[1].id, "gh");
        assert_eq!(merged[1].profile, "work-org");
        assert_eq!(merged[3].id, "agy");

        let speak_uptime = serde_json::json!({
            "records": [
                { "id": "rec-older", "text": "cargo check --workspace", "created_at_ms": 12_500, "duration_ms": 1800 },
                { "id": "rec-blank", "text": "   \n\t  ", "created_at_ms": 20_000, "duration_ms": 400 },
                { "id": "rec-newer", "text": "open pull request for issue 125", "created_at_ms": 48_900, "duration_ms": 2400 }
            ]
        });
        let entries = map_speak_dictations(speak_uptime.as_object().ok_or("speak")?, now_ms);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "rec-newer");
        assert_eq!(entries[0].duration_label, "2.4s");
        assert_eq!(entries[0].time_label, "recent");

        let speak_epoch = serde_json::json!({
            "records": [
                { "id": "epoch-2m", "text": "two minutes ago", "created_at_ms": now_ms - 120_000, "duration_ms": 3100 },
                { "id": "epoch-future", "text": "future clock skew", "created_at_ms": now_ms + 30_000, "duration_ms": 900 }
            ]
        });
        let epoch_entries = map_speak_dictations(speak_epoch.as_object().ok_or("epoch")?, now_ms);
        assert_eq!(epoch_entries.len(), 2);
        assert_eq!(epoch_entries[0].id, "epoch-future");
        assert_eq!(epoch_entries[0].time_label, "just now");
        assert_eq!(epoch_entries[1].id, "epoch-2m");
        assert_eq!(epoch_entries[1].time_label, "2m");
        assert_eq!(epoch_entries[1].duration_label, "3.1s");

        let legacy_dictations = serde_json::json!({
            "dictations": [
                { "id": "dict-1", "text": "legacy dictations payload", "created_at_unix_ms": now_ms - 3_600_000, "duration_ms": 1500 }
            ]
        });
        let legacy_dict_entries =
            map_speak_dictations(legacy_dictations.as_object().ok_or("dictations")?, now_ms);
        assert_eq!(legacy_dict_entries.len(), 1);
        assert_eq!(legacy_dict_entries[0].time_label, "1h");
        assert_eq!(legacy_dict_entries[0].duration_label, "1.5s");

        let legacy_items = serde_json::json!({
            "items": [
                { "id": "item-1", "transcript": "legacy transcript key", "ts_ms": now_ms - 180_000, "duration_secs": 4.2 }
            ]
        });
        let legacy_item_entries =
            map_speak_dictations(legacy_items.as_object().ok_or("items")?, now_ms);
        assert_eq!(legacy_item_entries.len(), 1);
        assert_eq!(legacy_item_entries[0].text, "legacy transcript key");
        assert_eq!(legacy_item_entries[0].time_label, "3m");
        assert_eq!(legacy_item_entries[0].duration_label, "4.2s");

        let legacy = serde_json::json!({
            "dictations": null,
            "entries": [{ "id": "entry-a", "text": "first", "time_label": "5m" }]
        });
        let legacy_entries = map_speak_dictations(legacy.as_object().ok_or("legacy")?, now_ms);
        assert_eq!(legacy_entries.len(), 1);
        assert_eq!(legacy_entries[0].time_label, "5m");
        Ok(())
    }

    #[test]
    fn symlink_protected_workspace_does_not_flood_or_recanonicalize_at_10hz(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let probe = FakeHostProbe::new();
        let fake_home = PathBuf::from("/sim/home");
        let docs_repo = fake_home.join("Documents/secret-repo");
        let link_ws = PathBuf::from("/tmp/link-to-docs");
        probe.add_dir(docs_repo.join(".git"));
        probe.add_file(docs_repo.join("artifacts/plan.md"), "# Plan", 1_700_000_000);
        probe.add_symlink(&link_ws, &docs_repo);

        let mut gate = TccScopeGate::new();
        gate.set_home_override(Some(fake_home));
        let mut schedule = LivePollSchedule::new(SYSTEM_METRICS_INTERVAL, true);
        let inputs = LivePollInputs {
            session_targets: &[],
            active_workspace: Some(("local-1", link_ws.as_path())),
            ticket_workspaces: &[],
            artifacts_dir: DEFAULT_ARTIFACTS_DIR,
            auth_owner_online: false,
            ptyd_owner_online: false,
        };

        // First tick resolves symlink -> discovers Documents is DrUnaudited -> emits ONE pause.
        let first = schedule.tick(&probe, 1_000, false, &inputs, &mut gate);
        let paused_first = first
            .iter()
            .filter(|u| matches!(u, LiveDataUpdate::TccScopePaused { .. }))
            .count();
        assert_eq!(paused_first, 1);
        let canon_after_first = probe.counts().canonicalize;
        assert_eq!(
            canon_after_first, 1,
            "first tick should canonicalize symlink once (and skip duplicate ticket probe)"
        );

        // Next 20 ticks (10 Hz for 2s) must emit ZERO duplicate pauses and ZERO extra canonicalize.
        for i in 1..=20u64 {
            let updates = schedule.tick(&probe, 1_000 + i * 100, false, &inputs, &mut gate);
            assert!(
                updates
                    .iter()
                    .all(|u| !matches!(u, LiveDataUpdate::TccScopePaused { .. })),
                "symlinked protected workspace must not flood TccScopePaused on tick {i}"
            );
        }
        assert_eq!(
            probe.counts().canonicalize,
            canon_after_first,
            "paused symlinked workspace must not call canonicalize at 10 Hz"
        );

        // Once Documents transitions to Allowed (Stable + Granted), the very next tick resumes!
        gate.set_dr_state(TccDrState::Stable);
        gate.set_scope_permission(
            TccProtectedFolder::Documents,
            owo_ctl::TccScopePermission::Granted,
        );
        let unlocked = schedule.tick(&probe, 4_000, false, &inputs, &mut gate);
        assert!(
            unlocked
                .iter()
                .any(|u| matches!(u, LiveDataUpdate::SessionArtifacts { files, .. } if files.len() == 1)),
            "symlinked workspace should resume automatically once Documents is Allowed: {unlocked:?}"
        );
        Ok(())
    }

    #[test]
    fn probe_sessions_agent_telemetry_with_ps_unwraps_agy_and_isolates_shell(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!(
            "owo-live-data-agy-ps-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let conv_id = "conv-ps-unit";
        let agy_log = dir
            .join(".gemini/antigravity-cli/brain")
            .join(conv_id)
            .join(".system_generated/logs/transcript.jsonl");
        std::fs::create_dir_all(agy_log.parent().ok_or("parent")?)?;
        std::fs::write(
            &agy_log,
            "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":60000,\"cache_read_tokens\":44858}\n",
        )?;
        let ps = parse_ps_table(&format!(
            "17595 1 /bin/zsh\n17596 17595 /usr/local/bin/agy --resume {conv_id}\n17600 1 /bin/zsh\n"
        ));
        let targets = vec![
            SessionPollTarget {
                session_id: "pty-agy-1".into(),
                child_pid: Some(17595),
                cwd: Some(dir.clone()),
                command: Some("/bin/zsh".into()),
                agent_profile: Some("generic_shell".into()),
                explicit_telemetry_active: false,
            },
            SessionPollTarget {
                session_id: "pty-shell-2".into(),
                child_pid: Some(17600),
                cwd: Some(dir.clone()),
                command: Some("/bin/zsh".into()),
                agent_profile: Some("generic_shell".into()),
                explicit_telemetry_active: false,
            },
        ];
        let now_ms =
            owo_ctl::agent_profile::parse_rfc3339_unix_ms("2026-12-16T16:12:42Z").ok_or("ts")?;
        let updates =
            probe_sessions_agent_telemetry_with_ps(&targets, &ps, Some(&dir), None, None, now_ms);
        assert!(updates.iter().any(|u| matches!(
            u,
            LiveDataUpdate::SessionAgentTelemetry { session_id, ctx_pct: Some(20), .. } if session_id == "pty-agy-1"
        )));
        assert!(!updates.iter().any(|u| matches!(
            u,
            LiveDataUpdate::SessionAgentTelemetry { session_id, ctx_pct: Some(_), .. } if session_id == "pty-shell-2"
        )));
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn offline_multi_root_schedule_polls_allowed_roots_without_blocking_on_tcc_paused_root(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let probe = FakeHostProbe::new();
        let fake_home = PathBuf::from("/sim/home");
        let docs_repo = fake_home.join("Documents/locked-repo");
        let work_a = PathBuf::from("/sim/work/repo-a");
        let work_b = PathBuf::from("/sim/work/repo-b");

        probe.set_env("HOME", &fake_home);
        probe.set_unix_now_ms(1_750_000_000_000);
        probe.add_file(
            docs_repo.join("docs/agents/issue-tracker.md"),
            "- [ ] #900 Locked\n",
            1_700_000_000,
        );
        probe.add_file(
            work_a.join("docs/agents/issue-tracker.md"),
            "- [ ] #101 Work A\n",
            1_700_000_000,
        );
        probe.add_file(
            work_b.join("docs/agents/issue-tracker.md"),
            "- [ ] #202 Work B\n",
            1_700_000_000,
        );

        let mut gate = TccScopeGate::with_home(Some(fake_home));
        let mut schedule = LivePollSchedule::new(SYSTEM_METRICS_INTERVAL, true);
        let roots = vec![docs_repo.clone(), work_a.clone(), work_b.clone()];
        let inputs = LivePollInputs {
            session_targets: &[],
            active_workspace: Some(("s-docs", docs_repo.as_path())),
            ticket_workspaces: &roots,
            artifacts_dir: DEFAULT_ARTIFACTS_DIR,
            auth_owner_online: false,
            ptyd_owner_online: false,
        };

        let updates = schedule.tick(&probe, 10_000, false, &inputs, &mut gate);
        assert!(
            updates.iter().any(|u| matches!(
                u,
                LiveDataUpdate::TccScopePaused { cwd, folder: TccProtectedFolder::Documents, .. }
                    if cwd == &docs_repo
            )),
            "paused Documents root must still report TccScopePaused"
        );
        assert!(
            updates.iter().any(|u| matches!(
                u,
                LiveDataUpdate::GithubIssues { cwd, refresh, .. }
                    if cwd == &work_a && refresh.tickets.len() == 1 && refresh.tickets[0].id == "#101"
            )),
            "allowed work_a root must poll even when active Documents root is TCC-paused"
        );
        assert!(
            updates.iter().any(|u| matches!(
                u,
                LiveDataUpdate::GithubIssues { cwd, refresh, .. }
                    if cwd == &work_b && refresh.tickets.len() == 1 && refresh.tickets[0].id == "#202"
            )),
            "allowed work_b root must poll even when active Documents root is TCC-paused"
        );
        assert_eq!(
            probe.path_probe_count(&docs_repo),
            0,
            "TCC-paused Documents root must execute zero FS probes"
        );

        // Pruning: removing work_b and docs_repo drops them from internal schedule maps.
        let shrunk = vec![work_a.clone()];
        let shrunk_inputs = LivePollInputs {
            session_targets: &[],
            active_workspace: Some(("s-a", work_a.as_path())),
            ticket_workspaces: &shrunk,
            artifacts_dir: DEFAULT_ARTIFACTS_DIR,
            auth_owner_online: false,
            ptyd_owner_online: false,
        };
        let _ = schedule.tick(&probe, 11_000, false, &shrunk_inputs, &mut gate);
        assert!(!schedule.last_tickets_ms_by_root.contains_key(&work_b));
        assert!(!schedule.last_paused_by_root.contains_key(&docs_repo));
        Ok(())
    }

    #[test]
    fn github_slug_validator_and_gh_issue_json_bounds_reject_malformed_inputs(
    ) -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            validate_github_repo_slug("OwO-Workshop/owo-core.git").as_deref(),
            Some("OwO-Workshop/owo-core")
        );
        for bad in [
            "",
            "single",
            "a/b/c",
            "../evil",
            "owner/..",
            "./repo",
            "owner/repo?x=1",
            "owner/repo#frag",
            "owner/repo\u{202e}txt",
            "owner/repo with space",
        ] {
            assert_eq!(
                validate_github_repo_slug(bad),
                None,
                "must reject malformed slug: {bad:?}"
            );
        }
        assert_eq!(
            extract_repo_from_github_url("https://github.com/OwO-Workshop/owo-core.git?tab=1#top")
                .as_deref(),
            Some("OwO-Workshop/owo-core")
        );
        assert_eq!(
            extract_repo_from_github_url("https://github.com/../evil/issues/1"),
            None
        );

        let mut items = Vec::new();
        for i in 1..=125 {
            items.push(serde_json::json!({
                "number": i,
                "title": format!("Issue {i}"),
                "state": "OPEN",
                "url": if i == 1 {
                    "javascript:alert(1)"
                } else if i == 2 {
                    "https://github.com/OwO-Workshop/owo-core/issues/2\nEvil"
                } else {
                    "https://github.com/OwO-Workshop/owo-core/issues/3"
                }
            }));
        }
        let parsed = parse_gh_issues_json(&serde_json::Value::Array(items).to_string(), None)?;
        assert_eq!(parsed.len(), MAX_PARSED_GH_ISSUES);
        assert_eq!(parsed[0].url, None, "javascript: URL must be stripped");
        assert_eq!(parsed[1].url, None, "URL with control char must be stripped");
        assert_eq!(
            parsed[2].url.as_deref(),
            Some("https://github.com/OwO-Workshop/owo-core/issues/3")
        );
        Ok(())
    }
}
