//! Real host telemetry, workspace files, GitHub issues, and daemon RPC parsers for live
//! `owo-mux` dogfooding mode (`OwO-Workshop/owo-core-v2#95`, Pillar 6 Truthful Omission).
//!
//! All blocking OS/subprocess sampling runs off the AppKit render thread inside
//! [`LiveDataPoller`], delivering non-blocking [`LiveDataUpdate`] messages over an `mpsc`
//! channel. Zero IP networking, zero credential/SSH reads (`RULE-036`), and zero machine-specific
//! path literals (`ADR-0002`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use owo_ctl::agent_profile::{
    canonical_profile_id, detect_agent_profile, probe_local_ctx_for_profile, profile_by_id,
    split_command_line, AgentProfile, AuthSwitchTier, LocalSessionProbe, ProviderQuotaReading,
};
use owo_ctl::{
    aggregate_scope_permission, is_permission_denied_io_error, is_permission_denied_message,
    ArtifactKind, ArtifactRef, TccDrState, TccGateBlockReason, TccGateDecision, TccProtectedFolder,
    TccScopeGate, TccScopePermission,
};
use serde_json::{Map, Value};

use crate::monitor_wire::{
    app_display_name_for_bundle, canonical_bundle_id_for_service, canonical_permission_label,
    is_bare_daemon_bundle_id, permission_why_copy, service_id_for_bundle, DaemonHealthRow,
    MuxTccProbeEntry, PermissionGuideState, PermissionHealthRow,
};
use crate::left_rail::SessionLinkState;
use crate::right_panel::{ArtifactEntry, DictationEntry, TicketEntry};
use crate::top_bar::{AuthProviderStatus, AuthProviderSummary};

/// Maximum number of OwO artifacts returned for the Right Panel Artifacts tab.
pub const DEFAULT_MAX_ARTIFACTS: usize = 25;

/// Default relative workspace folder scanned for session artifacts (`mux.artifacts_dir`).
pub const DEFAULT_ARTIFACTS_DIR: &str = "artifacts";

