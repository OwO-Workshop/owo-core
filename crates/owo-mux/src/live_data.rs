//! Real host telemetry, workspace files, GitHub issues, and daemon RPC parsers for live
//! `owo-mux` dogfooding mode (`OwO-Workshop/owo-core-v2#95`, Pillar 6 Truthful Omission).
//!
//! All blocking OS/subprocess sampling runs off the AppKit render thread inside
//! [`LiveDataPoller`], delivering non-blocking [`LiveDataUpdate`] messages over an `mpsc`
//! channel. Zero IP networking, zero credential/SSH reads (`RULE-036`), and zero machine-specific
//! path literals (`ADR-0002`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use owo_ctl::agent_profile::{
    canonical_profile_id, detect_agent_profile, parse_agy_usage_json, parse_usage_txt,
    probe_local_ctx_for_profile, profile_by_id, read_tail_bounded_nofollow, split_command_line,
    AgentProfile, LocalSessionProbe, ProviderQuotaReading, MAX_LOCAL_TELEMETRY_READ_BYTES,
};
use owo_ctl::{ArtifactKind, ArtifactRef};
use serde_json::{Map, Value};

use crate::monitor_wire::DaemonHealthRow;
use crate::left_rail::SessionLinkState;
use crate::right_panel::{ArtifactEntry, DictationEntry, TicketEntry};
use crate::top_bar::{AuthProviderStatus, AuthProviderSummary};

/// Default bounded byte cap when reading inline previews in the Right Panel Artifacts tab.
pub const DEFAULT_FILE_PREVIEW_MAX_BYTES: usize = 6 * 1024;

/// Maximum number of OwO artifacts returned for the Right Panel Artifacts tab.
pub const DEFAULT_MAX_ARTIFACTS: usize = 25;

const SYSTEM_METRICS_INTERVAL: Duration = Duration::from_millis(1_500);
const WORKSPACE_FILES_INTERVAL: Duration = Duration::from_secs(5);
const CLI_AUTH_INTERVAL: Duration = Duration::from_secs(30);
const AGENT_TELEMETRY_INTERVAL: Duration = Duration::from_secs(2);
const PROVIDER_QUOTA_INTERVAL: Duration = Duration::from_secs(30);
/// Background polling interval for live GitHub issues (`OwO-Workshop/owo-core-v2#120`).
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

/// Canonical OwO v2 daemon `(service_id, display_name)` table for the System Monitor fleet.
pub const CANONICAL_DAEMONS: [(&str, &str); 7] = [
    ("owod", "owod"),
    ("ptyd", "owo-ptyd"),
    ("auth", "owo-authd"),
    ("buddy", "owo-buddyd"),
    ("hw", "owo-hw-broker"),
    ("speak", "owo-speak"),
    ("macros", "owo-macros"),
];

/// Per-core and overall CPU utilization sample (`0..=100` percent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuSample {
    pub overall_pct: u8,
    pub per_core: Vec<u8>,
}

/// Real host RAM breakdown in GiB and overall used percentage.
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

/// Result of a background `gh issue list` refresh.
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
    },
    ProviderQuota(ProviderQuotaReading),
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

/// Formats an elapsed duration in seconds into a compact relative age (`just now`, `2m`, `1h`, `3d`).
#[must_use]
pub fn format_relative_age(elapsed_secs: u64) -> String {
    if elapsed_secs < 60 {
        "just now".to_owned()
    } else if elapsed_secs < 3_600 {
        format!("{}m", elapsed_secs / 60)
    } else if elapsed_secs < 86_400 {
        format!("{}h", elapsed_secs / 3_600)
    } else {
        format!("{}d", elapsed_secs / 86_400)
    }
}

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

