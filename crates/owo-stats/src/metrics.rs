//! Host metric sampling (`CPU%`, `RAM%`) behind an injectable [`MetricsSampler`] trait,
//! plus `CTX%`, `5H`, `7D`, active-session summaries, and process memory footprint reporting.
//!
//! On macOS (`aarch64-apple-darwin` / Darwin), [`MacosMetricsSampler`] uses zero-allocation
//! stack-allocated Mach `host_statistics` (`HOST_CPU_LOAD_INFO`), `host_statistics64`
//! (`HOST_VM_INFO64`), and `sysctl(CTL_HW, HW_MEMSIZE)` calls.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::StatsError;

/// Host CPU and RAM percentages (`0.0..=100.0`) captured in one sample.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HostMetrics {
    pub cpu_pct: f32,
    pub ram_pct: f32,
    pub ram_used_bytes: u64,
    pub ram_total_bytes: u64,
}

impl HostMetrics {
    /// Clamps percentages into `0.0..=100.0` (treating NaN/inf fail-closed as `0.0`).
    #[must_use]
    pub fn sanitized(mut self) -> Self {
        self.cpu_pct = clamp_pct(self.cpu_pct);
        self.ram_pct = clamp_pct(self.ram_pct);
        self
    }
}

/// Optional context and quota window percentages (`CTX%`, `5H`, `7D`) sourced from
/// `StateTable` or `stats.set_usage`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageMetrics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctx_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_5h_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_7d_pct: Option<f32>,
}

impl UsageMetrics {
    /// Parses optional `CTX%`, `5H`, and `7D` fields from a `StateTable` payload or RPC object.
    /// Returns `Some(updated)` if at least one recognized usage field was present.
    #[must_use]
    pub fn merge_from_map(&self, map: &Map<String, Value>) -> Option<Self> {
        let mut next = *self;
        let mut changed = false;

        if let Some(v) = extract_opt_pct(map, &["ctx_pct", "context_pct", "ctx"]) {
            next.ctx_pct = v;
            changed = true;
        }
        if let Some(v) = extract_opt_pct(map, &["window_5h_pct", "usage_5h_pct", "5h_pct", "5h"]) {
            next.window_5h_pct = v;
            changed = true;
        }
        if let Some(v) = extract_opt_pct(map, &["window_7d_pct", "usage_7d_pct", "7d_pct", "7d"]) {
            next.window_7d_pct = v;
            changed = true;
        }

        if changed { Some(next) } else { None }
    }
}

/// Compact summary of active sessions sourced from `ptyd.overview` or `stats.set_usage`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionsSummary {
    pub active_sessions: u32,
    pub total_sessions: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_titles: Vec<String>,
}

impl SessionsSummary {
    /// Maximum number of active session titles retained for the stats card footer.
    pub const MAX_TITLES: usize = 3;

    /// Extracts an active-session summary from a `ptyd.overview` `StateTable` payload.
    #[must_use]
    pub fn from_ptyd_overview(payload: &Map<String, Value>) -> Self {
        let active_sessions = payload
            .get("live_pty_count")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let total_sessions = payload
            .get("session_count")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(active_sessions);

        let mut active_titles = Vec::with_capacity(Self::MAX_TITLES);
        if let Some(arr) = payload.get("sessions").and_then(Value::as_array) {
            for item in arr {
                if active_titles.len() >= Self::MAX_TITLES {
                    break;
                }
                let is_live = item.get("live").and_then(Value::as_bool).unwrap_or(false);
                if is_live {
                    if let Some(title) = item.get("title").and_then(Value::as_str) {
                        let cleaned = truncate_ascii(title.trim(), 16);
                        if !cleaned.trim().is_empty() {
                            active_titles.push(cleaned);
                        }
                    }
                }
            }
        }

        Self {
            active_sessions,
            total_sessions: total_sessions.max(active_sessions),
            active_titles,
        }
    }

    /// Formats a compact single-line summary for the Boring stats card footer.
    #[must_use]
    pub fn format_summary_line(&self) -> String {
        if self.active_sessions == 0 && self.total_sessions == 0 {
            return "SESSIONS: 0 IDLE".to_owned();
        }
        if self.active_titles.is_empty() {
            format!(
                "SESSIONS: {} LIVE / {} TOT",
                self.active_sessions, self.total_sessions
            )
        } else {
            let joined = self.active_titles.join(", ");
            format!(
                "SESSIONS: {} LIVE ({})",
                self.active_sessions,
                truncate_ascii(&joined, 38)
            )
        }
    }
}

