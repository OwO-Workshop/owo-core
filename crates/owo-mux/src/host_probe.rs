//! Narrow host/OS probe seam (`HostProbePort`) for `owo-mux` workspace telemetry (`#604`).
//!
//! Isolates all Mach/Darwin FFI (`host_processor_info`, `host_statistics64`, `sysctl`,
//! `proc_pidinfo`, `proc_listallpids`, `statvfs`, IOKit/CoreGraphics/ApplicationServices TCC
//! preflight), read-only subprocess spawning (`git`/`gh`), and filesystem reads behind a single
//! trait with two implementations:
//! - [`LiveMacOsHostProbe`]: thin production adapter owning all OS/FFI/FS/CLI side effects.
//! - [`FakeHostProbe`]: deterministic in-memory sim adapter for Tier 1–4 tests with controllable
//!   `EPERM`/TCC failures, strict fail-closed unseeded mode, and per-probe call counters.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use crate::live_data::{BinaryIdentity, MemorySample, ProcessRuntimeMeta, PsProcEntry};
use crate::monitor_wire::MuxTccProbeEntry;

/// Typed error returned by [`HostProbePort::run_readonly_cli`] and strict unseeded probes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostProbeError {
    /// Strict sim probe rejected an unseeded host operation fail-closed (`PROG-043`).
    Unseeded(&'static str),
    /// Host or OS returned `EPERM`/`EACCES` (e.g. macOS TCC denial).
    PermissionDenied(String),
    /// Requested program or path was not found.
    NotFound(String),
    /// Generic I/O failure.
    Io(String),
}

impl fmt::Display for HostProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unseeded(op) => write!(f, "unseeded host probe operation: {op}"),
            Self::PermissionDenied(msg) => write!(f, "permission denied: {msg}"),
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::Io(msg) => write!(f, "host probe I/O error: {msg}"),
        }
    }
}

impl std::error::Error for HostProbeError {}

/// Captured result of a read-only CLI invocation (`git`, `gh`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCliOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Portable file type classification returned by [`HostProbePort`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostFileKind {
    File,
    Dir,
    Symlink,
    Other,
}

/// Portable filesystem metadata snapshot returned by [`HostProbePort`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostFileMeta {
    pub kind: HostFileKind,
    pub mode: u32,
    pub dev: u64,
    pub ino: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    pub len: u64,
}

impl HostFileMeta {
    /// Convenience constructor for a regular file in tests/sim fixtures.
    #[must_use]
    pub const fn regular_file(mode: u32, dev: u64, ino: u64, mtime_secs: i64, len: u64) -> Self {
        Self {
            kind: HostFileKind::File,
            mode,
            dev,
            ino,
            mtime_secs,
            mtime_nanos: 0,
            len,
        }
    }

    /// Convenience constructor for a directory in tests/sim fixtures.
    #[must_use]
    pub const fn directory(dev: u64, ino: u64) -> Self {
        Self {
            kind: HostFileKind::Dir,
            mode: 0o755,
            dev,
            ino,
            mtime_secs: 0,
            mtime_nanos: 0,
            len: 0,
        }
    }

    #[must_use]
    pub const fn is_file(self) -> bool {
        matches!(self.kind, HostFileKind::File)
    }

    #[must_use]
    pub const fn is_dir(self) -> bool {
        matches!(self.kind, HostFileKind::Dir)
    }

    #[must_use]
    pub const fn is_symlink(self) -> bool {
        matches!(self.kind, HostFileKind::Symlink)
    }

    #[must_use]
    pub const fn is_executable_file(self) -> bool {
        self.is_file() && (self.mode & 0o111) != 0
    }

    #[must_use]
    pub fn modified_unix_secs(self) -> Option<u64> {
        u64::try_from(self.mtime_secs).ok().filter(|&s| s > 0)
    }

    #[must_use]
    pub const fn to_binary_identity(self) -> BinaryIdentity {
        BinaryIdentity {
            dev: self.dev,
            ino: self.ino,
            mtime_secs: self.mtime_secs,
            mtime_nanos: self.mtime_nanos,
        }
    }
}

/// Directory entry returned by [`HostProbePort::read_dir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostDirEntry {
    pub file_name: OsString,
    pub path: PathBuf,
    pub kind: HostFileKind,
}

/// Raw per-PID Mach/Darwin CPU tick and memory usage snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostPidRusage {
    /// Combined `user_time + system_time` in Mach timebase ticks.
    pub total_ticks: u64,
    /// Resident physical memory footprint in bytes.
    pub phys_footprint_bytes: u64,
    /// Mach timebase `(numer, denom)` converting ticks to nanoseconds.
    pub timebase: (u32, u32),
}

/// Single narrow host/OS observation port isolating all OS/FFI/FS/CLI side effects from
/// `live_data.rs` and [`crate::workspace_data_engine::WorkspaceDataEngine`].
pub trait HostProbePort: Send + Sync {
    /// Returns the short local hostname (stripping `.local`, defaulting to `"localhost"`).
    fn local_hostname(&self) -> String;

    /// Reads an environment variable value (e.g. `HOME`, `OWO_HOME`, `CODEX_HOME`).
    fn env_var_os(&self, key: &str) -> Option<OsString>;

    /// Returns wall-clock Unix epoch milliseconds for display labels and ticket timestamps.
    fn unix_now_ms(&self) -> u64;

    /// Samples raw per-core `[user, sys, idle, nice]` CPU ticks.
    fn sample_cpu_ticks(&self) -> Option<Vec<[u32; 4]>>;

    /// Returns Apple Silicon `(p_core_count, e_core_count)` topology (`(0, 0)` if homogeneous).
    fn cpu_cluster_topology(&self) -> (u8, u8);

    /// Samples host Activity Monitor RAM breakdown (`app + wired + compressed`).
    fn sample_memory(&self) -> Option<MemorySample>;

    /// Samples filesystem usage `(used_gb, total_gb, used_pct)` for `path` (`statvfs`).
    fn statvfs_usage(&self, path: &Path) -> Option<(f32, f32, u8)>;

    /// Samples per-PID CPU ticks and physical footprint (`proc_pid_rusage`).
    fn sample_pid_rusage(&self, pid: u32) -> Option<HostPidRusage>;

    /// Queries live current working directory for `pid` (`PROC_PIDVNODEPATHINFO`).
    fn probe_process_cwd(&self, pid: u32) -> Option<PathBuf>;

    /// Inspects live process CWD, start time, and open `.json`/`.jsonl` transcript descriptors.
    fn inspect_process_runtime_meta(&self, pid: u32) -> ProcessRuntimeMeta;