/// Pure helper computing per-core and overall CPU percentages from raw `[user, sys, idle, nice]`
/// tick arrays and optional previous tick baseline.
#[must_use]
pub fn compute_cpu_sample(current: &[[u32; 4]], prev: Option<&[[u32; 4]]>) -> Option<CpuSample> {
    if current.is_empty() {
        return None;
    }
    let use_delta = prev.is_some_and(|p| p.len() == current.len());
    let mut per_core = Vec::with_capacity(current.len());
    let mut sum_busy = 0u64;
    let mut sum_total = 0u64;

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
    }

    let overall_pct = sum_busy
        .saturating_mul(100)
        .checked_div(sum_total)
        .map_or(0, |v| v.min(100) as u8);
    Some(CpuSample {
        overall_pct,
        per_core,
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

    use super::{compute_cpu_sample, CpuSample, MemorySample};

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
        let sample = compute_cpu_sample(&cur, prev.as_deref());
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
        let active_bytes = u64::from(vm.active_count).saturating_mul(page_size);
        let wired_bytes = u64::from(vm.wire_count).saturating_mul(page_size);
        let compressor_bytes = u64::from(vm.compressor_page_count).saturating_mul(page_size);
        let cached_bytes = u64::from(vm.external_page_count)
            .saturating_add(u64::from(vm.purgeable_count))
            .saturating_mul(page_size);
        let used_bytes = active_bytes
            .saturating_add(wired_bytes)
            .saturating_add(compressor_bytes)
            .min(total_bytes);
        let used_pct = used_bytes
            .saturating_mul(100)
            .checked_div(total_bytes)
            .map_or(0, |v| v.min(100) as u8);
        let gib = (1024.0_f64 * 1024.0 * 1024.0) as f32;
        Some(MemorySample {
            used_pct,
            active_gb: (active_bytes as f32) / gib,
            wired_gb: (wired_bytes as f32) / gib,
            cached_gb: (cached_bytes as f32) / gib,
            total_gb: ((total_bytes as f32) / gib).max(1.0),
        })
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
        let Some(num) = obj.get("number").and_then(Value::as_u64) else {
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
            id: format!("#{num}"),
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

/// Executes `gh issue list --state open --limit 25 --json number,title,state,labels,body,url`
/// inside the enclosing git repository root of `cwd` (intended for background thread execution,
/// never the UI thread). Fails closed cleanly when `cwd` is outside a git repository.
#[must_use]
pub fn fetch_github_issues(cwd: &Path) -> IssuesRefresh {
    let Some(repo_root) = resolve_git_repo_root(cwd) else {
        return IssuesRefresh {
            tickets: Vec::new(),
            empty_message: "Not a GitHub repo or gh unavailable".to_owned(),
        };
    };
    let output = Command::new("gh")
        .args([
            "issue",
            "list",
            "--state",
            "open",
            "--limit",
            "25",
            "--json",
            "number,title,state,labels,body,url",
        ])
        .current_dir(&repo_root)
        .output();

    let Ok(out) = output else {
        return IssuesRefresh {
            tickets: Vec::new(),
            empty_message: "Not a GitHub repo or gh unavailable".to_owned(),
        };
    };
    if !out.status.success() {
        return IssuesRefresh {
            tickets: Vec::new(),
            empty_message: "Not a GitHub repo or gh unavailable".to_owned(),
        };
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    match parse_gh_issues_json(&stdout, None) {
        Ok(tickets) if tickets.is_empty() => IssuesRefresh {
            tickets,
            empty_message: "No open issues".to_owned(),
        },
        Ok(tickets) => IssuesRefresh {
            tickets,
            empty_message: String::new(),
        },
        Err(_) => IssuesRefresh {
            tickets: Vec::new(),
            empty_message: "Not a GitHub repo or gh unavailable".to_owned(),
        },
    }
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

/// Returns a display kind for supported OwO artifact files, or `None` for non-artifact files.
#[must_use]
pub fn artifact_kind_from_path(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html" | "htm") => Some("HTML"),
        Some("md" | "markdown") => Some("Markdown"),
        Some("txt") => Some("Text"),
        Some("png") => Some("PNG"),
        Some("json") => Some("JSON"),
        Some("pdf") => Some("PDF"),
        _ => None,
    }
}

/// Returns `true` when clicking `path` should trigger an external open action (`.html`/`.png`/`.pdf`)
/// rather than an inline UTF-8 text preview (`.md`/`.txt`/`.json`).
#[must_use]
pub fn is_external_open_artifact(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("html" | "htm" | "png" | "pdf")
    )
}

/// Reads a bounded, binary-safe UTF-8 lossy preview of `path` (capped at `max_bytes`).
#[must_use]
pub fn read_file_preview(path: &Path, max_bytes: usize) -> String {
    let Ok(meta) = fs::metadata(path) else {
        return "[File unavailable]".to_owned();
    };
    if meta.is_dir() {
        return "[Directory]".to_owned();
    }
    let cap = max_bytes.clamp(64, 64 * 1024);
    let Ok(file) = File::open(path) else {
        return "[Unable to read file]".to_owned();
    };
    let mut buf = Vec::with_capacity(cap.min(meta.len() as usize));
    if file.take(cap as u64).read_to_end(&mut buf).is_err() {
        return "[Unable to read file]".to_owned();
    }
    if buf.is_empty() {
        return "[Empty file]".to_owned();
    }
    let check_len = buf.len().min(512);
    if buf[..check_len].contains(&0u8) {
        return format!("[Binary file — {} bytes]", meta.len());
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if (meta.len() as usize) > buf.len() {
        text.push_str("\n… [truncated]");
    }
    text
}

fn collect_artifacts_from_dir(
    dir: &Path,
    seen_paths: &mut HashSet<PathBuf>,
    items: &mut Vec<(SystemTime, String, &'static str, PathBuf)>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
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
        // Skip symlinks (e.g. `latest.html`), subdirectories, and special files.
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

fn finalize_artifact_entries(
    mut items: Vec<(SystemTime, String, &'static str, PathBuf)>,
    max_items: usize,
) -> Vec<ArtifactEntry> {
    let now = SystemTime::now();
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    items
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
        .collect()
}

fn sanitize_session_dir_component(session_id: &str) -> Option<&str> {
    let trimmed = session_id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.starts_with('.')
        || trimmed.contains("..")
    {
        return None;
    }
    if trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        Some(trimmed)
    } else {
        None
    }
}

/// Scans an OwO artifacts directory (`$OWO_HOME/artifacts/`) for real artifact files
/// (`.html`, `.md`, `.txt`, `.png`, `.json`, `.pdf`), skipping dotfiles, directories, symlinks,
/// and non-artifact files, sorted newest-first with real relative ages.
#[must_use]
pub fn scan_artifacts_dir(artifacts_dir: &Path, max_items: usize) -> Vec<ArtifactEntry> {
    if max_items == 0 {
        return Vec::new();
    }
    let mut seen_paths = HashSet::new();
    let mut items = Vec::new();
    collect_artifacts_from_dir(artifacts_dir, &mut seen_paths, &mut items);
    finalize_artifact_entries(items, max_items)
}

/// Scans only the artifact directories scoped to `session_id` and its `session_cwd`:
/// - `$OWO_HOME/artifacts/<session_id>/` (session-specific artifacts),
/// - `<session_cwd>/.owo/artifacts/<session_id>/` and `<workspace_root>/.owo/artifacts/<session_id>/`,
/// - `<session_cwd>/.owo/artifacts/`, `<workspace_root>/.owo/artifacts/`, and `<workspace_root>/artifacts/`
///   (top-level regular files only; other sessions' subdirectories are never traversed).
///
/// Fails closed on invalid/traversal session identifiers and never mixes global unrelated files.
#[must_use]
pub fn scan_session_artifacts(
    session_id: &str,
    session_cwd: &Path,
    owo_home_override: Option<&Path>,
    max_items: usize,
) -> Vec<ArtifactEntry> {
    if max_items == 0 {
        return Vec::new();
    }
    let workspace_root = resolve_workspace_root(session_cwd);
    let mut candidate_dirs: Vec<PathBuf> = Vec::with_capacity(6);
    if let Some(safe_sid) = sanitize_session_dir_component(session_id) {
        if let Some(owo_artifacts) = resolve_artifacts_dir(owo_home_override) {
            candidate_dirs.push(owo_artifacts.join(safe_sid));
        }
        candidate_dirs.push(session_cwd.join(".owo").join("artifacts").join(safe_sid));
        candidate_dirs.push(workspace_root.join(".owo").join("artifacts").join(safe_sid));
    }
    candidate_dirs.push(session_cwd.join(".owo").join("artifacts"));
    candidate_dirs.push(workspace_root.join(".owo").join("artifacts"));
    candidate_dirs.push(workspace_root.join("artifacts"));

    let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut items: Vec<(SystemTime, String, &'static str, PathBuf)> = Vec::new();
    for dir in candidate_dirs {
        let Ok(canon_dir) = fs::canonicalize(&dir) else {
            continue;
        };
        if !visited_dirs.insert(canon_dir) {
            continue;
        }
        collect_artifacts_from_dir(&dir, &mut seen_paths, &mut items);
    }
    finalize_artifact_entries(items, max_items)
}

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
        None => fs::symlink_metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
            .map_or_else(
                || "just now".to_owned(),
                |d| format_relative_age(d.as_secs()),
            ),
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

/// Opens a validated external artifact file (`.html`, `.png`, `.pdf`) non-blockingly via the OS
/// viewer, failing closed on relative paths, `..` traversal, symlinks, or non-artifact extensions.
pub fn open_artifact_externally(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("artifact path must be absolute".to_owned());
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err("artifact path must not contain relative segments".to_owned());
    }
    if !is_external_open_artifact(path) {
        return Err("unsupported external artifact extension".to_owned());
    }
    let meta = fs::symlink_metadata(path).map_err(|e| format!("artifact unavailable: {e}"))?;
    if !meta.file_type().is_file() {
        return Err("artifact path must be a regular non-symlink file".to_owned());
    }

    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg("--").arg(path);
        c
    };
    #[cfg(not(target_os = "macos"))]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(path);
        c
    };

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch artifact opener: {e}"))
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
    let mut by_id: BTreeMap<String, (bool, f32, u32, Option<u32>)> = BTreeMap::new();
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
            // `owo-hw-broker` registers as `service_id = "hw"`; keep `"hw-broker"` as a fallback alias.
            let sid = if raw_sid == "hw-broker" {
                "hw"
            } else {
                raw_sid
            };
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

            let replace = raw_sid == sid
                || by_id
                    .get(sid)
                    .is_none_or(|(prev_online, _, _, _)| !*prev_online && online);
            if replace {
                by_id.insert(sid.to_owned(), (online, cpu_pct, mem_mb, pid));
            }
        }
    }

    let hub_pid = result
        .get("hub_pid")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&p| p > 0);
    let mut live_pids: HashSet<u32> = HashSet::new();

    let mut rows = Vec::with_capacity(CANONICAL_DAEMONS.len());
    for (sid, display) in CANONICAL_DAEMONS {
        let (online, mut cpu_pct, mut mem_mb, pid) = if sid == "owod" {
            by_id.get("owod").copied().map_or(
                (owod_online, 0.0, 0, hub_pid),
                |(on, c, m, p)| (on, c, m, p.or(hub_pid)),
            )
        } else {
            by_id.get(sid).copied().unwrap_or((false, 0.0, 0, None))
        };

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
            name: display.to_owned(),
            online,
            cpu_pct,
            mem_mb,
        });
    }
    if let Some(proc_sampler) = sampler {
        proc_sampler.retain_pids(&live_pids);
    }
    let speak_online = by_id.get("speak").is_some_and(|(on, _, _, _)| *on);
    (rows, speak_online)
}