/// Complete Boring stats snapshot rendered onto the Tier 0 `fallback` card.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatsSnapshot {
    pub sampled_at_mono_ms: u64,
    pub cpu_pct: f32,
    pub ram_pct: f32,
    pub ram_used_bytes: u64,
    pub ram_total_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctx_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_5h_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_7d_pct: Option<f32>,
    pub active_sessions: u32,
    pub total_sessions: u32,
    pub session_summary: String,
}

impl StatsSnapshot {
    /// Composes a [`StatsSnapshot`] from sampled host metrics, usage metrics, and sessions.
    #[must_use]
    pub fn compose(
        sampled_at_mono_ms: u64,
        host: HostMetrics,
        usage: UsageMetrics,
        sessions: &SessionsSummary,
    ) -> Self {
        let host = host.sanitized();
        Self {
            sampled_at_mono_ms,
            cpu_pct: host.cpu_pct,
            ram_pct: host.ram_pct,
            ram_used_bytes: host.ram_used_bytes,
            ram_total_bytes: host.ram_total_bytes,
            ctx_pct: usage.ctx_pct.map(clamp_pct),
            window_5h_pct: usage.window_5h_pct.map(clamp_pct),
            window_7d_pct: usage.window_7d_pct.map(clamp_pct),
            active_sessions: sessions.active_sessions,
            total_sessions: sessions.total_sessions,
            session_summary: sessions.format_summary_line(),
        }
    }
}

/// Injectable host metric sampler (`CPU%` & `RAM%`).
///
/// Strictly invoked ONLY while `hw.display_active == true` and Tier 0 is visible.
pub trait MetricsSampler: Send {
    fn sample(&mut self) -> Result<HostMetrics, StatsError>;
}

/// Pure CPU tick delta calculator (`[user, system, idle, nice]`), wrap-safe on `u32`.
#[must_use]
pub fn compute_cpu_pct_from_ticks(prev: Option<[u32; 4]>, curr: [u32; 4]) -> f32 {
    let [u, s, i, n] = match prev {
        Some(p) => [
            u64::from(curr[0].wrapping_sub(p[0])),
            u64::from(curr[1].wrapping_sub(p[1])),
            u64::from(curr[2].wrapping_sub(p[2])),
            u64::from(curr[3].wrapping_sub(p[3])),
        ],
        None => [
            u64::from(curr[0]),
            u64::from(curr[1]),
            u64::from(curr[2]),
            u64::from(curr[3]),
        ],
    };
    let busy = u.saturating_add(s).saturating_add(n);
    let total = busy.saturating_add(i);
    if total == 0 {
        return 0.0;
    }
    clamp_pct(((busy as f64 / total as f64) * 100.0) as f32)
}

/// Pure RAM percentage calculator from `(used_bytes, total_bytes)`.
#[must_use]
pub fn compute_ram_pct(used_bytes: u64, total_bytes: u64) -> f32 {
    if total_bytes == 0 {
        return 0.0;
    }
    let clamped_used = used_bytes.min(total_bytes);
    clamp_pct(((clamped_used as f64 / total_bytes as f64) * 100.0) as f32)
}

/// Clamps any floating-point percentage into `0.0..=100.0` (NaN/non-finite -> `0.0`).
#[must_use]
pub fn clamp_pct(raw: f32) -> f32 {
    if !raw.is_finite() {
        return 0.0;
    }
    raw.clamp(0.0, 100.0)
}

/// Process memory telemetry (macOS `proc_pid_rusage` physical footprint + resident size).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessMemoryFootprint {
    pub phys_footprint_bytes: u64,
    pub resident_size_bytes: u64,
    pub max_rss_bytes: u64,
}

/// Real zero-allocation macOS Mach/sysctl host metrics sampler (lazy: zero syscalls until
/// `sample()` is called).
#[derive(Debug, Default)]
pub struct MacosMetricsSampler {
    prev_cpu_ticks: Option<[u32; 4]>,
    cached_total_ram_bytes: Option<u64>,
    cached_page_size: Option<u64>,
}