    /// Captures descendant process rows rooted at `root_pids`.
    fn sample_descendant_proc_table(&self, root_pids: &[u32]) -> Vec<PsProcEntry>;

    /// Executes a read-only CLI command (`git`, `gh`).
    fn run_readonly_cli(
        &self,
        program: &str,
        args: &[&str],
    ) -> Result<HostCliOutput, HostProbeError>;

    /// Resolves symlinks and returns a canonical path.
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;

    /// Reads a symlink's raw target path.
    fn read_link(&self, path: &Path) -> io::Result<PathBuf>;

    /// Returns metadata without following symlinks (`lstat`).
    fn symlink_metadata(&self, path: &Path) -> io::Result<HostFileMeta>;

    /// Returns metadata following symlinks (`stat`).
    fn metadata(&self, path: &Path) -> io::Result<HostFileMeta>;

    /// Lists entries inside `path`.
    fn read_dir(&self, path: &Path) -> io::Result<Vec<HostDirEntry>>;

    /// Reads UTF-8 file contents from `path`.
    fn read_to_string(&self, path: &Path) -> io::Result<String>;

    /// Probes read access to a TCC-protected folder (default: `read_dir(path)`).
    fn probe_tcc_folder(&self, path: &Path) -> io::Result<()> {
        self.read_dir(path).map(|_| ())
    }

    /// Performs strictly read-only, non-prompting macOS TCC preflight checks for `OwO Mux`.
    fn probe_mux_tcc_permissions(&self) -> Vec<MuxTccProbeEntry>;
}

impl<P: HostProbePort + ?Sized> HostProbePort for Arc<P> {
    fn local_hostname(&self) -> String {
        (**self).local_hostname()
    }
    fn env_var_os(&self, key: &str) -> Option<OsString> {
        (**self).env_var_os(key)
    }
    fn unix_now_ms(&self) -> u64 {
        (**self).unix_now_ms()
    }
    fn sample_cpu_ticks(&self) -> Option<Vec<[u32; 4]>> {
        (**self).sample_cpu_ticks()
    }
    fn cpu_cluster_topology(&self) -> (u8, u8) {
        (**self).cpu_cluster_topology()
    }
    fn sample_memory(&self) -> Option<MemorySample> {
        (**self).sample_memory()
    }
    fn statvfs_usage(&self, path: &Path) -> Option<(f32, f32, u8)> {
        (**self).statvfs_usage(path)
    }
    fn sample_pid_rusage(&self, pid: u32) -> Option<HostPidRusage> {
        (**self).sample_pid_rusage(pid)
    }
    fn probe_process_cwd(&self, pid: u32) -> Option<PathBuf> {
        (**self).probe_process_cwd(pid)
    }
    fn inspect_process_runtime_meta(&self, pid: u32) -> ProcessRuntimeMeta {
        (**self).inspect_process_runtime_meta(pid)
    }
    fn sample_descendant_proc_table(&self, root_pids: &[u32]) -> Vec<PsProcEntry> {
        (**self).sample_descendant_proc_table(root_pids)
    }
    fn run_readonly_cli(
        &self,
        program: &str,
        args: &[&str],
    ) -> Result<HostCliOutput, HostProbeError> {
        (**self).run_readonly_cli(program, args)
    }
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        (**self).canonicalize(path)
    }
    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        (**self).read_link(path)
    }
    fn symlink_metadata(&self, path: &Path) -> io::Result<HostFileMeta> {
        (**self).symlink_metadata(path)
    }
    fn metadata(&self, path: &Path) -> io::Result<HostFileMeta> {
        (**self).metadata(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<HostDirEntry>> {
        (**self).read_dir(path)
    }
    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        (**self).read_to_string(path)
    }
    fn probe_tcc_folder(&self, path: &Path) -> io::Result<()> {
        (**self).probe_tcc_folder(path)
    }
    fn probe_mux_tcc_permissions(&self) -> Vec<MuxTccProbeEntry> {
        (**self).probe_mux_tcc_permissions()
    }
}

// =========================================================================
// Production Adapter: LiveMacOsHostProbe
// =========================================================================

/// Production [`HostProbePort`] adapter encapsulating all host OS, Mach/Darwin FFI,
/// read-only subprocess (`git`/`gh`), and filesystem probes.
#[derive(Debug, Default, Clone, Copy)]
pub struct LiveMacOsHostProbe;

fn std_metadata_to_host_meta(meta: &std::fs::Metadata) -> HostFileMeta {
    use std::os::unix::fs::MetadataExt;
    let ft = meta.file_type();
    let kind = if ft.is_symlink() {
        HostFileKind::Symlink
    } else if ft.is_file() {
        HostFileKind::File
    } else if ft.is_dir() {
        HostFileKind::Dir
    } else {
        HostFileKind::Other
    };
    let mtime_nanos = u32::try_from(meta.mtime_nsec()).unwrap_or(0);
    HostFileMeta {
        kind,
        mode: meta.mode(),
        dev: meta.dev(),
        ino: meta.ino(),
        mtime_secs: meta.mtime(),
        mtime_nanos,
        len: meta.len(),
    }
}