fn auth_provider_meta(id: &str) -> (&'static str, &'static str, u8) {
    match id {
        "gh" | "github" => ("GH", "GitHub CLI & SSH signing", 1),
        "aws" => ("AWS", "AWS SSO / STS session", 1),
        "ts" | "tailscale" => ("TS", "Tailscale mesh identity", 1),
        "agy" | "gemini" => ("AGY", "Antigravity agent OAuth", 2),
        "claude" => ("Claude", "Claude Code CLI session", 2),
        "codex" => ("Codex", "OpenAI Codex CLI token", 3),
        "kimi" => ("Kimi", "Kimi agent CLI token", 2),
        "grok" => ("Grok", "Grok agent CLI token", 2),
        _ => ("Auth", "Fleet auth provider", 2),
    }
}

fn contains_secret_marker(raw: &str) -> bool {
    let low = raw.to_ascii_lowercase();
    [
        "token:",
        "bearer ",
        "ya29.",
        "gho_",
        "ghp_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "tskey-",
        "nodekey:",
        "mkey:",
        "privkey:",
    ]
    .iter()
    .any(|marker| low.contains(marker))
}

/// Normalizes fleet auth provider aliases (`gh`/`github`, `agy`/`gemini`, `ts`/`tailscale`)
/// case-insensitively so CLI probes, `owo-authd`, and Settings `auth.enabled_providers` match.
#[must_use]
pub fn canonical_auth_provider_key(id: &str) -> String {
    match id.trim().to_ascii_lowercase().as_str() {
        "gh" | "github" => "github".to_owned(),
        "agy" | "gemini" => "gemini".to_owned(),
        "ts" | "tailscale" => "tailscale".to_owned(),
        other => other.to_owned(),
    }
}

/// Pure parser for read-only `agy login --status` output (`OwO-Workshop/owo-core-v2#108`).
/// Never reads credential files and strips any secret-bearing lines.
#[must_use]
pub fn parse_agy_auth_status(exit_ok: bool, output: &str) -> AuthProviderSummary {
    let (status, profile, ttl_label) = if exit_ok {
        let parsed = output.lines().find_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || contains_secret_marker(trimmed) {
                return None;
            }
            let low = trimmed.to_ascii_lowercase();
            let prefix = "signed in as ";
            let idx = low.find(prefix)?;
            let mut rest = trimmed.get(idx + prefix.len()..)?.trim();
            rest = rest.trim_end_matches('.');
            if rest.ends_with(')') {
                if let Some((head, _)) = rest.rsplit_once(" (") {
                    rest = head.trim();
                }
            }
            let account = rest.trim_end_matches('.').trim();
            if account.is_empty() || contains_secret_marker(account) {
                None
            } else {
                Some(account.to_owned())
            }
        });
        (
            AuthProviderStatus::Fresh,
            parsed.unwrap_or_else(|| "signed in".to_owned()),
            "cli",
        )
    } else {
        let profile = if output.trim().eq_ignore_ascii_case("not installed") {
            "not installed".to_owned()
        } else {
            "not signed in".to_owned()
        };
        (AuthProviderStatus::NeedsLogin, profile, "—")
    };

    AuthProviderSummary {
        id: "gemini".to_owned(),
        label: "Gemini (agy)".to_owned(),
        description: "Gemini / Antigravity CLI OAuth".to_owned(),
        tier: 2,
        profiles: vec![profile.clone()],
        profile,
        status,
        ttl_label: ttl_label.to_owned(),
        enabled: true,
    }
}