const SYSTEM_METRICS_INTERVAL: Duration = Duration::from_millis(1_500);
const AGENT_TELEMETRY_INTERVAL: Duration = Duration::from_secs(2);
const WORKSPACE_ARTIFACTS_INTERVAL: Duration = Duration::from_secs(5);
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
pub fn classify_ticket_status(raw_state: &str, labels: &[String]) -> TicketStatus {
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
pub fn parse_ptyd_link_state(raw: Option<&str>) -> SessionLinkState {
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
pub fn format_tcc_paused_status(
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
pub fn sync_tcc_gate_from_permissions(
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

    gate.apply_permission_snapshot_with_dr_state(dr_state, &aggregated);
}

/// Returns the local machine's short hostname (stripping `.local`), falling back to `"localhost"`.
#[must_use]
pub fn local_hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is a writable stack buffer of length `buf.len()`.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc != 0 {
        return "localhost".to_owned();
    }
    let nul_pos = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let raw = String::from_utf8_lossy(&buf[..nul_pos]).trim().to_owned();
    let trimmed = raw.strip_suffix(".local").unwrap_or(&raw).trim();
    if trimmed.is_empty() {
        "localhost".to_owned()
    } else {
        trimmed.to_owned()
    }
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

/// Resolves the current user's `$HOME` directory via environment variable (never hardcoded paths).
#[must_use]
pub fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Returns current wall-clock Unix timestamp in milliseconds (0 if system clock predates epoch).
#[must_use]
pub fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

pub use owo_ctl::artifacts::format_relative_age;

/// Formats a remaining TTL duration in milliseconds into a compact human string (`14m`, `4h`, `28d`).
#[must_use]
pub fn format_ttl_remaining(expires_at_unix_ms: Option<u64>, now_unix_ms: u64) -> String {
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
pub fn latest_cpu_cluster_pcts(expected_overall_pct: u8) -> Option<(u8, u8)> {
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
pub fn host_cpu_cluster_topology() -> (u8, u8) {
    #[cfg(target_os = "macos")]
    {
        macos_hw::host_cpu_cluster_topology()
    }
    #[cfg(not(target_os = "macos"))]
    {
        (0, 0)
    }
}

/// Computes `(p_core_pct, e_core_pct)` from a per-core percentage slice given Apple Silicon
/// `(p_cores, e_cores)` counts (XNU orders E-cores at `0..e_cores` and P-cores at `e_cores..`).
#[must_use]
pub fn compute_cluster_pcts_from_per_core(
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
#[must_use]
pub fn compute_cpu_sample(current: &[[u32; 4]], prev: Option<&[[u32; 4]]>) -> Option<CpuSample> {
    compute_cpu_sample_with_topology(current, prev, 0, 0)
}

/// Pure helper computing per-core, Apple Silicon P/E cluster (`hw.perflevel{0,1}`), and overall
/// CPU percentages from raw `[user, sys, idle, nice]` tick arrays.
///
/// On Apple Silicon Darwin XNU, logical CPU indices `0..e_cores` are Efficiency cores and
/// `e_cores..e_cores+p_cores` are Performance cores.
#[must_use]
pub fn compute_cpu_sample_with_topology(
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
pub fn compute_activity_monitor_memory(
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

/// Samples real per-core CPU utilization (`C0..CN`) and overall CPU % on macOS via Mach
/// `host_processor_info` (`PROCESSOR_CPU_LOAD_INFO`). Returns `None` on unsupported platforms
/// or OS error (fail-closed, never panics).
pub fn sample_cpu_cores(prev: &mut Option<Vec<[u32; 4]>>) -> Option<CpuSample> {
    #[cfg(target_os = "macos")]
    {
        macos_hw::sample_cpu_cores(prev)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = prev;
        None
    }
}

/// Samples real host RAM Active / Wired / Cached / Total via Darwin `host_statistics64`
/// (`HOST_VM_INFO64`) and `sysctlbyname("hw.memsize")`.
#[must_use]
pub fn sample_memory() -> Option<MemorySample> {
    #[cfg(target_os = "macos")]
    {
        macos_hw::sample_memory()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Samples real root filesystem capacity (`statvfs("/")`) and any mounted external volume.
#[must_use]
pub fn sample_volumes() -> Option<VolumesSample> {
    let (sys_used_gb, sys_total_gb, ssd_used_pct) = statvfs_usage(Path::new("/"))?;
    let mut ext_ssd_name: Option<String> = None;
    let mut ext_ssd_used_gb: f32 = 0.0;
    let mut ext_ssd_total_tb: f32 = 0.0;
    let mut best_ext_gb: f32 = 0.0;

    // Build macOS mount-root path dynamically without embedding forbidden path literals (ADR-0002).
    let mounts_dir = Path::new("/").join("Volumes");
    if let Ok(entries) = fs::read_dir(&mounts_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.is_empty() || name_str.starts_with('.') {
                continue;
            }
            let path = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&path) {
                if meta.file_type().is_symlink() {
                    if let Ok(target) = fs::read_link(&path) {
                        if target == Path::new("/") {
                            continue;
                        }
                    }
                }
            }
            if let Some((used_gb, total_gb, _)) = statvfs_usage(&path) {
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

fn statvfs_usage(path: &Path) -> Option<(f32, f32, u8)> {
    let raw = path.to_str()?;
    let c_path = CString::new(raw).ok()?;
    // SAFETY: `libc::statvfs` is plain-old-data.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is a valid NUL-terminated path and `st` is writable.
    if unsafe { libc::statvfs(c_path.as_ptr(), &raw mut st) } != 0 || st.f_blocks == 0 {
        return None;
    }
    let frsize = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    if frsize == 0 {
        return None;
    }
    let total_blocks = u64::from(st.f_blocks);
    let avail_blocks = u64::from(st.f_bavail).min(total_blocks);
    let used_blocks = total_blocks.saturating_sub(avail_blocks);
    let total_bytes = total_blocks.saturating_mul(frsize);
    let used_bytes = used_blocks.saturating_mul(frsize);
    if total_bytes == 0 {
        return None;
    }
    let pct = used_blocks
        .saturating_mul(100)
        .checked_div(total_blocks)
        .map_or(0, |v| v.min(100) as u8);
    let gb_div = 1_000_000_000.0_f64;
    let total_gb = (total_bytes as f64 / gb_div) as f32;
    let used_gb = (used_bytes as f64 / gb_div) as f32;
    Some((used_gb, total_gb, pct))
}

#[cfg(target_os = "macos")]
mod macos_hw {
    use std::ffi::CStr;
    use std::mem::{size_of, zeroed};
    use std::sync::OnceLock;

    use super::{
        compute_activity_monitor_memory, compute_cpu_sample_with_topology,
        store_latest_cpu_cluster, CpuSample, MemorySample,
    };

    const KERN_SUCCESS: libc::c_int = 0;
    const PROCESSOR_CPU_LOAD_INFO: libc::c_int = 2;
    const HOST_VM_INFO64: libc::c_int = 4;
    const CPU_STATE_MAX: usize = 4;

    #[repr(C)]
    struct VmStatistics64 {
        free_count: u32,
        active_count: u32,
        inactive_count: u32,
        wire_count: u32,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: u32,
        speculative_count: u32,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: u32,
        throttled_count: u32,
        external_page_count: u32,
        internal_page_count: u32,
        total_uncompressed_pages_in_compressor: u64,
    }

    unsafe extern "C" {
        static mach_task_self_: u32;
        fn mach_host_self() -> u32;
        fn mach_port_deallocate(task: u32, name: u32) -> libc::c_int;
        fn host_processor_info(
            host: u32,
            flavor: libc::c_int,
            out_processor_count: *mut u32,
            out_processor_info: *mut *mut i32,
            out_processor_info_cnt: *mut u32,
        ) -> libc::c_int;
        fn host_statistics64(
            host_priv: u32,
            flavor: libc::c_int,
            host_info_out: *mut i32,
            host_info_out_cnt: *mut u32,
        ) -> libc::c_int;
        fn vm_deallocate(target_task: u32, address: usize, size: usize) -> libc::c_int;
    }

    struct HostPort(u32);
    impl HostPort {
        fn acquire() -> Self {
            // SAFETY: Returns Mach send right for the local host port.
            Self(unsafe { mach_host_self() })
        }
    }
    impl Drop for HostPort {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: Releases the Mach send right acquired by `mach_host_self`.
                unsafe {
                    let _ = mach_port_deallocate(mach_task_self_, self.0);
                }
            }
        }
    }

    struct MachVmBuf {
        ptr: *mut i32,
        byte_len: usize,
    }
    impl Drop for MachVmBuf {
        fn drop(&mut self) {
            if !self.ptr.is_null() && self.byte_len > 0 {
                // SAFETY: Deallocates the out-of-line Mach VM buffer returned by `host_processor_info`.
                unsafe {
                    let _ = vm_deallocate(mach_task_self_, self.ptr as usize, self.byte_len);
                }
            }
        }
    }

    fn read_sysctl_u8(key: &CStr) -> u8 {
        let mut val: u32 = 0;
        let mut len = size_of::<u32>();
        // SAFETY: Valid NUL-terminated sysctl key and writable stack `u32`.
        let rc = unsafe {
            libc::sysctlbyname(
                key.as_ptr(),
                (&raw mut val).cast::<libc::c_void>(),
                &raw mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 {
            u8::try_from(val).unwrap_or(u8::MAX)
        } else {
            0
        }
    }

    pub(super) fn host_cpu_cluster_topology() -> (u8, u8) {
        static TOPOLOGY: OnceLock<(u8, u8)> = OnceLock::new();
        *TOPOLOGY.get_or_init(|| {
            // Single-cluster VMs (e.g. Apple Virtualization.framework `hw.nperflevels == 1`) have
            // homogeneous vCPUs and must fall back to aggregate CPU% cleanly.
            if read_sysctl_u8(c"hw.nperflevels") < 2 {
                return (0, 0);
            }
            let p_cores = read_sysctl_u8(c"hw.perflevel0.logicalcpu");
            let e_cores = read_sysctl_u8(c"hw.perflevel1.logicalcpu");
            if p_cores > 0 && e_cores > 0 {
                (p_cores, e_cores)
            } else {
                (0, 0)
            }
        })
    }

    pub(super) fn sample_cpu_cores(prev: &mut Option<Vec<[u32; 4]>>) -> Option<CpuSample> {
        let host = HostPort::acquire();
        let mut num_cpu: u32 = 0;
        let mut info_ptr: *mut i32 = std::ptr::null_mut();
        let mut info_cnt: u32 = 0;
        // SAFETY: Valid Mach host port and writable out-pointers for `PROCESSOR_CPU_LOAD_INFO`.
        let kr = unsafe {
            host_processor_info(
                host.0,
                PROCESSOR_CPU_LOAD_INFO,
                &raw mut num_cpu,
                &raw mut info_ptr,
                &raw mut info_cnt,
            )
        };
        if kr != KERN_SUCCESS || info_ptr.is_null() || num_cpu == 0 {
            return None;
        }
        let byte_len = (info_cnt as usize).saturating_mul(size_of::<i32>());
        let _guard = MachVmBuf {
            ptr: info_ptr,
            byte_len,
        };
        let expected = (num_cpu as usize).checked_mul(CPU_STATE_MAX)?;
        if (info_cnt as usize) < expected {
            return None;
        }
        // SAFETY: Mach allocated at least `info_cnt` contiguous `i32` entries; freed when `_guard` drops.
        let raw_slice = unsafe { std::slice::from_raw_parts(info_ptr, expected) };
        let mut cur = Vec::with_capacity(num_cpu as usize);
        for chunk in raw_slice.as_chunks::<CPU_STATE_MAX>().0 {
            cur.push([
                chunk[0] as u32,
                chunk[1] as u32,
                chunk[2] as u32,
                chunk[3] as u32,
            ]);
        }
        let (p_cores, e_cores) = host_cpu_cluster_topology();
        let sample = compute_cpu_sample_with_topology(&cur, prev.as_deref(), p_cores, e_cores);
        if let Some(ref s) = sample {
            store_latest_cpu_cluster(s.overall_pct, s.p_core_pct, s.e_core_pct);
        }
        *prev = Some(cur);
        sample
    }

    pub(super) fn sample_memory() -> Option<MemorySample> {
        let key: &CStr = c"hw.memsize";
        let mut total_bytes: u64 = 0;
        let mut len = size_of::<u64>();
        // SAFETY: Valid NUL-terminated sysctl key and writable stack `u64`.
        let rc = unsafe {
            libc::sysctlbyname(
                key.as_ptr(),
                (&raw mut total_bytes).cast::<libc::c_void>(),
                &raw mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || total_bytes == 0 {
            return None;
        }
        // SAFETY: `sysconf(_SC_PAGESIZE)` takes no pointers and is thread-safe.
        let page_raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page_raw <= 0 {
            return None;
        }
        let page_size = page_raw as u64;
        // SAFETY: `VmStatistics64` is plain-old-data.
        let mut vm: VmStatistics64 = unsafe { zeroed() };
        let mut count = (size_of::<VmStatistics64>() / size_of::<i32>()) as u32;
        let host = HostPort::acquire();
        // SAFETY: `vm` is stack-allocated and matches `HOST_VM_INFO64`.
        let kr = unsafe {
            host_statistics64(
                host.0,
                HOST_VM_INFO64,
                (&raw mut vm).cast::<i32>(),
                &raw mut count,
            )
        };
        if kr != KERN_SUCCESS {
            return None;
        }
        compute_activity_monitor_memory(
            total_bytes,
            vm.internal_page_count,
            vm.purgeable_count,
            vm.wire_count,
            vm.compressor_page_count,
            page_size,
        )
    }
}

/// Parses `gh issue list --json number,title,state,labels,body,url` JSON into [`TicketEntry`]s.
pub fn parse_gh_issues_json(
    raw_json: &str,
    fallback_repo: Option<&str>,
) -> Result<Vec<TicketEntry>, String> {
    let parsed: Value =
        serde_json::from_str(raw_json).map_err(|e| format!("invalid gh issue JSON: {e}"))?;
    let items = parsed
        .as_array()
        .ok_or_else(|| "expected JSON array from gh issue list".to_owned())?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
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
            .filter(|s| !s.is_empty())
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
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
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
        });
    }
    Ok(out)
}

fn extract_repo_from_github_url(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("http://github.com/"))?;
    let mut parts = rest.split('/');
    let owner = parts.next().filter(|s| !s.is_empty())?;
    let repo = parts.next().filter(|s| !s.is_empty())?;
    Some(format!("{owner}/{repo}"))
}

/// Parses a GitHub `origin` remote URL (`git@github.com:owner/repo.git`,
/// `https://github.com/owner/repo.git`, `ssh://git@github.com/owner/repo.git`) into `"owner/repo"`.
#[must_use]
pub fn parse_github_remote_url(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("git@github.com:")
        .or_else(|| trimmed.strip_prefix("ssh://git@github.com/"))
        .or_else(|| trimmed.strip_prefix("https://github.com/"))
        .or_else(|| trimmed.strip_prefix("http://github.com/"))?;
    let stripped = rest.strip_suffix(".git").unwrap_or(rest).trim_end_matches('/');
    let mut parts = stripped.split('/');
    let owner = parts.next().filter(|s| !s.is_empty() && !s.contains(char::is_whitespace))?;
    let repo = parts.next().filter(|s| !s.is_empty() && !s.contains(char::is_whitespace))?;
    if parts.next().is_some() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn observe_mux_io_err_with_symlink(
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
            fs::read_link(primary).ok().and_then(|target| {
                let resolved = if target.is_absolute() {
                    target
                } else {
                    primary.parent().map_or(target.clone(), |p| p.join(&target))
                };
                gate.observe_io_error(&resolved, err)
            })
        })
}

fn canonicalize_and_gate(
    path: &Path,
    mut gate: Option<&mut TccScopeGate>,
) -> Result<PathBuf, (TccProtectedFolder, TccGateBlockReason)> {
    if let Some(ref mut g) = gate {
        if let TccGateDecision::Paused { folder, reason } = g.gate_path(path) {
            return Err((folder, reason));
        }
    }
    match fs::canonicalize(path) {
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
                if let Some(folder) = observe_mux_io_err_with_symlink(g, path, None, &err) {
                    return Err((folder, TccGateBlockReason::EpermLatched));
                }
            }
            Ok(path.to_path_buf())
        }
    }
}

fn scan_workspace_artifacts_impl(
    cwd: &Path,
    artifacts_dir: &str,
    max_items: usize,
    mut gate: Option<&mut TccScopeGate>,
) -> Result<Vec<ArtifactEntry>, (TccProtectedFolder, TccGateBlockReason)> {
    if max_items == 0 || is_placeholder_cwd(cwd) {
        return Ok(Vec::new());
    }
    let canon_cwd = canonicalize_and_gate(cwd, gate.as_deref_mut())?;
    let dir_name = artifacts_dir.trim();
    let effective_dir = if dir_name.is_empty() {
        DEFAULT_ARTIFACTS_DIR
    } else {
        dir_name
    };
    let rel_or_abs = Path::new(effective_dir);
    let mut candidate_dirs: Vec<PathBuf> = Vec::with_capacity(2);
    if rel_or_abs.is_absolute() {
        let _ = canonicalize_and_gate(rel_or_abs, gate.as_deref_mut())?;
        candidate_dirs.push(rel_or_abs.to_path_buf());
    } else {
        let workspace_root = resolve_workspace_root(&canon_cwd);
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
    let mut items: Vec<(SystemTime, String, &'static str, PathBuf)> = Vec::new();
    for dir in candidate_dirs {
        if let Some(ref mut g) = gate {
            if let TccGateDecision::Paused { folder, reason } = g.gate_path(&dir) {
                return Err((folder, reason));
            }
        }
        let canon_dir = match fs::canonicalize(&dir) {
            Ok(c) => c,
            Err(err) => {
                if let Some(ref mut g) = gate {
                    if let Some(folder) =
                        observe_mux_io_err_with_symlink(g, &dir, Some(&canon_cwd), &err)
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
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(err) => {
                if let Some(ref mut g) = gate {
                    if let Some(folder) =
                        observe_mux_io_err_with_symlink(g, &canon_dir, Some(&dir), &err)
                    {
                        return Err((folder, TccGateBlockReason::EpermLatched));
                    }
                }
                continue;
            }
        };
        for entry in rd.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.is_empty() || name_str.starts_with('.') {
                continue;
            }
            let full = entry.path();
            let Ok(meta) = fs::symlink_metadata(&full) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let Some(kind) = artifact_kind_from_path(&full) else {
                continue;
            };
            let dedup_key = fs::canonicalize(&full).unwrap_or_else(|_| full.clone());
            if !seen_paths.insert(dedup_key) {
                continue;
            }
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            items.push((mtime, name_str.to_owned(), kind, full));
        }
    }

    if let Some(ref mut g) = gate {
        g.observe_success(&canon_cwd);
        g.observe_success(cwd);
    }
    let now = SystemTime::now();
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(items
        .into_iter()
        .take(max_items)
        .map(|(mtime, title, kind, path)| {
            let updated_label = if mtime == UNIX_EPOCH {
                "—".to_owned()
            } else {
                now.duration_since(mtime).ok().map_or_else(
                    || "just now".to_owned(),
                    |d| format_relative_age(d.as_secs()),
                )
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

/// Scans the configured workspace artifacts folder behind [`TccScopeGate`], performing ZERO
/// filesystem syscalls when `cwd` falls inside a paused/unapproved/DR-unstable/EPERM-latched folder.
pub fn scan_workspace_artifacts_gated(
    cwd: &Path,
    artifacts_dir: &str,
    max_items: usize,
    gate: &mut TccScopeGate,
) -> Result<Vec<ArtifactEntry>, (TccProtectedFolder, TccGateBlockReason)> {
    scan_workspace_artifacts_impl(cwd, artifacts_dir, max_items, Some(gate))
}

/// Scans the configured workspace artifacts folder (default `"artifacts"`, configurable via
/// `mux.artifacts_dir`) under `cwd` and its enclosing git workspace root.
/// Skips dotfiles, directories, symlinks, and non-artifact files; sorted newest-first.
#[must_use]
pub fn scan_workspace_artifacts(
    cwd: &Path,
    artifacts_dir: &str,
    max_items: usize,
) -> Vec<ArtifactEntry> {
    scan_workspace_artifacts_impl(cwd, artifacts_dir, max_items, None).unwrap_or_default()
}

/// Parses a local markdown issue tracker (`docs/agents/issue-tracker.md`) supporting both
/// markdown tables (`| #12 | Title | open | labels |`) and checklist items (`- [ ] #12 Title`).
#[must_use]
pub fn parse_issue_tracker_markdown(content: &str, repo_label: &str) -> Vec<TicketEntry> {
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
            });
        }
    }

    tickets
}

fn parse_local_ticket_file(path: &Path, repo_label: &str) -> Option<TicketEntry> {
    let stem = path.file_stem()?.to_str()?.trim();
    if stem.is_empty() || stem.starts_with('.') {
        return None;
    }
    let content = fs::read_to_string(path).ok()?;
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
    })
}

/// Returns `true` when `cwd` (or its enclosing git workspace root) contains a local markdown
/// ticket source (`docs/agents/issue-tracker.md` or a `tickets/` directory with at least one
/// `.md` file). Callers MUST ensure `cwd` is cleared by [`TccScopeGate`] first.
#[must_use]
pub fn has_local_ticket_source(cwd: &Path) -> bool {
    if is_placeholder_cwd(cwd) {
        return false;
    }
    let root = resolve_workspace_root(cwd);
    for base in [cwd, root.as_path()] {
        if base.join("docs").join("agents").join("issue-tracker.md").is_file() {
            return true;
        }
        let tickets_dir = base.join("tickets");
        if tickets_dir.is_dir() {
            if let Ok(rd) = fs::read_dir(&tickets_dir) {
                let has_md = rd.flatten().any(|e| {
                    let p = e.path();
                    p.is_file()
                        && p.extension()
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
pub fn workspace_has_ticket_source(cwd: &Path) -> bool {
    !is_placeholder_cwd(cwd)
        && (resolve_git_repo_root(cwd).is_some() || has_local_ticket_source(cwd))
}

/// Scans `cwd` (and its enclosing git workspace root) for local tickets in
/// `docs/agents/issue-tracker.md` or `tickets/*.md`.
/// Returns `Some(tickets)` if a local ticket source exists, or `None` to fall back to GitHub.
#[must_use]
pub fn scan_local_tickets(cwd: &Path) -> Option<Vec<TicketEntry>> {
    if is_placeholder_cwd(cwd) {
        return None;
    }
    let root = resolve_workspace_root(cwd);
    let repo_label = workspace_name_from_cwd(&root);

    for base in [cwd, root.as_path()] {
        let tracker = base.join("docs").join("agents").join("issue-tracker.md");
        if tracker.is_file() {
            if let Ok(content) = fs::read_to_string(&tracker) {
                return Some(parse_issue_tracker_markdown(&content, &repo_label));
            }
        }
    }

    for base in [cwd, root.as_path()] {
        let tickets_dir = base.join("tickets");
        if tickets_dir.is_dir() {
            let Ok(rd) = fs::read_dir(&tickets_dir) else {
                continue;
            };
            let mut md_paths: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                })
                .collect();
            md_paths.sort();
            let tickets: Vec<TicketEntry> = md_paths
                .iter()
                .filter_map(|p| parse_local_ticket_file(p, &repo_label))
                .collect();
            return Some(tickets);
        }
    }

    None
}

fn fetch_workspace_tickets_impl(
    cwd: &Path,
    mut gate: Option<&mut TccScopeGate>,
) -> Result<IssuesRefresh, (TccProtectedFolder, TccGateBlockReason)> {
    let canon_cwd = canonicalize_and_gate(cwd, gate.as_deref_mut())?;
    let root = resolve_workspace_root(&canon_cwd);
    if let Some(ref mut g) = gate {
        if let TccGateDecision::Paused { folder, reason } = g.gate_path(&root) {
            return Err((folder, reason));
        }
    }

    if let Some(tickets) = scan_local_tickets(&canon_cwd) {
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
    let (git_ok, git_out, git_err) =
        run_readonly_cli("git", &["-C", root_str.as_ref(), "remote", "get-url", "origin"]);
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

    let (gh_ok, gh_out, _) = run_readonly_cli(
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
    );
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

/// Resolves workspace tickets behind [`TccScopeGate`], performing ZERO filesystem syscalls or
/// `git`/`gh` spawns when `cwd` falls inside a paused/unapproved/DR-unstable/EPERM-latched folder.
pub fn fetch_workspace_tickets_gated(
    cwd: &Path,
    gate: &mut TccScopeGate,
) -> Result<IssuesRefresh, (TccProtectedFolder, TccGateBlockReason)> {
    fetch_workspace_tickets_impl(cwd, Some(gate))
}

/// Resolves workspace tickets for `cwd`: prefers local tickets (`docs/agents/issue-tracker.md` or
/// `tickets/*.md`), otherwise queries open GitHub issues via `gh issue list` for the workspace's
/// `origin` GitHub remote. Fails open cleanly when `gh` is missing or offline.
#[must_use]
pub fn fetch_workspace_tickets(cwd: &Path) -> IssuesRefresh {
    fetch_workspace_tickets_impl(cwd, None).unwrap_or_else(|_| IssuesRefresh {
        tickets: Vec::new(),
        empty_message: "No local tickets or GitHub remote".to_owned(),
    })
}

/// Resolves the enclosing git repository root by walking `dir` and its ancestors for a `.git`
/// directory or git-worktree `.git` file. Returns `None` if `dir` is not inside a git repo.
#[must_use]
pub fn resolve_git_repo_root(dir: &Path) -> Option<PathBuf> {
    let resolved = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let start = if resolved.is_file() {
        resolved.parent()?
    } else {
        resolved.as_path()
    };
    for ancestor in start.ancestors() {
        if fs::symlink_metadata(ancestor.join(".git")).is_ok() {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

/// Resolves the canonical workspace root for `dir`: the enclosing git repo root when inside a
/// repository, or the canonicalized directory path itself otherwise.
#[must_use]
pub fn resolve_workspace_root(dir: &Path) -> PathBuf {
    resolve_git_repo_root(dir)
        .unwrap_or_else(|| fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()))
}

/// Resolves the OwO artifacts directory (`$OWO_HOME/artifacts`, defaulting to `$HOME/.owo/artifacts`).
#[must_use]
pub fn resolve_artifacts_dir(owo_home_override: Option<&Path>) -> Option<PathBuf> {
    let base = owo_home_override
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("OWO_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| user_home_dir().map(|h| h.join(".owo")))?;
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
pub fn artifact_entry_from_ref(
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
pub fn extract_artifact_refs(payload: &Map<String, Value>) -> Vec<ArtifactRef> {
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
pub fn merge_artifacts(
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

/// Stateful per-PID Darwin `proc_pid_rusage` (`RUSAGE_INFO_V4`) sampler for live daemon CPU%
/// (delta between samples) and physical memory footprint (`mem_mb`). Fails closed (`0.0`, `0`)
/// on `EPERM`, exited/invalid PIDs, or non-macOS hosts.
#[derive(Debug, Default)]
pub struct DaemonProcessSampler {
    prev: HashMap<u32, (Instant, u64)>,
    #[cfg(target_os = "macos")]
    timebase: Option<(u32, u32)>,
}

impl DaemonProcessSampler {
    /// Samples live `(cpu_pct, mem_mb)` for `pid` at wall-clock `now`.
    /// First sample for a PID populates `mem_mb` and seeds CPU ticks (`cpu_pct = 0.0`); subsequent
    /// samples compute real delta CPU%. Fails closed `(0.0, 0)` on `EPERM` or invalid/exited PIDs.
    #[cfg(target_os = "macos")]
    pub fn sample_pid(&mut self, pid: u32, now: Instant) -> (f32, u32) {
        let Some(raw) = crate::fps_overlay::read_darwin_rusage_for_pid(pid) else {
            self.prev.remove(&pid);
            return (0.0, 0);
        };
        let total_ticks = raw.user_time.saturating_add(raw.system_time);
        let mem_mb = u32::try_from(
            ((raw.phys_footprint_bytes as f64) / (1024.0 * 1024.0)).round() as u64,
        )
        .unwrap_or(u32::MAX)
        .max(u32::from(raw.phys_footprint_bytes > 0));

        let cpu_pct = match self.prev.insert(pid, (now, total_ticks)) {
            Some((prev_at, prev_ticks)) if now > prev_at => {
                let wall_ns = now.saturating_duration_since(prev_at).as_nanos();
                let delta_ticks = total_ticks.saturating_sub(prev_ticks);
                let (numer, denom) = *self
                    .timebase
                    .get_or_insert_with(crate::fps_overlay::query_mach_timebase);
                crate::fps_overlay::compute_cpu_pct_from_ticks(delta_ticks, wall_ns, numer, denom)
            }
            _ => 0.0,
        };
        (cpu_pct, mem_mb)
    }

    #[cfg(not(target_os = "macos"))]
    pub fn sample_pid(&mut self, _pid: u32, _now: Instant) -> (f32, u32) {
        self.prev.clear();
        (0.0, 0)
    }

    /// Drops cached CPU-tick baselines for PIDs that are no longer online.
    pub fn retain_pids(&mut self, active_pids: &HashSet<u32>) {
        self.prev.retain(|pid, _| active_pids.contains(pid));
    }
}

/// Maps an `owod` `service.health` (or `service.list`) JSON result onto the canonical OwO v2
/// daemon rows, returning `(daemons, speak_online)`. Stopped services truthfully show `online: false`.
#[must_use]
pub fn map_service_health_to_daemons(
    result: &Map<String, Value>,
    owod_online: bool,
) -> (Vec<DaemonHealthRow>, bool) {
    map_service_health_to_daemons_with_sampler(result, owod_online, None, Instant::now())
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
pub fn commits_match_prefix(running: &str, expected: &str) -> bool {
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
pub fn product_key_for_service(service_id: &str) -> &'static str {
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
pub fn extract_installed_commits(payload: &Map<String, Value>) -> BTreeMap<String, String> {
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
pub fn parse_permissions_state_entry(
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
pub fn parse_auth_permissions_local(payload: &Map<String, Value>) -> Vec<PermissionHealthRow> {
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
pub fn merge_permission_health_rows(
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
pub fn validate_system_settings_url(raw: &str) -> Result<&str, &'static str> {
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
pub fn parse_perm_guide_response(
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
pub fn build_dr_blocked_unlock_guide(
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
pub fn build_fallback_folder_unlock_guide(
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
pub fn build_perm_guide_error_state(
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
pub fn classify_mux_tcc_preflight(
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
pub fn reconcile_mux_tcc_revocations(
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

/// Performs strictly read-only, non-prompting macOS TCC preflight checks for `OwO Mux`
/// (`dev.owo.mux`). Never triggers OS permission dialogs or touches protected user folders.
#[must_use]
pub fn probe_mux_tcc_permissions() -> Vec<MuxTccProbeEntry> {
    #[cfg(target_os = "macos")]
    {
        const K_IO_HID_REQUEST_TYPE_LISTEN_EVENT: u32 = 1;
        #[link(name = "IOKit", kind = "framework")]
        extern "C" {
            fn IOHIDCheckAccess(request_type: u32) -> u32;
        }
        #[link(name = "ApplicationServices", kind = "framework")]
        extern "C" {
            // macOS `Boolean` is `unsigned char` (`u8`); never map directly to Rust `bool`.
            fn AXIsProcessTrusted() -> u8;
        }
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGPreflightScreenCaptureAccess() -> bool;
        }
        // SAFETY: All three macOS preflight functions are documented read-only queries taking
        // constant/no arguments and never trigger interactive TCC permission prompts.
        let hid_raw = unsafe { IOHIDCheckAccess(K_IO_HID_REQUEST_TYPE_LISTEN_EVENT) };
        let ax_ok = unsafe { AXIsProcessTrusted() } != 0;
        let sc_ok = unsafe { CGPreflightScreenCaptureAccess() };
        classify_mux_tcc_preflight(hid_raw, ax_ok, sc_ok)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// Fail-closed verifier for pre-unlock `auth.perm_audit` responses: returns `Ok(())` ONLY when
/// `target_bundle_id` is affirmatively audited with `dr_stable == true` AND zero unstable
/// target/bare-daemon bundles are reported.
pub fn verify_unlock_dr_audit(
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
pub fn reconcile_daemon_versions(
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
/// sampling live per-daemon CPU% and `mem_mb` via [`DaemonProcessSampler`] using `hub_pid` and
/// each service's `owner.pid` (failing closed to `0.0%` / `0 MB` on `EPERM` or invalid PIDs).
#[must_use]
pub fn map_service_health_to_daemons_with_sampler(
    result: &Map<String, Value>,
    owod_online: bool,
    mut sampler: Option<&mut DaemonProcessSampler>,
    now: Instant,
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
                if let (Some(pid), Some(proc_sampler)) = (pid, sampler.as_deref_mut()) {
                    live_pids.insert(pid);
                    let (sampled_cpu, sampled_mem) = proc_sampler.sample_pid(pid, now);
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

    if let Some(proc_sampler) = sampler {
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
pub fn merge_auth_providers(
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

fn run_readonly_cli(program: &str, args: &[&str]) -> (bool, String, String) {
    match Command::new(program).args(args).output() {
        Ok(out) => (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ),
        Err(_) => (false, "not installed".to_owned(), String::new()),
    }
}

/// Parses `ps -Ao pid=,ppid=,args=` stdout into structured [`PsProcEntry`] rows.
#[must_use]
pub fn parse_ps_table(stdout: &str) -> Vec<PsProcEntry> {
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
    pub start_time: Option<SystemTime>,
    /// Open `.json`/`.jsonl` vnode paths from `PROC_PIDLISTFDS` + `PROC_PIDFDVNODEPATHINFO`.
    pub open_paths: Vec<PathBuf>,
}

#[cfg(target_os = "macos")]
fn c_char_grid_to_path(grid: &[[libc::c_char; 32]; 32]) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let bytes: Vec<u8> = grid
        .iter()
        .flatten()
        .take_while(|&&ch| ch != 0)
        .map(|&ch| ch as u8)
        .collect();
    if bytes.is_empty() {
        return None;
    }
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct ProcFileInfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: libc::off_t,
    fi_type: i32,
    fi_guardflags: u32,
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct VnodeFdInfoWithPath {
    pfi: ProcFileInfo,
    pvip: libc::vnode_info_path,
}

#[cfg(target_os = "macos")]
const PROC_PIDFDVNODEPATHINFO_FLAVOR: libc::c_int = 2;

/// Returns `true` when `path` is empty or the root placeholder `"/"` (reported before `OSC 7`).
#[must_use]
pub(crate) fn is_placeholder_cwd(path: &Path) -> bool {
    path.as_os_str().is_empty() || path == Path::new("/")
}

/// Queries a local process's live current working directory via macOS
/// `proc_pidinfo(PROC_PIDVNODEPATHINFO)`. Returns `None` on non-macOS, invalid PIDs, or OS errors.
#[cfg(target_os = "macos")]
#[must_use]
pub fn probe_process_cwd(pid: u32) -> Option<PathBuf> {
    use std::ffi::c_void;

    let pid_i32 = libc::c_int::try_from(pid).ok()?;
    if pid_i32 <= 0 {
        return None;
    }
    // SAFETY: `libc::proc_vnodepathinfo` is a C POD struct; zero-initialization is valid.
    let mut vnode_info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let vnode_size = libc::c_int::try_from(std::mem::size_of::<libc::proc_vnodepathinfo>()).ok()?;
    // SAFETY: `vnode_info` points to `vnode_size` writable bytes for `PROC_PIDVNODEPATHINFO`.
    let vnode_ret = unsafe {
        libc::proc_pidinfo(
            pid_i32,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut vnode_info as *mut libc::proc_vnodepathinfo).cast::<c_void>(),
            vnode_size,
        )
    };
    (vnode_ret == vnode_size)
        .then(|| c_char_grid_to_path(&vnode_info.pvi_cdir.vip_path))
        .flatten()
}

#[cfg(target_os = "macos")]
fn inspect_process_runtime_meta(pid: u32) -> ProcessRuntimeMeta {
    use std::ffi::c_void;

    let Ok(pid_i32) = libc::c_int::try_from(pid) else {
        return ProcessRuntimeMeta::default();
    };
    if pid_i32 <= 0 {
        return ProcessRuntimeMeta::default();
    }

    // 1. Live process CWD (`PROC_PIDVNODEPATHINFO`).
    let cwd = probe_process_cwd(pid);

    // 2. Process start time (`PROC_PIDTBSDINFO`).
    // SAFETY: `libc::proc_bsdinfo` is a C POD struct; zero-initialization is valid.
    let mut bsd_info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let start_time = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>())
        .ok()
        .and_then(|bsd_size| {
            // SAFETY: `bsd_info` points to `bsd_size` writable bytes for `PROC_PIDTBSDINFO`.
            let bsd_ret = unsafe {
                libc::proc_pidinfo(
                    pid_i32,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    (&mut bsd_info as *mut libc::proc_bsdinfo).cast::<c_void>(),
                    bsd_size,
                )
            };
            if bsd_ret == bsd_size && bsd_info.pbi_start_tvsec > 0 {
                let nanos = u32::try_from(bsd_info.pbi_start_tvusec.min(999_999))
                    .unwrap_or(0)
                    .saturating_mul(1_000);
                UNIX_EPOCH.checked_add(Duration::new(bsd_info.pbi_start_tvsec, nanos))
            } else {
                None
            }
        });

    // 3. Open transcript-like file descriptors (`PROC_PIDLISTFDS` + `PROC_PIDFDVNODEPATHINFO`),
    //    strictly bounded to 512 FDs and filtered to `.jsonl`/`.json` regular paths.
    const MAX_INSPECTED_FDS: usize = 512;
    const FD_LIST_HEADROOM: usize = 16;
    let mut open_paths = Vec::new();
    // SAFETY: Passing NULL with size 0 queries the required buffer size for `PROC_PIDLISTFDS`.
    let list_bytes =
        unsafe { libc::proc_pidinfo(pid_i32, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    let fd_entry_size = std::mem::size_of::<libc::proc_fdinfo>();
    if list_bytes > 0 && fd_entry_size > 0 {
        let count = ((list_bytes as usize) / fd_entry_size)
            .saturating_add(FD_LIST_HEADROOM)
            .min(MAX_INSPECTED_FDS);
        // SAFETY: `libc::proc_fdinfo` is a C POD struct; zero-initialization is valid.
        let mut fds: Vec<libc::proc_fdinfo> = vec![unsafe { std::mem::zeroed() }; count];
        if let Ok(buf_bytes) = libc::c_int::try_from(fds.len().saturating_mul(fd_entry_size)) {
            // SAFETY: `fds` holds `buf_bytes` writable bytes for `PROC_PIDLISTFDS`.
            let actual_bytes = unsafe {
                libc::proc_pidinfo(
                    pid_i32,
                    libc::PROC_PIDLISTFDS,
                    0,
                    fds.as_mut_ptr().cast::<c_void>(),
                    buf_bytes,
                )
            };
            let fdv_size = libc::c_int::try_from(std::mem::size_of::<VnodeFdInfoWithPath>()).ok();
            if actual_bytes > 0 {
                if let Some(fdv_size) = fdv_size {
                    let filled = ((actual_bytes as usize) / fd_entry_size).min(fds.len());
                    for fd_info in &fds[..filled] {
                        if fd_info.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
                            continue;
                        }
                        // SAFETY: `VnodeFdInfoWithPath` matches `struct vnode_fdinfowithpath` in `<sys/proc_info.h>` (C POD).
                        let mut fdv: VnodeFdInfoWithPath = unsafe { std::mem::zeroed() };
                        // SAFETY: `fdv` points to `fdv_size` writable bytes for `PROC_PIDFDVNODEPATHINFO`.
                        let fdv_ret = unsafe {
                            libc::proc_pidfdinfo(
                                pid_i32,
                                fd_info.proc_fd,
                                PROC_PIDFDVNODEPATHINFO_FLAVOR,
                                (&mut fdv as *mut VnodeFdInfoWithPath).cast::<c_void>(),
                                fdv_size,
                            )
                        };
                        if fdv_ret == fdv_size {
                            if let Some(path) = c_char_grid_to_path(&fdv.pvip.vip_path) {
                                if matches!(
                                    path.extension().and_then(|e| e.to_str()),
                                    Some("jsonl" | "json")
                                ) && !open_paths.contains(&path)
                                {
                                    open_paths.push(path);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    ProcessRuntimeMeta {
        cwd,
        start_time,
        open_paths,
    }
}

/// Queries a local process's live current working directory (macOS only; returns `None` elsewhere).
#[cfg(not(target_os = "macos"))]
#[must_use]
pub fn probe_process_cwd(_pid: u32) -> Option<PathBuf> {
    None
}

#[cfg(not(target_os = "macos"))]
fn inspect_process_runtime_meta(_pid: u32) -> ProcessRuntimeMeta {
    ProcessRuntimeMeta::default()
}

/// Walks `procs` breadth-first starting at `root_pid` and returns the shallowest descendant
/// process matching a specific coding-agent [`AgentProfile`], along with its `agent_pid` and argv
/// (for `--resume` / `--conversation` extraction). Returns `None` when the subtree contains only
/// plain shells/utilities.
#[must_use]
pub fn resolve_descendant_agent_process(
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
#[must_use]
pub fn probe_sessions_agent_telemetry_with_ps(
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
}

/// Testable Layer B session telemetry probe parameterized by a per-PID [`ProcessRuntimeMeta`]
/// seam (live CWD, process start time, open transcript FDs) plus cross-session ambiguity refusal
/// when multiple live sessions share the same `(profile, canonical_cwd)`.
#[must_use]
pub fn probe_sessions_agent_telemetry_with_meta<F>(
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
    let mut probes = TelemetryProbes {
        full_meta: &mut resolve_proc_meta,
        cwd_only: None,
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
            .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));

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
pub fn parse_kern_procargs2(buf: &[u8]) -> Option<(String, Vec<String>)> {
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

#[cfg(target_os = "macos")]
fn read_process_argv_sysctl(pid: u32) -> Option<(String, Vec<String>)> {
    let pid_i32 = libc::c_int::try_from(pid).ok()?;
    if pid_i32 <= 0 {
        return None;
    }
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid_i32];
    let mut size: usize = 0;
    // SAFETY: Querying required buffer length for `KERN_PROCARGS2` on `pid_i32`.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || size < 4
    {
        return None;
    }
    // Reject oversize buffers instead of clamping: XNU returns zeroed/tail envp when len < size.
    const MAX_PROCARGS_BYTES: usize = 1024 * 1024;
    if size > MAX_PROCARGS_BYTES {
        return None;
    }
    let mut buf = vec![0u8; size];
    let mut out_len = size;
    // SAFETY: `buf` has `out_len` writable bytes matching `KERN_PROCARGS2`.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &raw mut out_len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    buf.truncate(out_len.min(buf.len()));
    parse_kern_procargs2(&buf)
}

#[cfg(target_os = "macos")]
fn bsd_comm_string(bsd: &libc::proc_bsdinfo) -> String {
    let name_bytes: Vec<u8> = bsd
        .pbi_name
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    if !name_bytes.is_empty() {
        return String::from_utf8_lossy(&name_bytes).into_owned();
    }
    let comm_bytes: Vec<u8> = bsd
        .pbi_comm
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&comm_bytes).into_owned()
}

/// Captures descendant process metadata directly via Darwin `proc_listallpids` +
/// `proc_pidinfo(PROC_PIDTBSDINFO)` + targeted `sysctl(KERN_PROCARGS2)` (zero `ps` forks!).
#[cfg(target_os = "macos")]
#[must_use]
pub fn sample_descendant_proc_table(root_pids: &[u32]) -> Vec<PsProcEntry> {
    use std::ffi::c_void;

    if root_pids.is_empty() {
        return Vec::new();
    }
    // SAFETY: `proc_listallpids(NULL, 0)` returns the PID COUNT (not bytes).
    let needed_pids = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if needed_pids <= 0 {
        return Vec::new();
    }
    let pid_size = std::mem::size_of::<libc::c_int>();
    let cap = (needed_pids as usize).saturating_add(64).min(32_768);
    let mut pids = vec![0 as libc::c_int; cap];
    let Ok(buf_bytes) = libc::c_int::try_from(pids.len().saturating_mul(pid_size)) else {
        return Vec::new();
    };
    // SAFETY: `pids` holds `buf_bytes` writable bytes for `proc_listallpids`.
    let count_raw = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast::<c_void>(), buf_bytes) };
    if count_raw <= 0 {
        return Vec::new();
    }
    let count = (count_raw as usize).min(pids.len());
    let Ok(bsd_size) = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()) else {
        return Vec::new();
    };

    let mut bsd_by_pid: HashMap<u32, (u32, String)> = HashMap::with_capacity(count);
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();

    for &raw_pid in &pids[..count] {
        if raw_pid <= 0 {
            continue;
        }
        // SAFETY: `libc::proc_bsdinfo` is a C POD struct.
        let mut bsd: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        // SAFETY: `bsd` has `bsd_size` writable bytes for `PROC_PIDTBSDINFO`.
        let ret = unsafe {
            libc::proc_pidinfo(
                raw_pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut bsd).cast::<c_void>(),
                bsd_size,
            )
        };
        if ret != bsd_size {
            continue;
        }
        let pid = bsd.pbi_pid;
        let ppid = bsd.pbi_ppid;
        bsd_by_pid.insert(pid, (ppid, bsd_comm_string(&bsd)));
        children_by_ppid.entry(ppid).or_default().push(pid);
    }

    // BFS strictly within the subtrees of `root_pids` so `KERN_PROCARGS2` only inspects
    // relevant terminal/agent descendants.
    let mut queue = std::collections::VecDeque::new();
    let mut visited = HashSet::new();
    for &rpid in root_pids {
        if rpid > 0 && visited.insert(rpid) {
            queue.push_back(rpid);
        }
    }
    let mut entries = Vec::new();
    while let Some(pid) = queue.pop_front() {
        if entries.len() >= 256 {
            break;
        }
        if let Some((ppid, comm)) = bsd_by_pid.get(&pid) {
            let (program, args) = read_process_argv_sysctl(pid).unwrap_or_else(|| {
                (comm.clone(), Vec::new())
            });
            if !program.is_empty() {
                entries.push(PsProcEntry {
                    pid,
                    ppid: *ppid,
                    program,
                    args,
                });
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
    entries
}

/// Captures a descendant process snapshot via Darwin `proc_listallpids` + `PROC_PIDTBSDINFO`
/// (zero `ps` forks on macOS) and probes Layer B local transcript telemetry for tracked PTYs.
#[must_use]
pub fn probe_sessions_agent_telemetry(targets: &[SessionPollTarget]) -> Vec<LiveDataUpdate> {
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
        #[cfg(target_os = "macos")]
        {
            sample_descendant_proc_table(&root_pids)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Vec::new()
        }
    };
    let home = user_home_dir();
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let claude_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let mut full_meta = inspect_process_runtime_meta;
    let mut cwd_only = probe_process_cwd;
    let mut probes = TelemetryProbes {
        full_meta: &mut full_meta,
        cwd_only: Some(&mut cwd_only),
    };
    probe_sessions_agent_telemetry_with_probes(
        targets,
        &ps_procs,
        home.as_deref(),
        codex_home.as_deref(),
        claude_dir.as_deref(),
        current_unix_ms(),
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
pub fn map_auth_list_to_providers(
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
pub fn map_speak_dictations(result: &Map<String, Value>, now_unix_ms: u64) -> Vec<DictationEntry> {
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
pub fn map_ptyd_folders(result: &Map<String, Value>) -> Vec<LivePtyFolderMeta> {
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

/// Snapshot tuple returned by [`MetricsProbe`].
pub type SystemMetricsSnapshot = (
    Option<CpuSample>,
    Option<MemorySample>,
    Option<VolumesSample>,
);

/// Host CPU/RAM/SSD sampler callback for [`LiveDataPoller`].
pub type MetricsProbe = Box<dyn FnMut() -> SystemMetricsSnapshot + Send>;

type AgentTelemetryProbe = Box<dyn FnMut(&[SessionPollTarget]) -> Vec<LiveDataUpdate> + Send>;

/// Injectable workspace artifacts probe used by [`LiveDataPoller`] tests.
pub type WorkspaceArtifactsProbe = Box<
    dyn FnMut(&Path, &str, usize, &mut TccScopeGate) -> Result<Vec<ArtifactEntry>, (TccProtectedFolder, TccGateBlockReason)>
        + Send,
>;

/// Injectable workspace tickets probe used by [`LiveDataPoller`] tests.
pub type WorkspaceTicketsProbe = Box<
    dyn FnMut(&Path, &mut TccScopeGate) -> Result<IssuesRefresh, (TccProtectedFolder, TccGateBlockReason)>
        + Send,
>;

struct PollerSignal {
    shutdown: bool,
    paused: bool,
    refresh_gen: u64,
}

pub type LiveWakeCallback = Arc<dyn Fn() + Send + Sync>;

/// Background live-data poller for host metrics, local agent-session telemetry, workspace
/// artifacts (configurable `mux.artifacts_dir`), and workspace tickets (local or GitHub)
/// without ever stalling the render loop.
pub struct LiveDataPoller {
    rx: mpsc::Receiver<LiveDataUpdate>,
    session_targets: Arc<Mutex<Vec<SessionPollTarget>>>,
    active_workspace: Arc<Mutex<Option<(String, PathBuf)>>>,
    artifacts_dir: Arc<Mutex<String>>,
    tcc_gate: Arc<Mutex<TccScopeGate>>,
    single_owner_online: Arc<Mutex<(bool, bool)>>,
    wake_callback: Arc<Mutex<Option<LiveWakeCallback>>>,
    signal: Arc<(Mutex<PollerSignal>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl LiveDataPoller {
    /// Spawns the background live-data sampler (host metrics, local agent telemetry, workspace
    /// artifacts, and workspace tickets).
    #[must_use]
    pub fn spawn(_initial_cwd: PathBuf) -> Self {
        Self::spawn_system_default()
    }

    /// Compatibility entry point.
    #[must_use]
    pub fn spawn_with_owo_home(_initial_cwd: PathBuf, _owo_home: Option<PathBuf>) -> Self {
        Self::spawn_system_default()
    }

    /// Spawns the background sampler with an injected host-metrics probe (used by tests).
    #[must_use]
    pub fn spawn_with_metrics_probe(sample_metrics: MetricsProbe) -> Self {
        Self::spawn_with_metrics_probe_and_interval(sample_metrics, SYSTEM_METRICS_INTERVAL)
    }

    /// Spawns the background sampler with an injected host-metrics probe and custom metrics
    /// cadence (used by tests to prove pause/wake behavior across multiple intervals quickly).
    #[must_use]
    pub fn spawn_with_metrics_probe_and_interval(
        sample_metrics: MetricsProbe,
        metrics_interval: Duration,
    ) -> Self {
        Self::spawn_internal(
            sample_metrics,
            Box::new(|_| Vec::new()),
            Box::new(scan_workspace_artifacts_gated),
            Box::new(fetch_workspace_tickets_gated),
            TccScopeGate::new(),
            false,
            metrics_interval,
        )
    }

    /// Spawns a test poller with injectable workspace artifact/ticket probes and a deterministic
    /// [`TccScopeGate`] (zero host metrics/process sampling).
    #[must_use]
    pub fn spawn_with_workspace_probes(
        tcc_gate: TccScopeGate,
        probe_artifacts: WorkspaceArtifactsProbe,
        probe_tickets: WorkspaceTicketsProbe,
    ) -> Self {
        Self::spawn_internal(
            Box::new(|| (None, None, None)),
            Box::new(|_| Vec::new()),
            probe_artifacts,
            probe_tickets,
            tcc_gate,
            true,
            SYSTEM_METRICS_INTERVAL,
        )
    }

    fn spawn_system_default() -> Self {
        let mut prev_cpu_ticks: Option<Vec<[u32; 4]>> = None;
        Self::spawn_internal(
            Box::new(move || {
                (
                    sample_cpu_cores(&mut prev_cpu_ticks),
                    sample_memory(),
                    sample_volumes(),
                )
            }),
            Box::new(probe_sessions_agent_telemetry),
            Box::new(scan_workspace_artifacts_gated),
            Box::new(fetch_workspace_tickets_gated),
            TccScopeGate::new(),
            true,
            SYSTEM_METRICS_INTERVAL,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_internal(
        sample_metrics: MetricsProbe,
        probe_agent_telemetry: AgentTelemetryProbe,
        probe_artifacts: WorkspaceArtifactsProbe,
        probe_tickets: WorkspaceTicketsProbe,
        initial_tcc_gate: TccScopeGate,
        poll_workspace: bool,
        metrics_interval: Duration,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let session_targets = Arc::new(Mutex::new(Vec::new()));
        let active_workspace = Arc::new(Mutex::new(None));
        let artifacts_dir = Arc::new(Mutex::new(DEFAULT_ARTIFACTS_DIR.to_owned()));
        let tcc_gate = Arc::new(Mutex::new(initial_tcc_gate));
        let single_owner_online = Arc::new(Mutex::new((false, false)));
        let wake_callback: Arc<Mutex<Option<LiveWakeCallback>>> = Arc::new(Mutex::new(None));
        let signal = Arc::new((
            Mutex::new(PollerSignal {
                shutdown: false,
                paused: false,
                refresh_gen: 0,
            }),
            Condvar::new(),
        ));

        let worker_sessions = Arc::clone(&session_targets);
        let worker_workspace = Arc::clone(&active_workspace);
        let worker_artifacts_dir = Arc::clone(&artifacts_dir);
        let worker_tcc_gate = Arc::clone(&tcc_gate);
        let worker_owners = Arc::clone(&single_owner_online);
        let worker_wake = Arc::clone(&wake_callback);
        let worker_sig = Arc::clone(&signal);
        let handle = thread::Builder::new()
            .name("owo-mux-live-data".to_owned())
            .spawn(move || {
                run_live_data_loop(
                    tx,
                    worker_sessions,
                    worker_workspace,
                    worker_artifacts_dir,
                    worker_tcc_gate,
                    worker_owners,
                    worker_wake,
                    worker_sig,
                    sample_metrics,
                    probe_agent_telemetry,
                    probe_artifacts,
                    probe_tickets,
                    poll_workspace,
                    metrics_interval,
                );
            })
            .ok();

        Self {
            rx,
            session_targets,
            active_workspace,
            artifacts_dir,
            tcc_gate,
            single_owner_online,
            wake_callback,
            signal,
            handle,
        }
    }

    /// Registers a coalesced host wake callback invoked whenever a fresh live metrics update is
    /// enqueued so a visible parked Biome #1 window repaints immediately (`#596`).
    pub fn set_wake_callback(&self, callback: Option<LiveWakeCallback>) {
        if let Ok(mut guard) = self.wake_callback.lock() {
            *guard = callback;
        }
    }

    /// Overrides `$HOME` on the poller's [`TccScopeGate`] (tests).
    pub fn set_tcc_home_override(&self, home: Option<PathBuf>) {
        if let Ok(mut gate) = self.tcc_gate.lock() {
            gate.set_home_override(home);
        }
    }

    /// Updates tri-state DR status on the poller's [`TccScopeGate`].
    pub fn set_tcc_dr_state(&self, dr_state: TccDrState) {
        if let Ok(mut gate) = self.tcc_gate.lock() {
            gate.set_dr_state(dr_state);
        }
    }

    /// Updates DR stability on the poller's [`TccScopeGate`].
    pub fn set_tcc_dr_stable(&self, dr_stable: bool) {
        if let Ok(mut gate) = self.tcc_gate.lock() {
            gate.set_dr_stable(dr_stable);
        }
    }

    /// Synchronizes the poller's [`TccScopeGate`] from merged `permissions.local` rows.
    pub fn sync_tcc_from_permissions(&self, rows: &[PermissionHealthRow]) {
        if let Ok(mut gate) = self.tcc_gate.lock() {
            sync_tcc_gate_from_permissions(&mut gate, rows);
        }
    }

    /// Explicitly unlocks a paused TCC folder scope (only when `dr_stable == true`) and wakes
    /// the poller immediately so workspace scans resume cleanly.
    pub fn unlock_tcc_scope(&self, folder: TccProtectedFolder) -> bool {
        let unlocked = self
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
        if let Ok(mut owners) = self.single_owner_online.lock() {
            *owners = (auth_online, ptyd_online);
        }
    }

    /// Updates the active session `(session_id, cwd)` used for workspace artifacts and tickets
    /// polling, waking the background poller immediately when changed.
    pub fn set_active_workspace(&self, session_id: String, cwd: PathBuf) {
        let next = Some((session_id, cwd));
        if let Ok(mut guard) = self.active_workspace.lock() {
            if *guard != next {
                *guard = next;
                drop(guard);
                self.trigger_refresh();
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
        if let Ok(mut guard) = self.artifacts_dir.lock() {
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
        if let Ok(mut guard) = self.session_targets.lock() {
            if *guard != targets {
                *guard = targets;
            }
        }
    }

    /// Request immediate local sampling. The Control bridge handles explicit owner refreshes.
    pub fn trigger_refresh(&self) {
        let (lock, cvar) = &*self.signal;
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
        let (lock, cvar) = &*self.signal;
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
        self.signal.0.lock().ok().is_some_and(|g| g.paused)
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
        let (lock, cvar) = &*self.signal;
        if let Ok(mut guard) = lock.lock() {
            guard.shutdown = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn poller_is_shutdown(signal: &(Mutex<PollerSignal>, Condvar)) -> bool {
    signal.0.lock().ok().is_none_or(|g| g.shutdown)
}

fn fail_closed_lock_decision(cwd: &Path) -> TccGateDecision {
    let folder = TccProtectedFolder::classify(cwd);
    if folder.is_protected() {
        TccGateDecision::Paused {
            folder,
            reason: TccGateBlockReason::DrUnstable,
        }
    } else {
        TccGateDecision::Allowed
    }
}

fn emit_tcc_paused(
    tx: &mpsc::Sender<LiveDataUpdate>,
    last_paused_key: &mut Option<(String, PathBuf, TccProtectedFolder, TccGateBlockReason)>,
    session_id: &str,
    cwd: &Path,
    folder: TccProtectedFolder,
    reason: TccGateBlockReason,
) -> bool {
    let paused_key = (session_id.to_owned(), cwd.to_path_buf(), folder, reason);
    if last_paused_key.as_ref() != Some(&paused_key) {
        if tx
            .send(LiveDataUpdate::TccScopePaused {
                session_id: session_id.to_owned(),
                cwd: cwd.to_path_buf(),
                folder,
                reason,
            })
            .is_err()
        {
            return false;
        }
        *last_paused_key = Some(paused_key);
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn run_live_data_loop(
    tx: mpsc::Sender<LiveDataUpdate>,
    session_targets: Arc<Mutex<Vec<SessionPollTarget>>>,
    active_workspace: Arc<Mutex<Option<(String, PathBuf)>>>,
    artifacts_dir: Arc<Mutex<String>>,
    tcc_gate: Arc<Mutex<TccScopeGate>>,
    single_owner_online: Arc<Mutex<(bool, bool)>>,
    wake_callback: Arc<Mutex<Option<LiveWakeCallback>>>,
    signal: Arc<(Mutex<PollerSignal>, Condvar)>,
    mut sample_metrics: MetricsProbe,
    mut probe_agent_telemetry: AgentTelemetryProbe,
    mut probe_artifacts: WorkspaceArtifactsProbe,
    mut probe_tickets: WorkspaceTicketsProbe,
    poll_workspace: bool,
    metrics_interval: Duration,
) {
    let mut last_metrics_at: Option<Instant> = None;
    let mut last_agent_telemetry_at: Option<Instant> = None;
    let mut last_artifacts_at: Option<Instant> = None;
    let mut last_artifacts_key: Option<(String, PathBuf, String)> = None;
    let mut last_tickets_at: Option<Instant> = None;
    let mut last_tickets_key: Option<(String, PathBuf)> = None;
    let mut last_paused_key: Option<(String, PathBuf, TccProtectedFolder, TccGateBlockReason)> =
        None;
    let mut seen_refresh_gen: u64 = 0;

    loop {
        let (shutdown, current_refresh_gen) = {
            let (lock, cvar) = &*signal;
            let Ok(mut guard) = lock.lock() else {
                break;
            };
            while guard.paused && !guard.shutdown {
                guard = match cvar.wait(guard) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
            (guard.shutdown, guard.refresh_gen)
        };
        if shutdown {
            break;
        }
        let force_refresh = current_refresh_gen != seen_refresh_gen;
        seen_refresh_gen = current_refresh_gen;

        let now = Instant::now();
        let need_metrics = force_refresh
            || last_metrics_at.is_none_or(|t| now.saturating_duration_since(t) >= metrics_interval);
        if need_metrics {
            let (cpu, memory, volumes) = sample_metrics();
            if tx
                .send(LiveDataUpdate::SystemMetrics {
                    cpu,
                    memory,
                    volumes,
                })
                .is_err()
            {
                break;
            }
            if let Some(cb) = wake_callback.lock().ok().and_then(|g| g.clone()) {
                cb();
            }
            last_metrics_at = Some(Instant::now());
        }

        if poller_is_shutdown(&signal) {
            break;
        }

        let need_agent_telemetry = force_refresh
            || last_agent_telemetry_at
                .is_none_or(|t| now.saturating_duration_since(t) >= AGENT_TELEMETRY_INTERVAL);
        if need_agent_telemetry {
            let targets_snap = session_targets
                .lock()
                .ok()
                .map(|g| g.clone())
                .unwrap_or_default();
            if !targets_snap.is_empty() {
                for update in probe_agent_telemetry(&targets_snap) {
                    if tx.send(update).is_err() {
                        return;
                    }
                }
            }
            last_agent_telemetry_at = Some(Instant::now());
        }

        if poller_is_shutdown(&signal) {
            break;
        }

        if poll_workspace {
            let ws_snap = active_workspace.lock().ok().and_then(|g| g.clone());
            if let Some((session_id, cwd)) = ws_snap.filter(|(_, p)| !is_placeholder_cwd(p)) {
                let (auth_owner_online, ptyd_owner_online) = single_owner_online
                    .lock()
                    .ok()
                    .map(|g| *g)
                    .unwrap_or((false, false));

                let (gate_decision, gate_snapshot) = match tcc_gate.lock() {
                    Ok(mut g) => (g.gate_path(&cwd), Some(g.clone())),
                    Err(_) => (fail_closed_lock_decision(&cwd), None),
                };

                if let TccGateDecision::Paused { folder, reason } = gate_decision {
                    if !emit_tcc_paused(
                        &tx,
                        &mut last_paused_key,
                        &session_id,
                        &cwd,
                        folder,
                        reason,
                    ) {
                        break;
                    }
                } else {
                    last_paused_key = None;

                    if !ptyd_owner_online {
                        let art_dir = artifacts_dir
                            .lock()
                            .ok()
                            .map(|g| g.clone())
                            .unwrap_or_else(|| DEFAULT_ARTIFACTS_DIR.to_owned());
                        let art_key = (session_id.clone(), cwd.clone(), art_dir.clone());
                        let need_artifacts = force_refresh
                            || last_artifacts_key.as_ref() != Some(&art_key)
                            || last_artifacts_at.is_none_or(|t| {
                                now.saturating_duration_since(t) >= WORKSPACE_ARTIFACTS_INTERVAL
                            });
                        if need_artifacts {
                            // Never hold `tcc_gate.lock()` across filesystem scans.
                            let mut local_gate =
                                gate_snapshot.clone().unwrap_or_else(TccScopeGate::new);
                            let art_res = probe_artifacts(
                                &cwd,
                                &art_dir,
                                DEFAULT_MAX_ARTIFACTS,
                                &mut local_gate,
                            );
                            match art_res {
                                Ok(files) => {
                                    if let Ok(mut g) = tcc_gate.lock() {
                                        g.observe_success(&cwd);
                                    }
                                    if tx
                                        .send(LiveDataUpdate::SessionArtifacts {
                                            session_id: session_id.clone(),
                                            cwd: cwd.clone(),
                                            files,
                                        })
                                        .is_err()
                                    {
                                        break;
                                    }
                                    last_artifacts_key = Some(art_key);
                                    last_artifacts_at = Some(Instant::now());
                                }
                                Err((folder, reason)) => {
                                    if reason == TccGateBlockReason::EpermLatched {
                                        if let Ok(mut g) = tcc_gate.lock() {
                                            g.latch_eperm(folder);
                                        }
                                    }
                                    if !emit_tcc_paused(
                                        &tx,
                                        &mut last_paused_key,
                                        &session_id,
                                        &cwd,
                                        folder,
                                        reason,
                                    ) {
                                        break;
                                    }
                                }
                            }
                        }
                    }

                    if poller_is_shutdown(&signal) {
                        break;
                    }

                    // Re-check gate before ticket probe in case artifact probe just latched EPERM.
                    let (still_allowed, ticket_gate_snapshot) = match tcc_gate.lock() {
                        Ok(g) => (g.check_path(&cwd).is_allowed(), Some(g.clone())),
                        Err(_) => (fail_closed_lock_decision(&cwd).is_allowed(), None),
                    };

                    if still_allowed && !auth_owner_online {
                        let tkt_key = (session_id.clone(), cwd.clone());
                        let need_tickets = force_refresh
                            || last_tickets_key.as_ref() != Some(&tkt_key)
                            || last_tickets_at.is_none_or(|t| {
                                now.saturating_duration_since(t) >= GITHUB_ISSUES_INTERVAL
                            });
                        if need_tickets {
                            // Never hold `tcc_gate.lock()` across `git`/`gh` subprocesses.
                            let mut local_gate =
                                ticket_gate_snapshot.unwrap_or_else(TccScopeGate::new);
                            let tkt_res = probe_tickets(&cwd, &mut local_gate);
                            match tkt_res {
                                Ok(refresh) => {
                                    if let Ok(mut g) = tcc_gate.lock() {
                                        g.observe_success(&cwd);
                                    }
                                    if tx
                                        .send(LiveDataUpdate::SessionGithubIssues {
                                            session_id,
                                            cwd,
                                            refresh,
                                            updated_unix_ms: current_unix_ms(),
                                        })
                                        .is_err()
                                    {
                                        break;
                                    }
                                    last_tickets_key = Some(tkt_key);
                                    last_tickets_at = Some(Instant::now());
                                }
                                Err((folder, reason)) => {
                                    if reason == TccGateBlockReason::EpermLatched {
                                        if let Ok(mut g) = tcc_gate.lock() {
                                            g.latch_eperm(folder);
                                        }
                                    }
                                    if !emit_tcc_paused(
                                        &tx,
                                        &mut last_paused_key,
                                        &session_id,
                                        &cwd,
                                        folder,
                                        reason,
                                    ) {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if poller_is_shutdown(&signal) {
            break;
        }

        let (lock, cvar) = &*signal;
        if let Ok(guard) = lock.lock() {
            let _ = cvar.wait_timeout_while(guard, POLLER_SLEEP_SLICE, |s| {
                !s.shutdown && !s.paused && s.refresh_gen == seen_refresh_gen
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

/// Inspects `path` (following symlinks) and returns its [`BinaryIdentity`] if it is an existing,
/// executable regular file.
#[must_use]
pub fn inspect_executable_identity(path: &Path) -> Option<BinaryIdentity> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || (meta.mode() & 0o111) == 0 {
        return None;
    }
    let mtime_nanos = u32::try_from(meta.mtime_nsec()).unwrap_or(0);
    Some(BinaryIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        mtime_secs: meta.mtime(),
        mtime_nanos,
    })
}

/// Resolves `$OWO_HOME/global/releases/current/owo-mux` without hardcoding any machine paths.
#[must_use]
pub fn resolve_release_current_binary(owo_home_override: Option<&Path>) -> Option<PathBuf> {
    let base = owo_home_override
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("OWO_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".owo"))
        })?;
    Some(
        base.join("global")
            .join("releases")
            .join("current")
            .join("owo-mux"),
    )
}

#[derive(Debug, Clone)]
struct WatchedBinary {
    path: PathBuf,
    startup_identity: Option<BinaryIdentity>,
}

impl WatchedBinary {
    fn capture(path: PathBuf) -> Self {
        let startup_identity = inspect_executable_identity(&path);
        Self {
            path,
            startup_identity,
        }
    }

    fn has_changed(&self) -> bool {
        let Some(start) = self.startup_identity else {
            return false;
        };
        inspect_executable_identity(&self.path).is_some_and(|now| now != start)
    }

    fn is_executable_now(&self) -> bool {
        inspect_executable_identity(&self.path).is_some()
    }
}

/// Tracks startup `(dev, ino, mtime)` of `current_exe` and the release-channel symlink
/// (`$OWO_HOME/global/releases/current/owo-mux`) to detect on-disk binary updates for `Cmd+R`
/// and resolve the target binary for `Cmd+Shift+R`.
#[derive(Debug, Clone)]
pub struct BinaryWatch {
    primary_exe: Option<WatchedBinary>,
    release_exe: Option<WatchedBinary>,
}

impl BinaryWatch {
    /// Snapshots executable identities at process startup.
    #[must_use]
    pub fn capture(current_exe: Option<PathBuf>, release_exe: Option<PathBuf>) -> Self {
        let dedup_release = match (&current_exe, release_exe) {
            (Some(cur), Some(rel)) if cur == &rel => None,
            (_, rel) => rel,
        };
        Self {
            primary_exe: current_exe.map(WatchedBinary::capture),
            release_exe: dedup_release.map(WatchedBinary::capture),
        }
    }

    /// Returns the path to re-exec if a watched executable's `(dev, ino, mtime)` changed since
    /// startup (e.g., atomic `mv` replacement or `releases/current` symlink swap).
    #[must_use]
    pub fn updated_binary_path(&self) -> Option<PathBuf> {
        if let Some(ref rel) = self.release_exe {
            if rel.has_changed() {
                return Some(rel.path.clone());
            }
        }
        if let Some(ref primary) = self.primary_exe {
            if primary.has_changed() {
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
            if primary.is_executable_now() {
                return Some(primary.path.clone());
            }
        }
        if let Some(ref rel) = self.release_exe {
            if rel.is_executable_now() {
                return Some(rel.path.clone());
            }
        }
        None
    }
}

#[cfg(test)]
mod daemon_health_tests {
    use super::*;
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

        let mut sampler = DaemonProcessSampler::default();
        let t0 = Instant::now();
        let (rows0, speak_on) =
            map_service_health_to_daemons_with_sampler(health_map, true, Some(&mut sampler), t0);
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
            let t1 = t0 + Duration::from_millis(20);
            let (rows1, _) = map_service_health_to_daemons_with_sampler(
                health_map,
                true,
                Some(&mut sampler),
                t1,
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
            resolve_git_repo_root(&shared_sub),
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
            let self_cwd = probe_process_cwd(std::process::id());
            assert!(
                self_cwd.is_some(),
                "probe_process_cwd must resolve live CWD for current process"
            );
            let self_meta = inspect_process_runtime_meta(std::process::id());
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
        let mut probes = TelemetryProbes {
            full_meta: &mut full_meta,
            cwd_only: Some(&mut cwd_only),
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
        let mut probes = TelemetryProbes {
            full_meta: &mut full_meta,
            cwd_only: Some(&mut cwd_only),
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
        let mut probes = TelemetryProbes {
            full_meta: &mut full_meta,
            cwd_only: Some(&mut cwd_only),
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

        // Direct public entry point returns empty with zero `ps` spawns when all targets are explicit.
        let explicit_only = probe_sessions_agent_telemetry(&targets[..1]);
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

        let default_entries = scan_workspace_artifacts(&root, DEFAULT_ARTIFACTS_DIR, 10);
        assert_eq!(default_entries.len(), 1);
        assert_eq!(default_entries[0].title, "report.md");
        assert_eq!(default_entries[0].kind, "Markdown");

        let custom_entries = scan_workspace_artifacts(&root, "docs/out", 10);
        assert_eq!(custom_entries.len(), 1);
        assert_eq!(custom_entries[0].title, "diagram.png");
        assert_eq!(custom_entries[0].kind, "PNG");

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn live_data_poller_gates_protected_folders_with_zero_probes_and_consolidates_owners() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let fake_home = Path::new("/").join("home").join("alice");
        let docs_repo = fake_home.join("Documents").join("workspace").join("repo");
        let art_calls = Arc::new(AtomicUsize::new(0));
        let tkt_calls = Arc::new(AtomicUsize::new(0));
        let fail_eperm = Arc::new(AtomicBool::new(true));

        let art_calls_c = Arc::clone(&art_calls);
        let fail_eperm_c = Arc::clone(&fail_eperm);
        let tkt_calls_c = Arc::clone(&tkt_calls);

        let poller = LiveDataPoller::spawn_with_workspace_probes(
            TccScopeGate::with_home(Some(fake_home)),
            Box::new(move |cwd, _dir, _max, gate| {
                art_calls_c.fetch_add(1, Ordering::SeqCst);
                if fail_eperm_c.load(Ordering::SeqCst) {
                    let err = std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "Operation not permitted",
                    );
                    if let Some(folder) = gate.observe_io_error(cwd, &err) {
                        return Err((folder, TccGateBlockReason::EpermLatched));
                    }
                }
                gate.observe_success(cwd);
                Ok(Vec::new())
            }),
            Box::new(move |_cwd, _gate| {
                tkt_calls_c.fetch_add(1, Ordering::SeqCst);
                Ok(IssuesRefresh {
                    tickets: Vec::new(),
                    empty_message: "No open issues".to_owned(),
                })
            }),
        );

        let wait_for_pause = |expected: TccGateBlockReason| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                for upd in poller.drain_updates() {
                    if matches!(
                        upd,
                        LiveDataUpdate::TccScopePaused {
                            folder: TccProtectedFolder::Documents,
                            reason,
                            ..
                        } if reason == expected
                    ) {
                        return true;
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            false
        };

        let wait_for_metrics_tick = || {
            poller.trigger_refresh();
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                for upd in poller.drain_updates() {
                    if matches!(upd, LiveDataUpdate::SystemMetrics { .. }) {
                        return true;
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            false
        };

        poller.set_active_workspace("s1".to_owned(), docs_repo.clone());
        assert!(wait_for_pause(TccGateBlockReason::DrUnaudited));
        assert!(wait_for_metrics_tick());
        assert_eq!(art_calls.load(Ordering::SeqCst), 0);
        assert_eq!(tkt_calls.load(Ordering::SeqCst), 0);

        poller.set_tcc_dr_stable(false);
        poller.trigger_refresh();
        assert!(wait_for_pause(TccGateBlockReason::DrUnstable));
        assert_eq!(art_calls.load(Ordering::SeqCst), 0);
        assert_eq!(tkt_calls.load(Ordering::SeqCst), 0);

        poller.set_tcc_dr_stable(true);
        poller.trigger_refresh();
        assert!(wait_for_pause(TccGateBlockReason::PermissionUnapproved));
        assert_eq!(art_calls.load(Ordering::SeqCst), 0);
        assert_eq!(tkt_calls.load(Ordering::SeqCst), 0);

        assert!(poller.unlock_tcc_scope(TccProtectedFolder::Documents));
        assert!(wait_for_pause(TccGateBlockReason::EpermLatched));
        assert_eq!(art_calls.load(Ordering::SeqCst), 1);
        assert_eq!(tkt_calls.load(Ordering::SeqCst), 0);
        assert!(wait_for_metrics_tick());
        assert_eq!(art_calls.load(Ordering::SeqCst), 1);

        fail_eperm.store(false, Ordering::SeqCst);
        assert!(poller.unlock_tcc_scope(TccProtectedFolder::Documents));
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && tkt_calls.load(Ordering::SeqCst) == 0 {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(art_calls.load(Ordering::SeqCst), 2);
        assert_eq!(tkt_calls.load(Ordering::SeqCst), 1);

        // Partial and full single-owner consolidation.
        poller.set_single_owner_online(true, false);
        assert!(wait_for_metrics_tick());
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && art_calls.load(Ordering::SeqCst) < 3 {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(art_calls.load(Ordering::SeqCst), 3);
        assert_eq!(tkt_calls.load(Ordering::SeqCst), 1);

        poller.set_single_owner_online(false, true);
        assert!(wait_for_metrics_tick());
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && tkt_calls.load(Ordering::SeqCst) < 2 {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(art_calls.load(Ordering::SeqCst), 3);
        assert_eq!(tkt_calls.load(Ordering::SeqCst), 2);

        poller.set_single_owner_online(true, true);
        assert!(wait_for_metrics_tick());
        assert_eq!(art_calls.load(Ordering::SeqCst), 3);
        assert_eq!(tkt_calls.load(Ordering::SeqCst), 2);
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
            scan_workspace_artifacts_gated(&docs_repo, DEFAULT_ARTIFACTS_DIR, 10, &mut gate),
            Err((TccProtectedFolder::Documents, TccGateBlockReason::DrUnaudited))
        );
        assert_eq!(
            scan_workspace_artifacts_gated(&sym_into_docs, DEFAULT_ARTIFACTS_DIR, 10, &mut gate),
            Err((TccProtectedFolder::Documents, TccGateBlockReason::DrUnaudited))
        );
        assert_eq!(
            fetch_workspace_tickets_gated(&docs_repo, &mut gate),
            Err((TccProtectedFolder::Documents, TccGateBlockReason::DrUnaudited))
        );
        assert_eq!(
            fetch_workspace_tickets_gated(&sym_into_docs, &mut gate),
            Err((TccProtectedFolder::Documents, TccGateBlockReason::DrUnaudited))
        );

        gate.set_dr_stable(false);
        assert_eq!(
            fetch_workspace_tickets_gated(&docs_repo, &mut gate),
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
            fetch_workspace_tickets_gated(&docs_repo, &mut gate),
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
        let arts = scan_workspace_artifacts_gated(&docs_repo, DEFAULT_ARTIFACTS_DIR, 10, &mut gate)
            .map_err(|e| format!("unexpected pause: {e:?}"))?;
        assert_eq!(arts.len(), 1);
        let tkts = fetch_workspace_tickets_gated(&docs_repo, &mut gate)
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

        let local = scan_local_tickets(&root);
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
        let dir_tickets = scan_local_tickets(&root).unwrap_or_default();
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
            let procs = sample_descendant_proc_table(&[self_pid]);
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
                let ancestor_procs = sample_descendant_proc_table(&[parent_pid]);
                assert!(
                    ancestor_procs.iter().any(|p| p.pid == parent_pid)
                        && ancestor_procs.iter().any(|p| p.pid == self_pid)
                        && ancestor_procs.iter().any(|p| p.pid == child_pid),
                    "proc_listallpids must preserve older same-user ancestor pid {parent_pid} and descendants"
                );
            }
        }

        let live_src = include_str!("live_data.rs");
        let forbidden_ps = concat!("run_readonly_cli(\"p", "s\"");
        let forbidden_cmd_ps = concat!("Command::new(\"p", "s\"");
        assert!(!live_src.contains(forbidden_ps), "live_data.rs must not fork ps");
        assert!(!live_src.contains(forbidden_cmd_ps), "live_data.rs must not fork ps");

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
            Some(&mut sampler),
            Instant::now(),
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

        assert!(!workspace_has_ticket_source(&plain));
        assert!(workspace_has_ticket_source(&with_tracker));
        assert!(workspace_has_ticket_source(&with_tickets_dir));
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

        let sample_calls = Arc::new(AtomicUsize::new(0));
        let wake_calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&sample_calls);
        let wake_counter = Arc::clone(&wake_calls);
        // Use a 50ms test interval so pausing for 260ms spans >5 poll periods while staying fast.
        let poller = LiveDataPoller::spawn_with_metrics_probe_and_interval(
            Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                (
                    Some(CpuSample {
                        overall_pct: 25,
                        per_core: vec![25, 25],
                        p_core_count: 1,
                        e_core_count: 1,
                        p_core_pct: Some(30),
                        e_core_pct: Some(20),
                    }),
                    None,
                    None,
                )
            }),
            Duration::from_millis(50),
        );
        poller.set_wake_callback(Some(Arc::new(move || {
            wake_counter.fetch_add(1, Ordering::SeqCst);
        })));

        // Wait for initial sample to land.
        let deadline = Instant::now() + Duration::from_secs(2);
        while sample_calls.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(sample_calls.load(Ordering::SeqCst) >= 1);
        let _ = poller.drain_updates();

        // Pause poller (`window occluded / minimized`): must park across >5 poll intervals with zero wakeups.
        poller.set_paused(true);
        assert!(poller.is_paused());
        thread::sleep(Duration::from_millis(30));
        let count_while_paused = sample_calls.load(Ordering::SeqCst);
        let wakes_while_paused = wake_calls.load(Ordering::SeqCst);
        // Triggering refresh while paused must NOT wake sampling until resumed.
        poller.trigger_refresh();
        thread::sleep(Duration::from_millis(260));
        assert_eq!(
            sample_calls.load(Ordering::SeqCst),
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
        let resume_deadline = Instant::now() + Duration::from_secs(2);
        while (sample_calls.load(Ordering::SeqCst) == count_while_paused
            || wake_calls.load(Ordering::SeqCst) == wakes_while_paused)
            && Instant::now() < resume_deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            sample_calls.load(Ordering::SeqCst) > count_while_paused,
            "resuming LiveDataPoller must immediately sample fresh host metrics"
        );
        assert!(
            wake_calls.load(Ordering::SeqCst) > wakes_while_paused,
            "fresh live metrics must invoke host wake callback so parked Biome #1 repaints"
        );
        Ok(())
    }
}