impl MacosMetricsSampler {
    /// Creates a new lazy sampler (performs zero OS syscalls on construction).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            prev_cpu_ticks: None,
            cached_total_ram_bytes: None,
            cached_page_size: None,
        }
    }
}

impl MetricsSampler for MacosMetricsSampler {
    fn sample(&mut self) -> Result<HostMetrics, StatsError> {
        #[cfg(target_os = "macos")]
        {
            let ticks = macos::read_cpu_ticks()?;
            let cpu_pct = compute_cpu_pct_from_ticks(self.prev_cpu_ticks, ticks);
            self.prev_cpu_ticks = Some(ticks);

            let total_bytes = match self.cached_total_ram_bytes {
                Some(v) => v,
                None => {
                    let v = macos::read_total_ram_bytes()?;
                    self.cached_total_ram_bytes = Some(v);
                    v
                }
            };
            let page_size = match self.cached_page_size {
                Some(v) => v,
                None => {
                    let v = macos::read_page_size()?;
                    self.cached_page_size = Some(v);
                    v
                }
            };
            let used_bytes = macos::read_used_ram_bytes(page_size)?.min(total_bytes);
            let ram_pct = compute_ram_pct(used_bytes, total_bytes);
            Ok(HostMetrics {
                cpu_pct,
                ram_pct,
                ram_used_bytes: used_bytes,
                ram_total_bytes: total_bytes,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (&self.prev_cpu_ticks, &self.cached_total_ram_bytes, &self.cached_page_size);
            Ok(HostMetrics {
                cpu_pct: 0.0,
                ram_pct: 0.0,
                ram_used_bytes: 0,
                ram_total_bytes: 0,
            })
        }
    }
}

/// Reads the current process's memory footprint (`ri_phys_footprint`, `ri_resident_size`,
/// `ru_maxrss`) using stack-allocated Darwin `proc_pid_rusage` / `getrusage` calls.
#[must_use]
pub fn current_memory_footprint() -> ProcessMemoryFootprint {
    #[cfg(target_os = "macos")]
    {
        macos::read_process_memory_footprint()
    }
    #[cfg(not(target_os = "macos"))]
    {
        ProcessMemoryFootprint::default()
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::io;
    use std::mem::{size_of, zeroed};

    use super::ProcessMemoryFootprint;
    use crate::error::StatsError;

    const HOST_CPU_LOAD_INFO: libc::c_int = 3;
    const HOST_VM_INFO64: libc::c_int = 4;
    const KERN_SUCCESS: libc::c_int = 0;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct HostCpuLoadInfo {
        cpu_ticks: [u32; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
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
        fn host_statistics(
            host_priv: u32,
            flavor: libc::c_int,
            host_info_out: *mut i32,
            host_info_out_cnt: *mut u32,
        ) -> libc::c_int;
        fn host_statistics64(
            host_priv: u32,
            flavor: libc::c_int,
            host_info_out: *mut i32,
            host_info_out_cnt: *mut u32,
        ) -> libc::c_int;
    }

    /// RAII send-right guard ensuring every `mach_host_self()` call releases its `urefs` count.
    struct MachHostPort(u32);

    impl MachHostPort {
        fn acquire() -> Self {
            // SAFETY: `mach_host_self()` returns a send right (or `MACH_PORT_NULL` on failure).
            Self(unsafe { mach_host_self() })
        }
    }

    impl Drop for MachHostPort {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: `mach_task_self_` is libSystem's task port global and `self.0` is a live
                // Mach host send right acquired by `mach_host_self()`.
                unsafe {
                    let _ = mach_port_deallocate(mach_task_self_, self.0);
                }
            }
        }
    }

    pub(super) fn read_cpu_ticks() -> Result<[u32; 4], StatsError> {
        let mut info = HostCpuLoadInfo { cpu_ticks: [0; 4] };
        let mut count = (size_of::<HostCpuLoadInfo>() / size_of::<i32>()) as u32;
        let host = MachHostPort::acquire();
        // SAFETY: `info` is stack-allocated with matching `count` in `integer_t` units.
        let kr = unsafe {
            host_statistics(
                host.0,
                HOST_CPU_LOAD_INFO,
                (&raw mut info).cast::<i32>(),
                &raw mut count,
            )
        };
        if kr != KERN_SUCCESS {
            return Err(StatsError::Metrics(format!(
                "host_statistics(HOST_CPU_LOAD_INFO) failed with kern_return_t={kr}"
            )));
        }
        Ok(info.cpu_ticks)
    }

    pub(super) fn read_total_ram_bytes() -> Result<u64, StatsError> {
        let mut mib = [libc::CTL_HW, libc::HW_MEMSIZE];
        let mut mem_bytes: u64 = 0;
        let mut len = size_of::<u64>();
        // SAFETY: `mib` has 2 elements, `mem_bytes` is a stack `u64` matching `len`.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                (&raw mut mem_bytes).cast::<libc::c_void>(),
                &raw mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return Err(StatsError::Metrics(format!(
                "sysctl(CTL_HW, HW_MEMSIZE) failed: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(mem_bytes)
    }

    pub(super) fn read_page_size() -> Result<u64, StatsError> {
        // SAFETY: `sysconf(_SC_PAGESIZE)` takes no pointers and returns page size or -1.
        let raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if raw <= 0 {
            return Err(StatsError::Metrics(format!(
                "sysconf(_SC_PAGESIZE) failed: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(raw as u64)
    }

    pub(super) fn read_used_ram_bytes(page_size: u64) -> Result<u64, StatsError> {
        // SAFETY: `VmStatistics64` is a plain-old-data C struct of integers.
        let mut vm: VmStatistics64 = unsafe { zeroed() };
        let mut count = (size_of::<VmStatistics64>() / size_of::<i32>()) as u32;
        let host = MachHostPort::acquire();
        // SAFETY: `vm` is stack-allocated with matching `count` in `integer_t` units.
        let kr = unsafe {
            host_statistics64(
                host.0,
                HOST_VM_INFO64,
                (&raw mut vm).cast::<i32>(),
                &raw mut count,
            )
        };
        if kr != KERN_SUCCESS {
            return Err(StatsError::Metrics(format!(
                "host_statistics64(HOST_VM_INFO64) failed with kern_return_t={kr}"
            )));
        }
        let used_pages = u64::from(vm.active_count)
            .saturating_add(u64::from(vm.wire_count))
            .saturating_add(u64::from(vm.compressor_page_count));
        Ok(used_pages.saturating_mul(page_size))
    }

    pub(super) fn read_process_memory_footprint() -> ProcessMemoryFootprint {
        // SAFETY: `rusage_info_v4` and `rusage` are plain-old-data C structs.
        let mut rinfo: libc::rusage_info_v4 = unsafe { zeroed() };
        let pid = i32::try_from(std::process::id()).unwrap_or(0);
        let rinfo_ok = if pid > 0 {
            // SAFETY: `rinfo` is stack-allocated and matches `RUSAGE_INFO_V4`.
            unsafe {
                libc::proc_pid_rusage(
                    pid,
                    libc::RUSAGE_INFO_V4,
                    (&raw mut rinfo).cast::<libc::rusage_info_t>(),
                ) == 0
            }
        } else {
            false
        };

        let mut ru: libc::rusage = unsafe { zeroed() };
        // SAFETY: `ru` is a stack-allocated `libc::rusage`.
        let ru_ok = unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut ru) == 0 };

        ProcessMemoryFootprint {
            phys_footprint_bytes: if rinfo_ok { rinfo.ri_phys_footprint } else { 0 },
            resident_size_bytes: if rinfo_ok { rinfo.ri_resident_size } else { 0 },
            max_rss_bytes: if ru_ok && ru.ru_maxrss > 0 {
                ru.ru_maxrss as u64
            } else {
                0
            },
        }
    }
}

fn extract_opt_pct(map: &Map<String, Value>, keys: &[&str]) -> Option<Option<f32>> {
    for &key in keys {
        if let Some(val) = map.get(key) {
            if val.is_null() {
                return Some(None);
            }
            if let Some(num) = val.as_f64() {
                return Some(Some(clamp_pct(num as f32)));
            }
        }
    }
    None
}

pub(crate) fn truncate_ascii(input: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(input.len().min(max_chars));
    for ch in input.chars().take(max_chars) {
        if ch.is_ascii() && !ch.is_ascii_control() {
            out.push(ch.to_ascii_uppercase());
        } else {
            out.push(' ');
        }
    }
    out
}