/// Pure parser for read-only `gh auth status` stdout+stderr output (`OwO-Workshop/owo-core-v2#108`).
/// Completely ignores `Token:` lines so credentials never enter UI state.
#[must_use]
pub fn parse_gh_auth_status(exit_ok: bool, output: &str) -> AuthProviderSummary {
    let (status, profile, profiles, ttl_label) = if exit_ok {
        let mut parsed_accounts: Vec<String> = Vec::new();
        let mut last_account: Option<String> = None;
        let mut active_account: Option<String> = None;

        for line in output.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let low = trimmed.to_ascii_lowercase();
            if low.contains("token:")
                || low.starts_with("- token")
                || low.starts_with("token")
                || contains_secret_marker(trimmed)
            {
                continue;
            }
            if let Some(idx) = low.find("logged in to ") {
                let rest = trimmed
                    .get(idx + "logged in to ".len()..)
                    .unwrap_or_default();
                let mut tokens = rest.split_whitespace();
                let _host = tokens.next();
                let keyword = tokens.next().map(str::to_ascii_lowercase);
                if matches!(keyword.as_deref(), Some("account" | "as")) {
                    if let Some(raw_user) = tokens.next() {
                        let user = raw_user.trim_matches(|c: char| {
                            matches!(c, '.' | ',' | ';' | ':' | '(' | ')' | '\'' | '"')
                        });
                        if !user.is_empty() && !contains_secret_marker(user) {
                            let owned = user.to_owned();
                            if !parsed_accounts.iter().any(|p| p == &owned) {
                                parsed_accounts.push(owned.clone());
                            }
                            last_account = Some(owned);
                        }
                    }
                }
            } else if low.contains("active account:") && low.contains("true") {
                if let Some(ref acct) = last_account {
                    active_account = Some(acct.clone());
                }
            }
        }

        let active = active_account
            .or_else(|| parsed_accounts.first().cloned())
            .unwrap_or_else(|| "signed in".to_owned());
        if parsed_accounts.is_empty() {
            parsed_accounts.push(active.clone());
        }
        (AuthProviderStatus::Fresh, active, parsed_accounts, "cli")
    } else {
        let profile = if output.trim().eq_ignore_ascii_case("not installed") {
            "not installed".to_owned()
        } else {
            "not signed in".to_owned()
        };
        (
            AuthProviderStatus::NeedsLogin,
            profile.clone(),
            vec![profile],
            "—",
        )
    };

    AuthProviderSummary {
        id: "github".to_owned(),
        label: "GitHub (gh)".to_owned(),
        description: "GitHub CLI authentication".to_owned(),
        tier: 1,
        profile,
        profiles,
        status,
        ttl_label: ttl_label.to_owned(),
        enabled: true,
    }
}