fn live_statvfs_usage(path: &Path) -> Option<(f32, f32, u8)> {
    let raw = path.to_str()?;
    let c_path = std::ffi::CString::new(raw).ok()?;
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
mod macos_ffi {
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::ffi::{c_void, CStr, OsString};
    use std::mem::{size_of, zeroed};
    use std::os::unix::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::sync::OnceLock;
    use std::time::{Duration, UNIX_EPOCH};

    use crate::live_data::{
        classify_mux_tcc_preflight, compute_activity_monitor_memory, parse_kern_procargs2,
        MemorySample, ProcessRuntimeMeta, PsProcEntry,
    };
    use crate::monitor_wire::MuxTccProbeEntry;

    const KERN_SUCCESS: libc::c_int = 0;
    const PROCESSOR_CPU_LOAD_INFO: libc::c_int = 2;
    const HOST_VM_INFO64: libc::c_int = 4;
    const CPU_STATE_MAX: usize = 4;
    const PROC_PIDFDVNODEPATHINFO_FLAVOR: libc::c_int = 2;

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

    #[repr(C)]
    struct ProcFileInfo {
        fi_openflags: u32,
        fi_status: u32,
        fi_offset: libc::off_t,
        fi_type: i32,
        fi_guardflags: u32,
    }

    #[repr(C)]
    struct VnodeFdInfoWithPath {
        pfi: ProcFileInfo,
        pvip: libc::vnode_info_path,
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
                (&raw mut val).cast::<c_void>(),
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

    pub(super) fn sample_cpu_ticks() -> Option<Vec<[u32; 4]>> {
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
        if kr != KERN_SUCCESS || info_ptr.is_null() {
            return None;
        }
        let byte_len = (info_cnt as usize).saturating_mul(size_of::<i32>());
        let _guard = MachVmBuf {
            ptr: info_ptr,
            byte_len,
        };
        if num_cpu == 0 {
            return None;
        }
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
        Some(cur)
    }

    pub(super) fn sample_memory() -> Option<MemorySample> {
        let key: &CStr = c"hw.memsize";
        let mut total_bytes: u64 = 0;
        let mut len = size_of::<u64>();
        // SAFETY: Valid NUL-terminated sysctl key and writable stack `u64`.
        let rc = unsafe {
            libc::sysctlbyname(
                key.as_ptr(),
                (&raw mut total_bytes).cast::<c_void>(),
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

    fn c_char_grid_to_path(grid: &[[libc::c_char; 32]; 32]) -> Option<PathBuf> {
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

    pub(super) fn probe_process_cwd(pid: u32) -> Option<PathBuf> {
        let pid_i32 = libc::c_int::try_from(pid).ok()?;
        if pid_i32 <= 0 {
            return None;
        }
        // SAFETY: `libc::proc_vnodepathinfo` is a C POD struct; zero-initialization is valid.
        let mut vnode_info: libc::proc_vnodepathinfo = unsafe { zeroed() };
        let vnode_size = libc::c_int::try_from(size_of::<libc::proc_vnodepathinfo>()).ok()?;
        // SAFETY: `vnode_info` points to `vnode_size` writable bytes for `PROC_PIDVNODEPATHINFO`.
        let vnode_ret = unsafe {
            libc::proc_pidinfo(
                pid_i32,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&raw mut vnode_info).cast::<c_void>(),
                vnode_size,
            )
        };
        (vnode_ret == vnode_size)
            .then(|| c_char_grid_to_path(&vnode_info.pvi_cdir.vip_path))
            .flatten()
    }

    pub(super) fn inspect_process_runtime_meta(pid: u32) -> ProcessRuntimeMeta {
        let Ok(pid_i32) = libc::c_int::try_from(pid) else {
            return ProcessRuntimeMeta::default();
        };
        if pid_i32 <= 0 {
            return ProcessRuntimeMeta::default();
        }
        let cwd = probe_process_cwd(pid);

        // SAFETY: `libc::proc_bsdinfo` is a C POD struct; zero-initialization is valid.
        let mut bsd_info: libc::proc_bsdinfo = unsafe { zeroed() };
        let start_time = libc::c_int::try_from(size_of::<libc::proc_bsdinfo>())
            .ok()
            .and_then(|bsd_size| {
                // SAFETY: `bsd_info` points to `bsd_size` writable bytes for `PROC_PIDTBSDINFO`.
                let bsd_ret = unsafe {
                    libc::proc_pidinfo(
                        pid_i32,
                        libc::PROC_PIDTBSDINFO,
                        0,
                        (&raw mut bsd_info).cast::<c_void>(),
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

        const MAX_INSPECTED_FDS: usize = 512;
        const FD_LIST_HEADROOM: usize = 16;
        let mut open_paths = Vec::new();
        // SAFETY: Passing NULL with size 0 queries the required buffer size for `PROC_PIDLISTFDS`.
        let list_bytes = unsafe {
            libc::proc_pidinfo(pid_i32, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0)
        };
        let fd_entry_size = size_of::<libc::proc_fdinfo>();
        if list_bytes > 0 && fd_entry_size > 0 {
            let count = ((list_bytes as usize) / fd_entry_size)
                .saturating_add(FD_LIST_HEADROOM)
                .min(MAX_INSPECTED_FDS);
            // SAFETY: `libc::proc_fdinfo` is a C POD struct; zero-initialization is valid.
            let mut fds: Vec<libc::proc_fdinfo> = vec![unsafe { zeroed() }; count];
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
                let fdv_size = libc::c_int::try_from(size_of::<VnodeFdInfoWithPath>()).ok();
                if actual_bytes > 0 {
                    if let Some(fdv_size) = fdv_size {
                        let filled = ((actual_bytes as usize) / fd_entry_size).min(fds.len());
                        for fd_info in &fds[..filled] {
                            if fd_info.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
                                continue;
                            }
                            // SAFETY: `VnodeFdInfoWithPath` matches `struct vnode_fdinfowithpath` (C POD).
                            let mut fdv: VnodeFdInfoWithPath = unsafe { zeroed() };
                            // SAFETY: `fdv` points to `fdv_size` writable bytes for `PROC_PIDFDVNODEPATHINFO`.
                            let fdv_ret = unsafe {
                                libc::proc_pidfdinfo(
                                    pid_i32,
                                    fd_info.proc_fd,
                                    PROC_PIDFDVNODEPATHINFO_FLAVOR,
                                    (&raw mut fdv).cast::<c_void>(),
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
                buf.as_mut_ptr().cast::<c_void>(),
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

    pub(super) fn sample_descendant_proc_table(root_pids: &[u32]) -> Vec<PsProcEntry> {
        if root_pids.is_empty() {
            return Vec::new();
        }
        // SAFETY: `proc_listallpids(NULL, 0)` returns the PID COUNT (not bytes).
        let needed_pids = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if needed_pids <= 0 {
            return Vec::new();
        }
        let pid_size = size_of::<libc::c_int>();
        let cap = (needed_pids as usize).saturating_add(64).min(32_768);
        let mut pids = vec![0 as libc::c_int; cap];
        let Ok(buf_bytes) = libc::c_int::try_from(pids.len().saturating_mul(pid_size)) else {
            return Vec::new();
        };
        // SAFETY: `pids` holds `buf_bytes` writable bytes for `proc_listallpids`.
        let count_raw =
            unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast::<c_void>(), buf_bytes) };
        if count_raw <= 0 {
            return Vec::new();
        }
        let count = (count_raw as usize).min(pids.len());
        let Ok(bsd_size) = libc::c_int::try_from(size_of::<libc::proc_bsdinfo>()) else {
            return Vec::new();
        };

        let mut bsd_by_pid: HashMap<u32, (u32, String)> = HashMap::with_capacity(count);
        let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();

        for &raw_pid in &pids[..count] {
            if raw_pid <= 0 {
                continue;
            }
            // SAFETY: `libc::proc_bsdinfo` is a C POD struct.
            let mut bsd: libc::proc_bsdinfo = unsafe { zeroed() };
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

        let mut queue = VecDeque::new();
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
                let (program, args) =
                    read_process_argv_sysctl(pid).unwrap_or_else(|| (comm.clone(), Vec::new()));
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

    pub(super) fn probe_mux_tcc_permissions() -> Vec<MuxTccProbeEntry> {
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
}

impl HostProbePort for LiveMacOsHostProbe {
    fn local_hostname(&self) -> String {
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

    fn env_var_os(&self, key: &str) -> Option<OsString> {
        std::env::var_os(key).filter(|v| !v.is_empty())
    }

    fn unix_now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_millis()).ok())
            .unwrap_or(0)
    }

    fn sample_cpu_ticks(&self) -> Option<Vec<[u32; 4]>> {
        #[cfg(target_os = "macos")]
        {
            macos_ffi::sample_cpu_ticks()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn cpu_cluster_topology(&self) -> (u8, u8) {
        #[cfg(target_os = "macos")]
        {
            macos_ffi::host_cpu_cluster_topology()
        }
        #[cfg(not(target_os = "macos"))]
        {
            (0, 0)
        }
    }

    fn sample_memory(&self) -> Option<MemorySample> {
        #[cfg(target_os = "macos")]
        {
            macos_ffi::sample_memory()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn statvfs_usage(&self, path: &Path) -> Option<(f32, f32, u8)> {
        live_statvfs_usage(path)
    }

    fn sample_pid_rusage(&self, pid: u32) -> Option<HostPidRusage> {
        #[cfg(target_os = "macos")]
        {
            let raw = crate::fps_overlay::read_darwin_rusage_for_pid(pid)?;
            let timebase = crate::fps_overlay::query_mach_timebase();
            Some(HostPidRusage {
                total_ticks: raw.user_time.saturating_add(raw.system_time),
                phys_footprint_bytes: raw.phys_footprint_bytes,
                timebase,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = pid;
            None
        }
    }

    fn probe_process_cwd(&self, pid: u32) -> Option<PathBuf> {
        #[cfg(target_os = "macos")]
        {
            macos_ffi::probe_process_cwd(pid)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = pid;
            None
        }
    }

    fn inspect_process_runtime_meta(&self, pid: u32) -> ProcessRuntimeMeta {
        #[cfg(target_os = "macos")]
        {
            macos_ffi::inspect_process_runtime_meta(pid)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = pid;
            ProcessRuntimeMeta::default()
        }
    }

    fn sample_descendant_proc_table(&self, root_pids: &[u32]) -> Vec<PsProcEntry> {
        #[cfg(target_os = "macos")]
        {
            macos_ffi::sample_descendant_proc_table(root_pids)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = root_pids;
            Vec::new()
        }
    }

    fn run_readonly_cli(
        &self,
        program: &str,
        args: &[&str],
    ) -> Result<HostCliOutput, HostProbeError> {
        match std::process::Command::new(program).args(args).output() {
            Ok(out) => Ok(HostCliOutput {
                success: out.status.success(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            }),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                Err(HostProbeError::NotFound(format!("{program}: {err}")))
            }
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => Err(
                HostProbeError::PermissionDenied(format!("{program}: {err}")),
            ),
            Err(err) => Err(HostProbeError::Io(format!("{program}: {err}"))),
        }
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }

    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        std::fs::read_link(path)
    }

    fn symlink_metadata(&self, path: &Path) -> io::Result<HostFileMeta> {
        let meta = std::fs::symlink_metadata(path)?;
        Ok(std_metadata_to_host_meta(&meta))
    }

    fn metadata(&self, path: &Path) -> io::Result<HostFileMeta> {
        let meta = std::fs::metadata(path)?;
        Ok(std_metadata_to_host_meta(&meta))
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<HostDirEntry>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let Ok(entry) = entry else {
                continue;
            };
            let kind = entry.file_type().map_or(HostFileKind::Other, |ft| {
                if ft.is_symlink() {
                    HostFileKind::Symlink
                } else if ft.is_file() {
                    HostFileKind::File
                } else if ft.is_dir() {
                    HostFileKind::Dir
                } else {
                    HostFileKind::Other
                }
            });
            out.push(HostDirEntry {
                file_name: entry.file_name(),
                path: entry.path(),
                kind,
            });
        }
        Ok(out)
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        std::fs::read_to_string(path)
    }

    fn probe_mux_tcc_permissions(&self) -> Vec<MuxTccProbeEntry> {
        #[cfg(target_os = "macos")]
        {
            macos_ffi::probe_mux_tcc_permissions()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Vec::new()
        }
    }
}

// =========================================================================
// Deterministic Sim Adapter: FakeHostProbe
// =========================================================================

/// Per-operation probe call counts recorded by [`FakeHostProbe`] for boundary assertions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FakeHostProbeCounts {
    pub hostname: u64,
    pub env: u64,
    pub unix_now_ms: u64,
    pub cpu_ticks: u64,
    pub cpu_topology: u64,
    pub memory: u64,
    pub statvfs: u64,
    pub pid_rusage: u64,
    pub process_cwd: u64,
    pub process_meta: u64,
    pub descendant_procs: u64,
    pub cli: u64,
    pub canonicalize: u64,
    pub read_link: u64,
    pub symlink_metadata: u64,
    pub metadata: u64,
    pub read_dir: u64,
    pub read_to_string: u64,
    pub tcc_folder: u64,
    pub mux_tcc: u64,
    pub unseeded_rejections: u64,
}

#[derive(Debug, Clone)]
struct FakeFsEntry {
    meta: HostFileMeta,
    content: Option<String>,
    symlink_target: Option<PathBuf>,
}

#[derive(Debug, Default)]
struct FakeHostProbeInner {
    strict_unseeded: bool,
    hostname: Option<String>,
    env: BTreeMap<String, OsString>,
    unix_now_ms: u64,
    cpu_ticks_queue: Vec<Vec<[u32; 4]>>,
    cpu_ticks_current: Option<Vec<[u32; 4]>>,
    cpu_topology: (u8, u8),
    memory: Option<MemorySample>,
    volumes: BTreeMap<PathBuf, (f32, f32, u8)>,
    pid_rusage: HashMap<u32, Vec<HostPidRusage>>,
    pid_rusage_sticky: HashMap<u32, HostPidRusage>,
    process_cwd: HashMap<u32, PathBuf>,
    process_meta: HashMap<u32, ProcessRuntimeMeta>,
    descendant_procs: Vec<PsProcEntry>,
    descendant_procs_seeded: bool,
    cli_responses: BTreeMap<(String, Vec<String>), Result<HostCliOutput, HostProbeError>>,
    cli_program_defaults: BTreeMap<String, Result<HostCliOutput, HostProbeError>>,
    fs_entries: BTreeMap<PathBuf, FakeFsEntry>,
    path_errors: BTreeMap<PathBuf, io::ErrorKind>,
    counts: FakeHostProbeCounts,
    path_probes: Vec<PathBuf>,
    unseeded_log: Vec<String>,
}

impl FakeHostProbeInner {
    fn find_path_error(&self, path: &Path) -> Option<io::ErrorKind> {
        for ancestor in path.ancestors() {
            if let Some(&kind) = self.path_errors.get(ancestor) {
                return Some(kind);
            }
        }
        None
    }

    fn record_unseeded(&mut self, op: &str) {
        self.counts.unseeded_rejections += 1;
        self.unseeded_log.push(op.to_owned());
    }
}

/// Deterministic in-memory [`HostProbePort`] sim adapter for Tier 1–4 tests (`PROG-042`, `PROG-043`).
///
/// Cloning shares the same underlying state so tests can inspect [`FakeHostProbe::counts`] and
/// inject `EPERM`/TCC failures or binary updates while `WorkspaceDataEngine` or `MuxRuntime`
/// holds another handle. Never touches the real OS, filesystem, subprocesses, or environment.
#[derive(Debug, Clone, Default)]
pub struct FakeHostProbe {
    inner: Arc<Mutex<FakeHostProbeInner>>,
}

impl FakeHostProbe {
    /// Creates an empty deterministic sim probe (zero host/OS access).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a strict fail-closed sim probe that records and rejects every unseeded operation
    /// (`HostProbeError::Unseeded` / `PermissionDenied`) so accidental unmocked probes cannot hide.
    #[must_use]
    pub fn strict_unseeded() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeHostProbeInner {
                strict_unseeded: true,
                ..FakeHostProbeInner::default()
            })),
        }
    }

    /// Returns a snapshot of all recorded probe call counts.
    #[must_use]
    pub fn counts(&self) -> FakeHostProbeCounts {
        self.inner
            .lock()
            .map(|g| g.counts.clone())
            .unwrap_or_default()
    }

    /// Returns how many filesystem/TCC operations targeted `prefix` or any descendant.
    #[must_use]
    pub fn path_probe_count(&self, prefix: &Path) -> u64 {
        self.inner.lock().map_or(0, |g| {
            g.path_probes
                .iter()
                .filter(|p| p.starts_with(prefix))
                .count() as u64
        })
    }

    /// Returns the list of unseeded operations rejected in strict mode.
    #[must_use]
    pub fn unseeded_log(&self) -> Vec<String> {
        self.inner
            .lock()
            .map(|g| g.unseeded_log.clone())
            .unwrap_or_default()
    }

    pub fn set_env(&self, key: impl Into<String>, value: impl AsRef<OsStr>) {
        if let Ok(mut g) = self.inner.lock() {
            g.env.insert(key.into(), value.as_ref().to_os_string());
        }
    }

    pub fn set_unix_now_ms(&self, ms: u64) {
        if let Ok(mut g) = self.inner.lock() {
            g.unix_now_ms = ms;
        }
    }

    /// Enqueues a CPU tick sample to be returned on the next `sample_cpu_ticks()` call.
    /// Once the queue drains, the last queued sample (or `set_cpu_ticks`) remains sticky.
    pub fn push_cpu_ticks(&self, ticks: Vec<[u32; 4]>) {
        if let Ok(mut g) = self.inner.lock() {
            g.cpu_ticks_queue.push(ticks);
        }
    }

    pub fn set_cpu_ticks(&self, ticks: Option<Vec<[u32; 4]>>) {
        if let Ok(mut g) = self.inner.lock() {
            g.cpu_ticks_queue.clear();
            g.cpu_ticks_current = ticks;
        }
    }

    pub fn set_cpu_topology(&self, p_cores: u8, e_cores: u8) {
        if let Ok(mut g) = self.inner.lock() {
            g.cpu_topology = (p_cores, e_cores);
        }
    }

    pub fn set_memory(&self, sample: Option<MemorySample>) {
        if let Ok(mut g) = self.inner.lock() {
            g.memory = sample;
        }
    }

    pub fn set_volume_usage(&self, path: impl Into<PathBuf>, used_gb: f32, total_gb: f32, pct: u8) {
        if let Ok(mut g) = self.inner.lock() {
            g.volumes.insert(path.into(), (used_gb, total_gb, pct));
        }
    }

    /// Enqueues a per-PID rusage sample (FIFO); last sample remains sticky once queue drains.
    pub fn push_pid_rusage(&self, pid: u32, rusage: HostPidRusage) {
        if let Ok(mut g) = self.inner.lock() {
            g.pid_rusage.entry(pid).or_default().push(rusage);
        }
    }

    pub fn set_descendant_procs(&self, procs: Vec<PsProcEntry>) {
        if let Ok(mut g) = self.inner.lock() {
            g.descendant_procs = procs;
            g.descendant_procs_seeded = true;
        }
    }

    pub fn set_cli_response(
        &self,
        program: impl Into<String>,
        args: &[&str],
        response: Result<HostCliOutput, HostProbeError>,
    ) {
        if let Ok(mut g) = self.inner.lock() {
            let owned_args = args.iter().map(|s| (*s).to_owned()).collect();
            g.cli_responses
                .insert((program.into(), owned_args), response);
        }
    }

    pub fn set_cli_program_default(
        &self,
        program: impl Into<String>,
        response: Result<HostCliOutput, HostProbeError>,
    ) {
        if let Ok(mut g) = self.inner.lock() {
            g.cli_program_defaults.insert(program.into(), response);
        }
    }

    /// Registers a directory (and its ancestor directories) in the in-memory filesystem.
    pub fn add_dir(&self, path: impl Into<PathBuf>) {
        if let Ok(mut g) = self.inner.lock() {
            let path = path.into();
            let mut ino = (g.fs_entries.len() as u64).saturating_add(1);
            for ancestor in path.ancestors() {
                if ancestor.as_os_str().is_empty() {
                    continue;
                }
                g.fs_entries
                    .entry(ancestor.to_path_buf())
                    .or_insert_with(|| {
                        ino = ino.saturating_add(1);
                        FakeFsEntry {
                            meta: HostFileMeta::directory(1, ino),
                            content: None,
                            symlink_target: None,
                        }
                    });
            }
        }
    }

    /// Registers a regular file (auto-creating ancestor directories) in the in-memory filesystem.
    pub fn add_file(&self, path: impl Into<PathBuf>, content: impl Into<String>, mtime_secs: i64) {
        let path = path.into();
        let content = content.into();
        if let Some(parent) = path.parent() {
            self.add_dir(parent);
        }
        if let Ok(mut g) = self.inner.lock() {
            let ino = (g.fs_entries.len() as u64).saturating_add(100);
            let len = content.len() as u64;
            g.fs_entries.insert(
                path,
                FakeFsEntry {
                    meta: HostFileMeta::regular_file(0o644, 1, ino, mtime_secs, len),
                    content: Some(content),
                    symlink_target: None,
                },
            );
        }
    }

    /// Registers or updates an executable binary identity for [`crate::live_data::BinaryWatch`].
    pub fn set_executable_identity(&self, path: impl Into<PathBuf>, identity: BinaryIdentity) {
        let path = path.into();
        if let Some(parent) = path.parent() {
            self.add_dir(parent);
        }
        if let Ok(mut g) = self.inner.lock() {
            g.fs_entries.insert(
                path,
                FakeFsEntry {
                    meta: HostFileMeta {
                        kind: HostFileKind::File,
                        mode: 0o755,
                        dev: identity.dev,
                        ino: identity.ino,
                        mtime_secs: identity.mtime_secs,
                        mtime_nanos: identity.mtime_nanos,
                        len: 4096,
                    },
                    content: None,
                    symlink_target: None,
                },
            );
        }
    }

    /// Registers a symlink in the in-memory filesystem.
    pub fn add_symlink(&self, link_path: impl Into<PathBuf>, target: impl Into<PathBuf>) {
        let link_path = link_path.into();
        if let Some(parent) = link_path.parent() {
            self.add_dir(parent);
        }
        if let Ok(mut g) = self.inner.lock() {
            let ino = (g.fs_entries.len() as u64).saturating_add(200);
            g.fs_entries.insert(
                link_path,
                FakeFsEntry {
                    meta: HostFileMeta {
                        kind: HostFileKind::Symlink,
                        mode: 0o777,
                        dev: 1,
                        ino,
                        mtime_secs: 0,
                        mtime_nanos: 0,
                        len: 0,
                    },
                    content: None,
                    symlink_target: Some(target.into()),
                },
            );
        }
    }

    /// Injects or clears an OS I/O error (e.g. `io::ErrorKind::PermissionDenied` for `EPERM`)
    /// Injects or clears an OS I/O error (`PermissionDenied`, `NotFound`, etc.)
    /// for `path` and all descendants (checked on both lexical and symlink-resolved paths).
    pub fn set_path_error(&self, path: impl Into<PathBuf>, kind: Option<io::ErrorKind>) {
        if let Ok(mut g) = self.inner.lock() {
            let p = path.into();
            if let Some(k) = kind {
                g.path_errors.insert(p, k);
            } else {
                g.path_errors.remove(&p);
            }
        }
    }

    fn resolve_symlink_chain(inner: &FakeHostProbeInner, path: &Path) -> io::Result<PathBuf> {
        let mut cur = PathBuf::new();
        let mut remaining: VecDeque<OsString> = VecDeque::new();
        for comp in path.components() {
            match comp {
                Component::RootDir => remaining.push_back(OsString::from("/")),
                Component::CurDir => {}
                Component::ParentDir => remaining.push_back(OsString::from("..")),
                Component::Normal(seg) => remaining.push_back(seg.to_os_string()),
                Component::Prefix(p) => remaining.push_back(p.as_os_str().to_os_string()),
            }
        }
        let mut hops: usize = 0;
        while let Some(seg) = remaining.pop_front() {
            if seg == OsStr::new("/") {
                cur = PathBuf::from("/");
                continue;
            }
            if seg == OsStr::new("..") {
                cur.pop();
                continue;
            }
            cur.push(&seg);
            if let Some(entry) = inner.fs_entries.get(&cur) {
                if let Some(ref target) = entry.symlink_target {
                    hops = hops.saturating_add(1);
                    if hops > 16 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("symlink loop resolving {}", path.display()),
                        ));
                    }
                    let mut target_segs: Vec<OsString> = Vec::new();
                    for tcomp in target.components() {
                        match tcomp {
                            Component::RootDir => target_segs.push(OsString::from("/")),
                            Component::CurDir => {}
                            Component::ParentDir => target_segs.push(OsString::from("..")),
                            Component::Normal(s) => target_segs.push(s.to_os_string()),
                            Component::Prefix(p) => {
                                target_segs.push(p.as_os_str().to_os_string());
                            }
                        }
                    }
                    if target.is_absolute() {
                        cur = PathBuf::new();
                    } else {
                        cur.pop();
                    }
                    for s in target_segs.into_iter().rev() {
                        remaining.push_front(s);
                    }
                }
            }
        }
        Ok(cur)
    }
}

impl HostProbePort for FakeHostProbe {
    fn local_hostname(&self) -> String {
        let Ok(mut g) = self.inner.lock() else {
            return "localhost".to_owned();
        };
        g.counts.hostname += 1;
        if let Some(ref host) = g.hostname {
            return host.clone();
        }
        if g.strict_unseeded {
            g.record_unseeded("local_hostname");
        }
        "localhost".to_owned()
    }

    fn env_var_os(&self, key: &str) -> Option<OsString> {
        let Ok(mut g) = self.inner.lock() else {
            return None;
        };
        g.counts.env += 1;
        let val = g.env.get(key).cloned();
        if val.is_none() && g.strict_unseeded {
            g.record_unseeded(&format!("env_var_os({key})"));
        }
        val
    }

    fn unix_now_ms(&self) -> u64 {
        let Ok(mut g) = self.inner.lock() else {
            return 0;
        };
        g.counts.unix_now_ms += 1;
        g.unix_now_ms
    }

    fn sample_cpu_ticks(&self) -> Option<Vec<[u32; 4]>> {
        let Ok(mut g) = self.inner.lock() else {
            return None;
        };
        g.counts.cpu_ticks += 1;
        if !g.cpu_ticks_queue.is_empty() {
            let next = g.cpu_ticks_queue.remove(0);
            g.cpu_ticks_current = Some(next.clone());
            return Some(next);
        }
        if g.cpu_ticks_current.is_none() && g.strict_unseeded {
            g.record_unseeded("sample_cpu_ticks");
        }
        g.cpu_ticks_current.clone()
    }

    fn cpu_cluster_topology(&self) -> (u8, u8) {
        let Ok(mut g) = self.inner.lock() else {
            return (0, 0);
        };
        g.counts.cpu_topology += 1;
        g.cpu_topology
    }

    fn sample_memory(&self) -> Option<MemorySample> {
        let Ok(mut g) = self.inner.lock() else {
            return None;
        };
        g.counts.memory += 1;
        if g.memory.is_none() && g.strict_unseeded {
            g.record_unseeded("sample_memory");
        }
        g.memory
    }

    fn statvfs_usage(&self, path: &Path) -> Option<(f32, f32, u8)> {
        let Ok(mut g) = self.inner.lock() else {
            return None;
        };
        g.counts.statvfs += 1;
        let res = g.volumes.get(path).copied();
        if res.is_none() && g.strict_unseeded {
            g.record_unseeded(&format!("statvfs_usage({})", path.display()));
        }
        res
    }

    fn sample_pid_rusage(&self, pid: u32) -> Option<HostPidRusage> {
        let Ok(mut g) = self.inner.lock() else {
            return None;
        };
        g.counts.pid_rusage += 1;
        if let Some(queue) = g.pid_rusage.get_mut(&pid) {
            if !queue.is_empty() {
                let next = queue.remove(0);
                g.pid_rusage_sticky.insert(pid, next);
                return Some(next);
            }
        }
        let res = g.pid_rusage_sticky.get(&pid).copied();
        if res.is_none() && g.strict_unseeded {
            g.record_unseeded(&format!("sample_pid_rusage({pid})"));
        }
        res
    }

    fn probe_process_cwd(&self, pid: u32) -> Option<PathBuf> {
        let Ok(mut g) = self.inner.lock() else {
            return None;
        };
        g.counts.process_cwd += 1;
        let res = g.process_cwd.get(&pid).cloned();
        if res.is_none() && g.strict_unseeded {
            g.record_unseeded(&format!("probe_process_cwd({pid})"));
        }
        res
    }

    fn inspect_process_runtime_meta(&self, pid: u32) -> ProcessRuntimeMeta {
        let Ok(mut g) = self.inner.lock() else {
            return ProcessRuntimeMeta::default();
        };
        g.counts.process_meta += 1;
        if let Some(meta) = g.process_meta.get(&pid) {
            return meta.clone();
        }
        if g.strict_unseeded {
            g.record_unseeded(&format!("inspect_process_runtime_meta({pid})"));
        }
        ProcessRuntimeMeta::default()
    }

    fn sample_descendant_proc_table(&self, _root_pids: &[u32]) -> Vec<PsProcEntry> {
        let Ok(mut g) = self.inner.lock() else {
            return Vec::new();
        };
        g.counts.descendant_procs += 1;
        if !g.descendant_procs_seeded && g.strict_unseeded {
            g.record_unseeded("sample_descendant_proc_table");
        }
        g.descendant_procs.clone()
    }

    fn run_readonly_cli(
        &self,
        program: &str,
        args: &[&str],
    ) -> Result<HostCliOutput, HostProbeError> {
        let Ok(mut g) = self.inner.lock() else {
            return Err(HostProbeError::Io(
                "fake host probe lock poisoned".to_owned(),
            ));
        };
        g.counts.cli += 1;
        let key = (
            program.to_owned(),
            args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        );
        if let Some(resp) = g.cli_responses.get(&key) {
            return resp.clone();
        }
        if let Some(resp) = g.cli_program_defaults.get(program) {
            return resp.clone();
        }
        if g.strict_unseeded {
            g.record_unseeded(&format!("run_readonly_cli({program})"));
            return Err(HostProbeError::Unseeded("run_readonly_cli"));
        }
        Err(HostProbeError::NotFound(format!("unseeded CLI: {program}")))
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        let Ok(mut g) = self.inner.lock() else {
            return Err(io::Error::other("fake host probe lock poisoned"));
        };
        g.counts.canonicalize += 1;
        g.path_probes.push(path.to_path_buf());
        if let Some(kind) = g.find_path_error(path) {
            return Err(io::Error::new(
                kind,
                format!("injected error on {}", path.display()),
            ));
        }
        let resolved = Self::resolve_symlink_chain(&g, path)?;
        if let Some(kind) = g.find_path_error(&resolved) {
            return Err(io::Error::new(
                kind,
                format!("injected error on {}", resolved.display()),
            ));
        }
        if g.fs_entries.contains_key(&resolved) {
            return Ok(resolved);
        }
        if g.strict_unseeded {
            g.record_unseeded(&format!("canonicalize({})", path.display()));
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unseeded canonicalize in strict FakeHostProbe",
            ));
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("not found: {}", path.display()),
        ))
    }

    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        let Ok(mut g) = self.inner.lock() else {
            return Err(io::Error::other("fake host probe lock poisoned"));
        };
        g.counts.read_link += 1;
        g.path_probes.push(path.to_path_buf());
        if let Some(kind) = g.find_path_error(path) {
            return Err(io::Error::new(
                kind,
                format!("injected error on {}", path.display()),
            ));
        }
        if let Some(entry) = g.fs_entries.get(path) {
            if let Some(ref target) = entry.symlink_target {
                return Ok(target.clone());
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a symlink: {}", path.display()),
            ));
        }
        if g.strict_unseeded {
            g.record_unseeded(&format!("read_link({})", path.display()));
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unseeded read_link in strict FakeHostProbe",
            ));
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a symlink: {}", path.display()),
        ))
    }

    fn symlink_metadata(&self, path: &Path) -> io::Result<HostFileMeta> {
        let Ok(mut g) = self.inner.lock() else {
            return Err(io::Error::other("fake host probe lock poisoned"));
        };
        g.counts.symlink_metadata += 1;
        g.path_probes.push(path.to_path_buf());
        if let Some(kind) = g.find_path_error(path) {
            return Err(io::Error::new(
                kind,
                format!("injected error on {}", path.display()),
            ));
        }
        if let Some(entry) = g.fs_entries.get(path) {
            return Ok(entry.meta);
        }
        if g.strict_unseeded {
            g.record_unseeded(&format!("symlink_metadata({})", path.display()));
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("not found: {}", path.display()),
        ))
    }

    fn metadata(&self, path: &Path) -> io::Result<HostFileMeta> {
        let Ok(mut g) = self.inner.lock() else {
            return Err(io::Error::other("fake host probe lock poisoned"));
        };
        g.counts.metadata += 1;
        g.path_probes.push(path.to_path_buf());
        if let Some(kind) = g.find_path_error(path) {
            return Err(io::Error::new(
                kind,
                format!("injected error on {}", path.display()),
            ));
        }
        let resolved = Self::resolve_symlink_chain(&g, path)?;
        if let Some(kind) = g.find_path_error(&resolved) {
            return Err(io::Error::new(
                kind,
                format!("injected error on {}", resolved.display()),
            ));
        }
        if let Some(entry) = g.fs_entries.get(&resolved) {
            return Ok(entry.meta);
        }
        if g.strict_unseeded {
            g.record_unseeded(&format!("metadata({})", path.display()));
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("not found: {}", path.display()),
        ))
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<HostDirEntry>> {
        let Ok(mut g) = self.inner.lock() else {
            return Err(io::Error::other("fake host probe lock poisoned"));
        };
        g.counts.read_dir += 1;
        g.path_probes.push(path.to_path_buf());
        if let Some(kind) = g.find_path_error(path) {
            return Err(io::Error::new(
                kind,
                format!("injected error on {}", path.display()),
            ));
        }
        let resolved = Self::resolve_symlink_chain(&g, path)?;
        if let Some(kind) = g.find_path_error(&resolved) {
            return Err(io::Error::new(
                kind,
                format!("injected error on {}", resolved.display()),
            ));
        }
        let Some(dir_entry) = g.fs_entries.get(&resolved) else {
            if g.strict_unseeded {
                g.record_unseeded(&format!("read_dir({})", path.display()));
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unseeded read_dir in strict FakeHostProbe",
                ));
            }
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("not found: {}", path.display()),
            ));
        };
        if !dir_entry.meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("not a directory: {}", path.display()),
            ));
        }
        let mut out = Vec::new();
        for (candidate, entry) in &g.fs_entries {
            if candidate == &resolved {
                continue;
            }
            if candidate.parent() == Some(resolved.as_path()) {
                if let Some(name) = candidate.file_name() {
                    out.push(HostDirEntry {
                        file_name: name.to_os_string(),
                        path: candidate.clone(),
                        kind: entry.meta.kind,
                    });
                }
            }
        }
        Ok(out)
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        let Ok(mut g) = self.inner.lock() else {
            return Err(io::Error::other("fake host probe lock poisoned"));
        };
        g.counts.read_to_string += 1;
        g.path_probes.push(path.to_path_buf());
        if let Some(kind) = g.find_path_error(path) {
            return Err(io::Error::new(
                kind,
                format!("injected error on {}", path.display()),
            ));
        }
        let resolved = Self::resolve_symlink_chain(&g, path)?;
        if let Some(kind) = g.find_path_error(&resolved) {
            return Err(io::Error::new(
                kind,
                format!("injected error on {}", resolved.display()),
            ));
        }
        if let Some(entry) = g.fs_entries.get(&resolved) {
            if let Some(ref content) = entry.content {
                return Ok(content.clone());
            }
        }
        if g.strict_unseeded {
            g.record_unseeded(&format!("read_to_string({})", path.display()));
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unseeded read_to_string in strict FakeHostProbe",
            ));
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("not found: {}", path.display()),
        ))
    }

    fn probe_tcc_folder(&self, path: &Path) -> io::Result<()> {
        if let Ok(mut g) = self.inner.lock() {
            g.counts.tcc_folder += 1;
        }
        self.read_dir(path).map(|_| ())
    }

    fn probe_mux_tcc_permissions(&self) -> Vec<MuxTccProbeEntry> {
        let Ok(mut g) = self.inner.lock() else {
            return Vec::new();
        };
        g.counts.mux_tcc += 1;
        if g.strict_unseeded {
            g.record_unseeded("probe_mux_tcc_permissions");
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_unseeded_fake_probe_fails_closed_without_host_access(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let probe = FakeHostProbe::strict_unseeded();
        if std::env::var_os("OWO_EXPECT_FAIL_PROOF").is_some() {
            let _ = probe.run_readonly_cli("git", &["status"])?;
        }
        assert_eq!(
            probe.run_readonly_cli("git", &["status"]),
            Err(HostProbeError::Unseeded("run_readonly_cli"))
        );
        let dir_err = probe.read_dir(Path::new("/tmp"));
        assert!(dir_err.is_err());
        assert_eq!(
            dir_err.err().map(|e| e.kind()),
            Some(io::ErrorKind::PermissionDenied)
        );
        assert!(probe.sample_cpu_ticks().is_none());
        assert!(probe.sample_memory().is_none());
        assert_eq!(
            probe
                .read_link(Path::new("/tmp/missing"))
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::PermissionDenied)
        );
        assert!(probe.sample_descendant_proc_table(&[1]).is_empty());
        assert!(probe.probe_mux_tcc_permissions().is_empty());
        let counts = probe.counts();
        assert_eq!(counts.cli, 1);
        assert_eq!(counts.read_dir, 1);
        assert_eq!(counts.cpu_ticks, 1);
        assert_eq!(counts.memory, 1);
        assert_eq!(counts.read_link, 1);
        assert_eq!(counts.descendant_procs, 1);
        assert_eq!(counts.mux_tcc, 1);
        assert_eq!(counts.unseeded_rejections, 7);
        assert_eq!(probe.unseeded_log().len(), 7);
        Ok(())
    }

    #[test]
    fn fake_probe_serves_seeded_fs_symlinks_and_eperm_faults(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let probe = FakeHostProbe::new();
        let dir = PathBuf::from("/sim/home/Documents/proj");
        probe.add_file(dir.join("artifacts/report.md"), "# Report", 1_700_000_000);
        probe.add_symlink("/sim/link", &dir);

        assert_eq!(probe.canonicalize(Path::new("/sim/link"))?, dir);
        // Symlinked ancestor components must resolve cleanly too.
        assert_eq!(
            probe.canonicalize(Path::new("/sim/link/artifacts/report.md"))?,
            dir.join("artifacts/report.md")
        );
        assert_eq!(
            probe.read_to_string(Path::new("/sim/link/artifacts/report.md"))?,
            "# Report"
        );
        let entries = probe.read_dir(Path::new("/sim/link/artifacts"))?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file_name, OsStr::new("report.md"));

        // Path errors on the resolved target must block access through symlinks too.
        probe.set_path_error(&dir, Some(io::ErrorKind::PermissionDenied));
        let err = probe.read_dir(Path::new("/sim/link/artifacts"));
        assert_eq!(
            err.err().map(|e| e.kind()),
            Some(io::ErrorKind::PermissionDenied)
        );
        let tcc_err = probe.probe_tcc_folder(Path::new("/sim/link"));
        assert_eq!(
            tcc_err.err().map(|e| e.kind()),
            Some(io::ErrorKind::PermissionDenied)
        );
        assert!(probe.path_probe_count(Path::new("/sim/link")) >= 5);

        // Symlink cycles must return an error rather than infinite recursion.
        probe.add_symlink("/sim/loop_a", "/sim/loop_b");
        probe.add_symlink("/sim/loop_b", "/sim/loop_a");
        let loop_err = probe.canonicalize(Path::new("/sim/loop_a"));
        assert_eq!(
            loop_err.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidInput)
        );
        Ok(())
    }
}