/// Pure parser for read-only `tailscale status --json` output (`OwO-Workshop/owo-core-v2#108`).
/// Reads only `BackendState`, `Self.HostName`, and `CurrentTailnet.Name`; never stores keys or `AuthURL`.
#[must_use]
pub fn parse_tailscale_auth_status(exit_ok: bool, stdout: &str) -> AuthProviderSummary {
    let (status, profile, ttl_label) = if !exit_ok {
        let profile = if stdout.trim().eq_ignore_ascii_case("not installed") {
            "not installed".to_owned()
        } else {
            "not signed in".to_owned()
        };
        (AuthProviderStatus::NeedsLogin, profile, "—")
    } else if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(stdout) {
        let host = obj
            .get("Self")
            .and_then(Value::as_object)
            .and_then(|s| s.get("HostName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !contains_secret_marker(s));
        let tailnet = obj
            .get("CurrentTailnet")
            .and_then(Value::as_object)
            .and_then(|t| t.get("Name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !contains_secret_marker(s));
        let host_label = match (host, tailnet) {
            (Some(h), Some(t)) => Some(format!("{h} · {t}")),
            (Some(h), None) => Some(h.to_owned()),
            (None, Some(t)) => Some(t.to_owned()),
            (None, None) => None,
        };
        match obj
            .get("BackendState")
            .and_then(Value::as_str)
            .map(str::trim)
        {
            Some("Running") => (
                AuthProviderStatus::Fresh,
                host_label.unwrap_or_else(|| "connected".to_owned()),
                "cli",
            ),
            Some("Starting") => (
                AuthProviderStatus::Expiring,
                host_label.unwrap_or_else(|| "starting".to_owned()),
                "—",
            ),
            Some("Stopped") => (AuthProviderStatus::NeedsLogin, "stopped".to_owned(), "—"),
            _ => (
                AuthProviderStatus::NeedsLogin,
                "not signed in".to_owned(),
                "—",
            ),
        }
    } else {
        (
            AuthProviderStatus::NeedsLogin,
            "unavailable".to_owned(),
            "—",
        )
    };

    AuthProviderSummary {
        id: "tailscale".to_owned(),
        label: "Tailscale".to_owned(),
        description: "Tailscale mesh identity".to_owned(),
        tier: 1,
        profiles: vec![profile.clone()],
        profile,
        status,
        ttl_label: ttl_label.to_owned(),
        enabled: true,
    }
}

/// Merges CLI-probed providers with `owo-authd` `auth.list` providers without duplicates.
/// Matches canonical provider aliases (`gemini`/`agy`, `github`/`gh`, `tailscale`/`ts`) case-insensitively,
/// letting `owo-authd` entries override matching CLI entries while keeping unmatched providers visible.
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

fn combine_stdout_stderr(stdout: &str, stderr: &str) -> String {
    if stderr.is_empty() {
        stdout.to_owned()
    } else if stdout.is_empty() {
        stderr.to_owned()
    } else {
        format!("{stdout}\n{stderr}")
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

/// Walks `procs` starting at `root_pid` and returns the deepest descendant process matching a
/// specific coding-agent [`AgentProfile`] (plus its argv for `--resume` / `--conversation`
/// extraction). Returns `None` when the subtree contains only plain shells/utilities.
#[must_use]
pub fn resolve_descendant_agent_process(
    root_pid: u32,
    procs: &[PsProcEntry],
) -> Option<(&'static dyn AgentProfile, Vec<String>)> {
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

    let mut queue = std::collections::VecDeque::new();
    let mut visited = HashSet::new();
    queue.push_back(root_pid);
    visited.insert(root_pid);

    let mut matched: Option<(&'static dyn AgentProfile, Vec<String>)> = None;
    let mut steps = 0usize;
    while let Some(pid) = queue.pop_front() {
        steps += 1;
        if steps > 128 {
            break;
        }
        if let Some(entry) = by_pid.get(&pid) {
            let profile = detect_agent_profile(&entry.program, &entry.args, None);
            if profile.id() != "generic_shell" {
                matched = Some((profile, entry.args.clone()));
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
    matched
}

/// Pure testable Layer B session telemetry probe using a pre-captured `ps` snapshot and explicit
/// directory overrides (zero subprocesses, zero credentials).
#[must_use]
pub fn probe_sessions_agent_telemetry_with_ps(
    targets: &[SessionPollTarget],
    ps_procs: &[PsProcEntry],
    home_dir: Option<&Path>,
    codex_home: Option<&Path>,
    claude_config_dir: Option<&Path>,
    now_unix_ms: u64,
) -> Vec<LiveDataUpdate> {
    let mut updates = Vec::with_capacity(targets.len());
    for target in targets {
        let resolved: Option<(&'static dyn AgentProfile, Vec<String>)> = target
            .child_pid
            .and_then(|pid| resolve_descendant_agent_process(pid, ps_procs))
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
                        Some((p, args))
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
                            (p.id() != "generic_shell").then_some((p, args))
                        })
                        .or_else(|| {
                            target
                                .agent_profile
                                .as_deref()
                                .map(canonical_profile_id)
                                .filter(|id| *id != "generic_shell")
                                .and_then(profile_by_id)
                                .map(|p| (p, Vec::new()))
                        })
                }
            });

        let (profile_id, fg_args, supports_ctx) = match resolved {
            Some((profile, args)) => (
                profile.id().to_owned(),
                args,
                profile.capabilities().supports_ctx,
            ),
            None => ("generic_shell".to_owned(), Vec::new(), false),
        };

        let reading = if supports_ctx {
            let probe = LocalSessionProbe {
                cwd: target.cwd.as_deref(),
                fg_args: &fg_args,
                home_dir,
                codex_home,
                claude_config_dir,
                now_unix_ms,
            };
            probe_local_ctx_for_profile(&profile_id, &probe)
        } else {
            None
        };

        updates.push(LiveDataUpdate::SessionAgentTelemetry {
            session_id: target.session_id.clone(),
            agent_profile: profile_id,
            ctx_pct: reading.as_ref().map(|r| r.ctx_pct),
            model: reading.as_ref().and_then(|r| r.model.clone()),
            quota: reading.and_then(|r| r.quota),
        });
    }
    updates
}

/// Captures a single read-only `ps -Ao pid=,ppid=,args=` snapshot and probes Layer B local
/// transcript telemetry for every tracked live PTY session (intended for background thread only).
#[must_use]
pub fn probe_sessions_agent_telemetry(targets: &[SessionPollTarget]) -> Vec<LiveDataUpdate> {
    if targets.is_empty() {
        return Vec::new();
    }
    let has_pids = targets.iter().any(|t| t.child_pid.is_some());
    let ps_procs = if has_pids {
        let (ok, stdout, _err) = run_readonly_cli("ps", &["-Ao", "pid=,ppid=,args="]);
        if ok {
            parse_ps_table(&stdout)
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    let home = user_home_dir();
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let claude_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    probe_sessions_agent_telemetry_with_ps(
        targets,
        &ps_procs,
        home.as_deref(),
        codex_home.as_deref(),
        claude_dir.as_deref(),
        current_unix_ms(),
    )
}

/// Polls read-only `agy usage --json` (Gate 7 clean direct argv, zero credentials) and optional
/// `$OWO_HOME/cache/usage.txt` (bounded `<= 64 KiB` `O_NOFOLLOW`) off the render thread.
#[must_use]
pub fn probe_provider_quotas(owo_home_override: Option<&Path>) -> Vec<ProviderQuotaReading> {
    let now_ms = current_unix_ms();
    let mut out = Vec::new();

    let (agy_ok, agy_out, _agy_err) = run_readonly_cli("agy", &["usage", "--json"]);
    if agy_ok {
        if let Some(reading) = parse_agy_usage_json(&agy_out, now_ms) {
            out.push(reading);
        }
    }

    let owo_base = owo_home_override
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("OWO_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| user_home_dir().map(|h| h.join(".owo")));
    if let Some(base) = owo_base {
        let usage_path = base.join("cache").join("usage.txt");
        if let Some(bytes) = read_tail_bounded_nofollow(&usage_path, MAX_LOCAL_TELEMETRY_READ_BYTES)
        {
            let text = String::from_utf8_lossy(&bytes);
            if let Some(reading) = parse_usage_txt(&text, now_ms) {
                out.push(reading);
            }
        }
    }

    out
}

/// Probes read-only CLI auth status for Gemini (`agy`), GitHub (`gh`), and Tailscale (`tailscale`).
/// Intended for background thread execution inside [`LiveDataPoller`], never the UI thread.
#[must_use]
pub fn probe_cli_auth_providers() -> Vec<AuthProviderSummary> {
    let (agy_ok, agy_out, agy_err) = run_readonly_cli("agy", &["login", "--status"]);
    let gemini = parse_agy_auth_status(agy_ok, &combine_stdout_stderr(&agy_out, &agy_err));

    let (gh_ok, gh_out, gh_err) = run_readonly_cli("gh", &["auth", "status"]);
    let github = parse_gh_auth_status(gh_ok, &combine_stdout_stderr(&gh_out, &gh_err));

    let (ts_ok, ts_out, _ts_err) = run_readonly_cli("tailscale", &["status", "--json"]);
    let tailscale = parse_tailscale_auth_status(ts_ok, &ts_out);

    vec![gemini, github, tailscale]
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
        grouped
            .entry(prov.to_ascii_lowercase())
            .or_default()
            .push(obj);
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
            .map_or(default_tier, |t| {
                if t.contains('1') {
                    1
                } else if t.contains('3') {
                    3
                } else {
                    2
                }
            });
        let enabled =
            enabled_set.is_empty() || enabled_set.contains(&canonical_auth_provider_key(&prov_id));
        out.push(AuthProviderSummary {
            id: prov_id,
            label: label.to_owned(),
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

/// Workspace file scanner callback for [`LiveDataPoller`].
pub type FilesProbe = Box<dyn FnMut(&Path) -> Vec<ArtifactEntry> + Send>;

/// CLI Fleet Auth probe callback for [`LiveDataPoller`].
pub type AuthProbe = Box<dyn FnMut() -> Vec<AuthProviderSummary> + Send>;

/// GitHub issues fetcher callback for [`LiveDataPoller`].
pub type IssuesProbe = Box<dyn FnMut(&Path) -> IssuesRefresh + Send>;

/// Sampling hooks injected into [`LiveDataPoller`] (real host samplers in prod; fast fakes in tests).
pub struct LiveDataProbes {
    pub sample_metrics: MetricsProbe,
    pub scan_files: FilesProbe,
    pub probe_auth: AuthProbe,
    pub fetch_issues: IssuesProbe,
}

type SessionFilesProbe = Box<dyn FnMut(Option<&str>, &Path) -> Vec<ArtifactEntry> + Send>;
type AgentTelemetryProbe = Box<dyn FnMut(&[SessionPollTarget]) -> Vec<LiveDataUpdate> + Send>;

struct InternalLiveDataProbes {
    sample_metrics: MetricsProbe,
    scan_files: SessionFilesProbe,
    probe_auth: AuthProbe,
    fetch_issues: IssuesProbe,
    probe_agent_telemetry: AgentTelemetryProbe,
    enable_quota_probe: bool,
    quota_owo_home: Option<PathBuf>,
}

impl InternalLiveDataProbes {
    fn system_default_with_owo_home(owo_home: Option<PathBuf>) -> Self {
        let mut prev_cpu_ticks: Option<Vec<[u32; 4]>> = None;
        let quota_owo_home = owo_home.clone();
        Self {
            sample_metrics: Box::new(move || {
                (
                    sample_cpu_cores(&mut prev_cpu_ticks),
                    sample_memory(),
                    sample_volumes(),
                )
            }),
            scan_files: Box::new(move |session_id, cwd| match session_id {
                Some(sid) => {
                    scan_session_artifacts(sid, cwd, owo_home.as_deref(), DEFAULT_MAX_ARTIFACTS)
                }
                None => resolve_artifacts_dir(owo_home.as_deref()).map_or_else(Vec::new, |dir| {
                    scan_artifacts_dir(&dir, DEFAULT_MAX_ARTIFACTS)
                }),
            }),
            probe_auth: Box::new(probe_cli_auth_providers),
            fetch_issues: Box::new(fetch_github_issues),
            probe_agent_telemetry: Box::new(probe_sessions_agent_telemetry),
            enable_quota_probe: true,
            quota_owo_home,
        }
    }

    fn from_public(mut probes: LiveDataProbes) -> Self {
        Self {
            sample_metrics: probes.sample_metrics,
            scan_files: Box::new(move |_session_id, cwd| (probes.scan_files)(cwd)),
            probe_auth: probes.probe_auth,
            fetch_issues: probes.fetch_issues,
            probe_agent_telemetry: Box::new(|_| Vec::new()),
            enable_quota_probe: false,
            quota_owo_home: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActivePollTarget {
    session_id: Option<String>,
    cwd: PathBuf,
}

fn normalize_session_id(session_id: String) -> Option<String> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        None
    } else if trimmed.len() == session_id.len() {
        Some(session_id)
    } else {
        Some(trimmed.to_owned())
    }
}

struct PollerSignal {
    shutdown: bool,
    refresh_gen: u64,
    cwd_gen: u64,
}

/// Non-blocking background sampler thread feeding live macOS metrics, session-scoped artifacts,
/// CLI Fleet Auth status, and GitHub issues to [`crate::runtime_bridge::MuxRuntime`] without
/// ever stalling the render loop.
pub struct LiveDataPoller {
    rx: mpsc::Receiver<LiveDataUpdate>,
    active_target: Arc<Mutex<ActivePollTarget>>,
    session_targets: Arc<Mutex<Vec<SessionPollTarget>>>,
    signal: Arc<(Mutex<PollerSignal>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl LiveDataPoller {
    /// Spawns the background live-data sampler rooted at `initial_cwd`.
    #[must_use]
    pub fn spawn(initial_cwd: PathBuf) -> Self {
        Self::spawn_with_owo_home(initial_cwd, None)
    }

    /// Spawns the background live-data sampler rooted at `initial_cwd` and `$OWO_HOME` override.
    #[must_use]
    pub fn spawn_with_owo_home(initial_cwd: PathBuf, owo_home: Option<PathBuf>) -> Self {
        Self::spawn_internal(
            ActivePollTarget {
                session_id: None,
                cwd: initial_cwd,
            },
            InternalLiveDataProbes::system_default_with_owo_home(owo_home),
        )
    }

    /// Spawns the background live-data sampler scoped to `(session_id, initial_cwd)` and `$OWO_HOME`.
    #[must_use]
    pub fn spawn_with_session_and_owo_home(
        session_id: String,
        initial_cwd: PathBuf,
        owo_home: Option<PathBuf>,
    ) -> Self {
        Self::spawn_internal(
            ActivePollTarget {
                session_id: normalize_session_id(session_id),
                cwd: initial_cwd,
            },
            InternalLiveDataProbes::system_default_with_owo_home(owo_home),
        )
    }

    /// Spawns the background live-data sampler with explicit probe callbacks (used by tests).
    #[must_use]
    pub fn spawn_with_probes(initial_cwd: PathBuf, probes: LiveDataProbes) -> Self {
        Self::spawn_internal(
            ActivePollTarget {
                session_id: None,
                cwd: initial_cwd,
            },
            InternalLiveDataProbes::from_public(probes),
        )
    }

    /// Spawns the background live-data sampler scoped to `session_id` with explicit probes (tests).
    #[must_use]
    pub fn spawn_with_session_and_probes(
        session_id: String,
        initial_cwd: PathBuf,
        probes: LiveDataProbes,
    ) -> Self {
        Self::spawn_internal(
            ActivePollTarget {
                session_id: normalize_session_id(session_id),
                cwd: initial_cwd,
            },
            InternalLiveDataProbes::from_public(probes),
        )
    }

    fn spawn_internal(initial_target: ActivePollTarget, probes: InternalLiveDataProbes) -> Self {
        let (tx, rx) = mpsc::channel();
        let active_target = Arc::new(Mutex::new(initial_target));
        let session_targets = Arc::new(Mutex::new(Vec::new()));
        let signal = Arc::new((
            Mutex::new(PollerSignal {
                shutdown: false,
                refresh_gen: 0,
                cwd_gen: 0,
            }),
            Condvar::new(),
        ));

        let worker_target = Arc::clone(&active_target);
        let worker_sessions = Arc::clone(&session_targets);
        let worker_sig = Arc::clone(&signal);
        let handle = thread::Builder::new()
            .name("owo-mux-live-data".to_owned())
            .spawn(move || {
                run_live_data_loop(tx, worker_target, worker_sessions, worker_sig, probes);
            })
            .ok();

        Self {
            rx,
            active_target,
            session_targets,
            signal,
            handle,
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

    /// Wakes the background poller immediately to re-fetch metrics, workspace files, CLI auth,
    /// and GitHub issues without waiting for their periodic intervals (non-blocking).
    pub fn trigger_refresh(&self) {
        let (lock, cvar) = &*self.signal;
        if let Ok(mut guard) = lock.lock() {
            guard.refresh_gen = guard.refresh_gen.wrapping_add(1);
            cvar.notify_all();
        }
    }

    /// Updates the watched working directory (triggers immediate files + GitHub issues refresh).
    pub fn set_active_cwd(&self, cwd: PathBuf) {
        let changed = self.active_target.lock().ok().is_some_and(|mut guard| {
            if guard.cwd != cwd {
                guard.cwd = cwd;
                true
            } else {
                false
            }
        });
        if changed {
            let (lock, cvar) = &*self.signal;
            if let Ok(mut guard) = lock.lock() {
                guard.cwd_gen = guard.cwd_gen.wrapping_add(1);
                cvar.notify_all();
            }
        }
    }

    /// Updates the active `(session_id, cwd)` pair and immediately triggers an artifacts + issues
    /// refresh whenever either the active session or its working directory changes.
    pub fn set_active_session(&self, session_id: String, cwd: PathBuf) {
        let next = ActivePollTarget {
            session_id: normalize_session_id(session_id),
            cwd,
        };
        let changed = self.active_target.lock().ok().is_some_and(|mut guard| {
            if *guard != next {
                *guard = next;
                true
            } else {
                false
            }
        });
        if changed {
            let (lock, cvar) = &*self.signal;
            if let Ok(mut guard) = lock.lock() {
                guard.cwd_gen = guard.cwd_gen.wrapping_add(1);
                cvar.notify_all();
            }
        }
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

fn poller_target_changed(signal: &(Mutex<PollerSignal>, Condvar), seen_cwd_gen: u64) -> bool {
    signal
        .0
        .lock()
        .ok()
        .is_some_and(|g| g.cwd_gen != seen_cwd_gen)
}

fn run_live_data_loop(
    tx: mpsc::Sender<LiveDataUpdate>,
    active_target: Arc<Mutex<ActivePollTarget>>,
    session_targets: Arc<Mutex<Vec<SessionPollTarget>>>,
    signal: Arc<(Mutex<PollerSignal>, Condvar)>,
    mut probes: InternalLiveDataProbes,
) {
    let mut last_metrics_at: Option<Instant> = None;
    let mut last_files_at: Option<Instant> = None;
    let mut last_auth_at: Option<Instant> = None;
    let mut last_issues_at: Option<Instant> = None;
    let mut last_agent_telemetry_at: Option<Instant> = None;
    let mut last_quota_at: Option<Instant> = None;
    let quota_in_flight = Arc::new(AtomicBool::new(false));
    let enable_quota_probe = probes.enable_quota_probe;
    let quota_owo_home = probes.quota_owo_home.clone();
    let mut last_target: Option<ActivePollTarget> = None;
    let mut seen_refresh_gen: u64 = 0;

    loop {
        let (shutdown, current_refresh_gen, seen_cwd_gen) = match signal.0.lock() {
            Ok(g) => (g.shutdown, g.refresh_gen, g.cwd_gen),
            Err(_) => break,
        };
        if shutdown {
            break;
        }
        let force_refresh = current_refresh_gen != seen_refresh_gen;
        seen_refresh_gen = current_refresh_gen;

        let now = Instant::now();
        let target = active_target
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_else(|| ActivePollTarget {
                session_id: None,
                cwd: PathBuf::from("."),
            });
        let target_changed = last_target.as_ref() != Some(&target);

        let need_metrics = force_refresh
            || last_metrics_at
                .is_none_or(|t| now.saturating_duration_since(t) >= SYSTEM_METRICS_INTERVAL);
        if need_metrics {
            let (cpu, memory, volumes) = (probes.sample_metrics)();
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
            last_metrics_at = Some(Instant::now());
        }

        if poller_is_shutdown(&signal) {
            break;
        }

        let need_files = force_refresh
            || target_changed
            || last_files_at
                .is_none_or(|t| now.saturating_duration_since(t) >= WORKSPACE_FILES_INTERVAL);
        if need_files {
            let files = (probes.scan_files)(target.session_id.as_deref(), &target.cwd);
            let update = match target.session_id {
                Some(ref sid) => LiveDataUpdate::SessionArtifacts {
                    session_id: sid.clone(),
                    cwd: target.cwd.clone(),
                    files,
                },
                None => LiveDataUpdate::WorkspaceFiles {
                    cwd: target.cwd.clone(),
                    files,
                },
            };
            if tx.send(update).is_err() {
                break;
            }
            last_files_at = Some(Instant::now());
        }

        if poller_is_shutdown(&signal) {
            break;
        }
        if poller_target_changed(&signal, seen_cwd_gen) {
            continue;
        }

        let need_auth = force_refresh
            || last_auth_at.is_none_or(|t| now.saturating_duration_since(t) >= CLI_AUTH_INTERVAL);
        if need_auth {
            let providers = (probes.probe_auth)();
            if tx
                .send(LiveDataUpdate::CliAuthProviders(providers))
                .is_err()
            {
                break;
            }
            last_auth_at = Some(Instant::now());
        }

        if poller_is_shutdown(&signal) {
            break;
        }

        let need_agent_telemetry = force_refresh
            || target_changed
            || last_agent_telemetry_at
                .is_none_or(|t| now.saturating_duration_since(t) >= AGENT_TELEMETRY_INTERVAL);
        if need_agent_telemetry {
            let targets_snap = session_targets
                .lock()
                .ok()
                .map(|g| g.clone())
                .unwrap_or_default();
            if !targets_snap.is_empty() {
                for update in (probes.probe_agent_telemetry)(&targets_snap) {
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
        if poller_target_changed(&signal, seen_cwd_gen) {
            continue;
        }

        let need_quota = enable_quota_probe
            && (force_refresh
                || last_quota_at
                    .is_none_or(|t| now.saturating_duration_since(t) >= PROVIDER_QUOTA_INTERVAL));
        if need_quota {
            let in_flight = Arc::clone(&quota_in_flight);
            if !in_flight.swap(true, Ordering::AcqRel) {
                let quota_tx = tx.clone();
                let owo_home_for_quota = quota_owo_home.clone();
                let spawned = thread::Builder::new()
                    .name("owo-mux-quota-probe".to_owned())
                    .spawn(move || {
                        for quota in probe_provider_quotas(owo_home_for_quota.as_deref()) {
                            if quota_tx.send(LiveDataUpdate::ProviderQuota(quota)).is_err() {
                                break;
                            }
                        }
                        in_flight.store(false, Ordering::Release);
                    });
                if spawned.is_err() {
                    quota_in_flight.store(false, Ordering::Release);
                }
            }
            last_quota_at = Some(Instant::now());
        }

        if poller_is_shutdown(&signal) {
            break;
        }
        if poller_target_changed(&signal, seen_cwd_gen) {
            continue;
        }

        let need_issues = force_refresh
            || target_changed
            || last_issues_at
                .is_none_or(|t| now.saturating_duration_since(t) >= GITHUB_ISSUES_INTERVAL);
        if need_issues {
            let refresh = (probes.fetch_issues)(&target.cwd);
            let updated_unix_ms = current_unix_ms();
            let update = match target.session_id {
                Some(ref sid) => LiveDataUpdate::SessionGithubIssues {
                    session_id: sid.clone(),
                    cwd: target.cwd.clone(),
                    refresh,
                    updated_unix_ms,
                },
                None => LiveDataUpdate::GithubIssues {
                    cwd: target.cwd.clone(),
                    refresh,
                    updated_unix_ms,
                },
            };
            if tx.send(update).is_err() {
                break;
            }
            last_issues_at = Some(Instant::now());
        }

        last_target = Some(target);

        let (lock, cvar) = &*signal;
        if let Ok(guard) = lock.lock() {
            let _ = cvar.wait_timeout_while(guard, POLLER_SLEEP_SLICE, |s| {
                !s.shutdown && s.refresh_gen == seen_refresh_gen && s.cwd_gen == seen_cwd_gen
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

        // Two sessions in the SAME cwd stay isolated on their own session subdirs and exclude global files.
        let a_titles: Vec<String> =
            scan_session_artifacts("sess-a", &shared_sub, Some(&owo_home), 25)
                .into_iter()
                .map(|a| a.title)
                .collect();
        assert!(a_titles.iter().any(|t| t == "a-home.md"));
        assert!(a_titles.iter().any(|t| t == "a-local.json"));
        assert!(a_titles.iter().any(|t| t == "repo-shared.md"));
        assert!(!a_titles
            .iter()
            .any(|t| matches!(t.as_str(), "b-home.md" | "b-local.json" | "global-unrelated.md")));

        let b_titles: Vec<String> =
            scan_session_artifacts("sess-b", &shared_sub, Some(&owo_home), 25)
                .into_iter()
                .map(|a| a.title)
                .collect();
        assert!(b_titles.iter().any(|t| t == "b-home.md"));
        assert!(b_titles.iter().any(|t| t == "b-local.json"));
        assert!(b_titles.iter().any(|t| t == "repo-shared.md"));
        assert!(!b_titles
            .iter()
            .any(|t| matches!(t.as_str(), "a-home.md" | "a-local.json" | "global-unrelated.md")));

        // Poller immediately wakes and tags updates when active session changes.
        let poller = LiveDataPoller::spawn_with_session_and_owo_home(
            "sess-a".to_owned(),
            shared_sub.clone(),
            Some(owo_home.clone()),
        );
        let deadline_a = Instant::now() + Duration::from_secs(2);
        let mut saw_a = false;
        while Instant::now() < deadline_a && !saw_a {
            for upd in poller.drain_updates() {
                if let LiveDataUpdate::SessionArtifacts {
                    session_id, files, ..
                } = upd
                {
                    if session_id == "sess-a" && files.iter().any(|f| f.title == "a-home.md") {
                        saw_a = true;
                    }
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_a, "initial session poll must emit tagged alpha artifacts");

        let t0 = Instant::now();
        poller.set_active_session("sess-b".to_owned(), shared_sub);
        let deadline_b = Instant::now() + Duration::from_secs(2);
        let mut saw_b = false;
        while Instant::now() < deadline_b && !saw_b {
            for upd in poller.drain_updates() {
                if let LiveDataUpdate::SessionArtifacts {
                    session_id, files, ..
                } = upd
                {
                    if session_id == "sess-b"
                        && files.iter().any(|f| f.title == "b-home.md")
                        && !files.iter().any(|f| f.title == "a-home.md")
                    {
                        saw_b = true;
                    }
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            saw_b && t0.elapsed() < Duration::from_secs(2),
            "switching active session must immediately poll beta artifacts without alpha bleed"
        );

        drop(poller);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
