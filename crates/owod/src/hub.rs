//! Frozen 5-primitive `owod` microkernel hub (`service.*`, `config.*`, `state.*`/`events.*`,
//! `log.*`, `stream.open`), zero-parse `&RawValue` forwarding, `kqueue` `EVFILT_PROC` cleanup,
//! `2s` on-demand hung-daemon eviction, and `hub.draining` graceful `launchd` handoff.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use owo_ctl::manifest::{is_system_applications_bundle, is_trusted_bundle_owner_and_mode};
use owo_ctl::{
    accept_hello_frame, canonical_args_digest, canonical_config_entries_binding,
    canonical_raw_args_digest, decode_borrowed_raw_payload, encode_borrowed_raw_frame,
    encode_frame, encode_inband_frame, is_legacy_secret_key, is_valid_service_id,
    parse_wire_header, recv_stream_fd, redact_fields, send_stream_fd,
    validate_peering_notification, validate_product_write_scope, AbilitiesGetParams,
    BorrowedRawEnvelope, CallerIdentity, Clock, ComponentListParams, ConfigSetEntry,
    ConfigSetParams, CtlError, CtlUnixListener, Envelope, ErrorCode, ErrorObject, EventEmitParams,
    EventSubscribeParams, FrameDecoder, FrameHeaderKind, HealthReportParams,
    HelloHandshakeOutcome, HelloSnapshot, HubDrainingParams, HubDrainingReason, HubHandoffMode,
    IdempotencyAbortGuard, IdempotencyDecision, IdempotencyTable, InbandFrame, InflightTracker,
    LogLevel, PeerAuthPolicy, PeerCodeSigningIdentity, PeerRole,
    ProtocolCompat, RawEnvelope, RawWireFrame, RegisterParams, ResolvedPeerAuth, RpcCancelParams,
    RpcCancelResult, ServerConfig, ServiceCallParams, ServiceHealthStatus, StateDeltaParams,
    StateGetParams, StatePublishParams, StateWatchParams, StreamCloseParams, StreamCreditParams,
    StreamFdKind, StreamOpenNotify, StreamOpenParams, StreamTransport, UptimeClock, VerifiedPeer,
    APPROVALS_DIR_NAME, APP_NAP_PING_INTERVAL_MS, FEATURE_CALLER_IDENTITY, FEATURE_SCM_RIGHTS,
    FRAME_HEADER_LEN,
    HANDSHAKE_TIMEOUT_MS, MAX_FRAME_BYTES, METHOD_STREAM_CLOSE, METHOD_STREAM_CREDIT, REDACTED,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use crate::approval::{ApprovalCheckRequest, ApprovalStore};
use crate::config_store::{
    ConfigHistoryFilter, ConfigStore, ConfigStoreError, ConfigWriteOutcome, ConfigWriteRequest,
};
use crate::db_migrations::now_unix_ms;
use crate::log_store::{
    LogEmitInput, LogKind, LogQueryFilter, LogStore, LogStoreConfig, LogStoreError, LogStoreStats,
    LogSubscribeFilter, LogSubscription, LogSubscriptionItem,
};
use crate::reactor::{Reactor, ReactorEvent, ReactorWaker, TOKEN_PEER_BASE};
use crate::registry::{
    default_app_bundle_dirs, derive_install_prefix, infer_owning_root_for_component_dir,
    unavailable_service_error, ComponentLaunchSpec, ComponentScanRoot, DiscoveredComponent,
    EvictedService, EvictionReason, OwnerIdentity, ProcExitWatcher, ServiceHealthRecord,
    ServiceRegistry, ValidatedCall, DEFAULT_BOOT_RECONCILE_WINDOW_MS, DEFAULT_HUNG_EVICTION_MS,
};
use crate::state_bus::{
    next_monotonic_seq, CleanupSummary, EventBus, EventDelivery, EventSubscribeOutcome,
    LeaseRecord, StateDelivery, StateTable, StateWatchOutcome, DEFAULT_SUBSCRIBER_RING_CAPACITY,
};
use crate::stream_broker::{dup_fd_cloexec, BrokeredStream, StreamBroker, StreamPeerContext};
use crate::supervisor::{
    SupervisedComponentHealth, Supervisor, SupervisorAction, SupervisorConfig,
};

/// Frozen 5-primitive microkernel verb families enforced by `owod` (`CHARTER.md` §3).
pub const KERNEL_PRIMITIVES: [&str; 5] = [
    "service.*",
    "config.*",
    "state.*/events.*",
    "log.*",
    "stream.open",
];

/// Default transparent on-demand cold-start registration timeout (`5s`, `v2-master.md`).
pub const DEFAULT_COLD_START_TIMEOUT_MS: u64 = 5_000;

/// Maximum stderr tail bytes captured from a failing cold-start launch.
const MAX_STDERR_TAIL_BYTES: usize = 512;

/// Outcome of cold-starting a discovered component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchOutcome {
    pub pid: Option<u32>,
    pub method: String,
    pub detail: Option<String>,
}

/// Structured failure returned when cold-starting or stopping a component fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchFailure {
    pub message: String,
    pub stderr_tail: Option<String>,
    pub recovery_cmd: String,
}

/// Injectable seam for cold-starting and stopping discovered components (`PROG-038`).
pub trait ComponentLauncher: Send + Sync {
    fn start_component(
        &self,
        service_id: &str,
        spec: &ComponentLaunchSpec,
        socket_path: Option<&Path>,
    ) -> Result<LaunchOutcome, LaunchFailure>;

    fn stop_component(
        &self,
        service_id: &str,
        spec: Option<&ComponentLaunchSpec>,
        running_pid: Option<i32>,
    ) -> Result<String, LaunchFailure>;

    /// Optional non-blocking peek of any stderr emitted by a directly spawned component process.
    fn recent_stderr_tail(&self, _service_id: &str) -> Option<String> {
        None
    }
}

struct SpawnedProcess {
    child: Child,
    stderr: Option<ChildStderr>,
    stderr_buf: Vec<u8>,
}

impl SpawnedProcess {
    fn drain_stderr_nonblocking(&mut self) {
        let Some(ref mut stderr) = self.stderr else {
            return;
        };
        let mut chunk = [0u8; 256];
        loop {
            match stderr.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    self.stderr_buf.extend_from_slice(&chunk[..n]);
                    if self.stderr_buf.len() > MAX_STDERR_TAIL_BYTES * 2 {
                        let keep_from = self.stderr_buf.len() - MAX_STDERR_TAIL_BYTES;
                        self.stderr_buf.drain(..keep_from);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    fn stderr_tail(&mut self) -> Option<String> {
        self.drain_stderr_nonblocking();
        tail_utf8(&self.stderr_buf)
    }
}

/// Environment variable gating live host `/bin/launchctl` and LaunchServices `/usr/bin/open`
/// calls in `SystemComponentLauncher` (#309, #343, #376).
const OWO_LAUNCHCTL_ENV: &str = "OWO_LAUNCHCTL";

/// Validates the `OWO_LAUNCHCTL` policy env var fail-closed.
///
/// Unset or empty allows live `/bin/launchctl` and `/usr/bin/open` LaunchServices launches;
/// `"forbid"` or any unrecognized value refuses.
fn check_launchctl_env(launchctl_env: Option<&OsStr>) -> Result<(), LaunchFailure> {
    let message = match launchctl_env {
        None => return Ok(()),
        Some(val) if val.is_empty() => return Ok(()),
        Some(val) if val == OsStr::new("forbid") => format!(
            "refusing host launchd/LaunchServices operation: {OWO_LAUNCHCTL_ENV}=forbid is set"
        ),
        Some(other) => format!(
            "refusing host launchd/LaunchServices operation: unsupported {OWO_LAUNCHCTL_ENV} value '{}' (expected unset/empty or 'forbid')",
            other.to_string_lossy()
        ),
    };
    Err(LaunchFailure {
        message,
        stderr_tail: None,
        recovery_cmd: format!("unset {OWO_LAUNCHCTL_ENV} or inject a mock launcher"),
    })
}

/// Production [`ComponentLauncher`] dispatching `.app` bundles via `/usr/bin/open -g -a`,
/// LaunchAgents via `/bin/launchctl kickstart`, and verified prefix-relative binaries directly.
#[derive(Default)]
pub struct SystemComponentLauncher {
    spawned: Mutex<HashMap<String, SpawnedProcess>>,
}

impl SystemComponentLauncher {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn spawn_direct(
        &self,
        service_id: &str,
        bin_path: &Path,
        spec: &ComponentLaunchSpec,
        socket_path: Option<&Path>,
    ) -> Result<LaunchOutcome, LaunchFailure> {
        verify_launch_binary(bin_path).map_err(|msg| LaunchFailure {
            message: msg,
            stderr_tail: None,
            recovery_cmd: "owo doctor".to_owned(),
        })?;

        let owo_home_str = std::env::var("OWO_HOME")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| spec.owning_root.display().to_string());
        let args: Vec<String> = spec
            .args
            .iter()
            .map(|a| a.replace("${OWO_HOME}", &owo_home_str))
            .collect();

        let mut cmd = Command::new(bin_path);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        for (k, v) in &spec.env {
            cmd.env(k, v.replace("${OWO_HOME}", &owo_home_str));
        }
        if let Some(sock) = socket_path {
            cmd.env("OWO_CTL_SOCK", sock);
        }

        let mut child = cmd.spawn().map_err(|err| LaunchFailure {
            message: format!("failed to spawn '{}': {err}", bin_path.display()),
            stderr_tail: None,
            recovery_cmd: format!("owo doctor && owo component restart {service_id}"),
        })?;

        let pid = child.id();
        let mut stderr = child.stderr.take();
        if let Some(ref s) = stderr {
            set_fd_nonblocking(s.as_raw_fd());
        }

        // Briefly check whether the process crashed immediately on startup so we surface stderr
        // right away instead of waiting for the full 5s cold-start timeout.
        let mut proc_rec = SpawnedProcess {
            child,
            stderr: stderr.take(),
            stderr_buf: Vec::new(),
        };
        for _ in 0..8 {
            proc_rec.drain_stderr_nonblocking();
            match proc_rec.child.try_wait() {
                Ok(Some(status)) => {
                    proc_rec.drain_stderr_nonblocking();
                    if !status.success() {
                        return Err(LaunchFailure {
                            message: format!(
                                "component '{}' exited immediately with status {}",
                                service_id,
                                status.code().unwrap_or(1)
                            ),
                            stderr_tail: tail_utf8(&proc_rec.stderr_buf),
                            recovery_cmd: format!(
                                "owo doctor && owo component restart {service_id}"
                            ),
                        });
                    }
                    return Ok(LaunchOutcome {
                        pid: Some(pid),
                        method: "direct_exec".to_owned(),
                        detail: None,
                    });
                }
                Ok(None) => thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }

        if let Ok(mut map) = self.spawned.lock() {
            if let Some(mut old) = map.insert(service_id.to_owned(), proc_rec) {
                let _ = old.child.try_wait();
            }
        }

        Ok(LaunchOutcome {
            pid: Some(pid),
            method: "direct_exec".to_owned(),
            detail: None,
        })
    }

    fn start_component_with_launchctl_env(
        &self,
        service_id: &str,
        spec: &ComponentLaunchSpec,
        socket_path: Option<&Path>,
        launchctl_env: Option<&OsStr>,
    ) -> Result<LaunchOutcome, LaunchFailure> {
        let needs_bundle_dirs = spec.app_bundle_path.is_some() || spec.bundle_name.is_some();
        if needs_bundle_dirs {
            check_launchctl_env(launchctl_env)?;
        }
        let app_bundle_dirs = if needs_bundle_dirs {
            owo_ctl::manifest::default_app_bundle_dirs().map_err(|err| LaunchFailure {
                message: format!("invalid OWO_APP_BUNDLE_DIRS/HOME: {err}"),
                stderr_tail: None,
                recovery_cmd: "owo doctor".to_owned(),
            })?
        } else {
            Vec::new()
        };
        if let Some(bundle_path) =
            spec.resolved_bundle_path_with(&app_bundle_dirs)
                .map_err(|err| LaunchFailure {
                    message: format!("failed to resolve app bundle for '{service_id}': {err}"),
                    stderr_tail: None,
                    recovery_cmd: "owo doctor".to_owned(),
                })?
        {
            verify_launch_bundle(&bundle_path).map_err(|msg| LaunchFailure {
                message: msg,
                stderr_tail: None,
                recovery_cmd: format!("open -a '{}'", bundle_path.display()),
            })?;
            let owo_home = std::env::var_os("OWO_HOME");
            let open_args = build_open_bundle_args(&bundle_path, owo_home.as_deref(), socket_path);
            let out = Command::new("/usr/bin/open")
                .args(&open_args)
                .output()
                .map_err(|err| LaunchFailure {
                    message: format!(
                        "failed to launch app bundle '{}': {err}",
                        bundle_path.display()
                    ),
                    stderr_tail: None,
                    recovery_cmd: format!("open -a '{}'", bundle_path.display()),
                })?;
            if out.status.success() {
                return Ok(LaunchOutcome {
                    pid: None,
                    method: "open_app".to_owned(),
                    detail: None,
                });
            }
            return Err(LaunchFailure {
                message: format!(
                    "open -g -a '{}' failed (exit {})",
                    bundle_path.display(),
                    out.status.code().unwrap_or(1)
                ),
                stderr_tail: tail_utf8(&out.stderr),
                recovery_cmd: format!("open -a '{}'", bundle_path.display()),
            });
        } else if let Some(ref missing_bundle) = spec.app_bundle_path {
            return Err(LaunchFailure {
                message: format!(
                    "app bundle '{}' for component '{service_id}' no longer exists",
                    missing_bundle.display()
                ),
                stderr_tail: None,
                recovery_cmd: "owo doctor".to_owned(),
            });
        }

        if let Some(ref label) = spec.label {
            check_launchctl_env(launchctl_env)?;
            // SAFETY: `geteuid()` is thread-safe and infallible.
            let uid = unsafe { libc::geteuid() };
            let target = format!("gui/{uid}/{label}");
            let out = Command::new("/bin/launchctl")
                .args(launchctl_kickstart_args(&target))
                .output();
            match out {
                Ok(res) if res.status.success() => {
                    return Ok(LaunchOutcome {
                        pid: None,
                        method: "launchctl_kickstart".to_owned(),
                        detail: None,
                    });
                }
                Ok(res) => {
                    if let Ok(Some(bin_path)) = spec.resolved_executable_with(&app_bundle_dirs) {
                        if verify_launch_binary(&bin_path).is_ok() {
                            return self.spawn_direct(service_id, &bin_path, spec, socket_path);
                        }
                    }
                    return Err(LaunchFailure {
                        message: format!(
                            "launchctl kickstart -k '{target}' failed (exit {})",
                            res.status.code().unwrap_or(1)
                        ),
                        stderr_tail: tail_utf8(&res.stderr),
                        recovery_cmd: format!(
                            "owo daemon install && launchctl kickstart -k {target}"
                        ),
                    });
                }
                Err(err) => {
                    if let Ok(Some(bin_path)) = spec.resolved_executable_with(&app_bundle_dirs) {
                        if verify_launch_binary(&bin_path).is_ok() {
                            return self.spawn_direct(service_id, &bin_path, spec, socket_path);
                        }
                    }
                    return Err(LaunchFailure {
                        message: format!(
                            "failed to run /bin/launchctl kickstart -k '{target}': {err}"
                        ),
                        stderr_tail: None,
                        recovery_cmd: format!(
                            "owo daemon install && launchctl kickstart -k {target}"
                        ),
                    });
                }
            }
        }

        if let Some(bin_path) = spec
            .resolved_executable_with(&app_bundle_dirs)
            .map_err(|err| LaunchFailure {
                message: format!("failed to resolve executable for '{service_id}': {err}"),
                stderr_tail: None,
                recovery_cmd: "owo doctor".to_owned(),
            })?
        {
            return self.spawn_direct(service_id, &bin_path, spec, socket_path);
        }

        Err(LaunchFailure {
            message: format!("component '{service_id}' declares no launchable target"),
            stderr_tail: None,
            recovery_cmd: "owo doctor".to_owned(),
        })
    }

    fn stop_component_with_launchctl_env(
        &self,
        service_id: &str,
        spec: Option<&ComponentLaunchSpec>,
        running_pid: Option<i32>,
        launchctl_env: Option<&OsStr>,
    ) -> Result<String, LaunchFailure> {
        if let Ok(mut map) = self.spawned.lock() {
            if let Some(mut proc_rec) = map.remove(service_id) {
                let _ = proc_rec.child.kill();
                let _ = proc_rec.child.wait();
                return Ok("terminated spawned component process".to_owned());
            }
        }

        if let Some(label) = spec.and_then(|s| s.label.as_deref()) {
            check_launchctl_env(launchctl_env)?;
            // SAFETY: `geteuid()` is thread-safe and infallible.
            let uid = unsafe { libc::geteuid() };
            let target = format!("gui/{uid}/{label}");
            if let Ok(out) = Command::new("/bin/launchctl")
                .args(["bootout", &target])
                .output()
            {
                if out.status.success() {
                    return Ok(format!("booted out launchd service '{target}'"));
                }
            }
        }

        if let Some(pid) = running_pid {
            let self_pid = std::process::id() as i32;
            if pid > 0 && pid != self_pid {
                // SAFETY: Sending SIGTERM to a verified registered peer PID is POSIX-safe.
                let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
                if rc == 0 {
                    return Ok(format!("sent SIGTERM to pid {pid}"));
                }
            }
        }

        Ok("stop signal dispatched".to_owned())
    }
}

impl Drop for SystemComponentLauncher {
    fn drop(&mut self) {
        if let Ok(mut map) = self.spawned.lock() {
            for (_, mut proc_rec) in map.drain() {
                let _ = proc_rec.child.kill();
                let _ = proc_rec.child.wait();
            }
        }
    }
}

impl ComponentLauncher for SystemComponentLauncher {
    fn start_component(
        &self,
        service_id: &str,
        spec: &ComponentLaunchSpec,
        socket_path: Option<&Path>,
    ) -> Result<LaunchOutcome, LaunchFailure> {
        let env = std::env::var_os(OWO_LAUNCHCTL_ENV);
        self.start_component_with_launchctl_env(service_id, spec, socket_path, env.as_deref())
    }

    fn stop_component(
        &self,
        service_id: &str,
        spec: Option<&ComponentLaunchSpec>,
        running_pid: Option<i32>,
    ) -> Result<String, LaunchFailure> {
        let env = std::env::var_os(OWO_LAUNCHCTL_ENV);
        self.stop_component_with_launchctl_env(service_id, spec, running_pid, env.as_deref())
    }

    fn recent_stderr_tail(&self, service_id: &str) -> Option<String> {
        let mut map = self.spawned.lock().ok()?;
        let rec = map.get_mut(service_id)?;
        rec.stderr_tail()
    }
}

fn set_fd_nonblocking(fd: RawFd) {
    // SAFETY: `fcntl(F_GETFL/F_SETFL, O_NONBLOCK)` on an owned pipe descriptor is safe.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags >= 0 {
        let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }
}

fn tail_utf8(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let slice = if bytes.len() > MAX_STDERR_TAIL_BYTES {
        &bytes[bytes.len() - MAX_STDERR_TAIL_BYTES..]
    } else {
        bytes
    };
    let text = String::from_utf8_lossy(slice).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn verify_launch_binary(path: &Path) -> Result<(), String> {
    owo_ctl::manifest::reject_path_traversal(path, "component binary")
        .map_err(|err| format!("component binary '{}': {err}", path.display()))?;
    let file = owo_ctl::manifest::open_regular_nofollow(path)
        .map_err(|err| format!("component binary '{}': {err}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("fstat component binary '{}': {err}", path.display()))?;
    let expected_uid = owo_ctl::transport::current_euid();
    let mode = meta.mode() & 0o7777;
    let allow_root = path
        .strip_prefix(Path::new("/Applications"))
        .ok()
        .and_then(|rel| {
            let mut comps = rel.components();
            let first = match comps.next()? {
                std::path::Component::Normal(name) => Path::new("/Applications").join(name),
                _ => return None,
            };
            comps.next().is_some().then_some(first)
        })
        .is_some_and(|bundle| is_system_owo_app_bundle(&bundle));
    if !is_trusted_bundle_owner_and_mode(meta.uid(), mode, expected_uid, allow_root) {
        return Err(format!(
            "component binary '{}' has insecure uid/mode (uid={}, mode={mode:04o})",
            path.display(),
            meta.uid()
        ));
    }
    if (mode & 0o111) == 0 {
        return Err(format!(
            "component binary '{}' is not executable (mode={mode:04o})",
            path.display()
        ));
    }
    Ok(())
}

fn launchctl_kickstart_args(target: &str) -> [&str; 3] {
    ["kickstart", "-k", target]
}

fn build_open_bundle_args(
    bundle_path: &Path,
    owo_home: Option<&OsStr>,
    socket_path: Option<&Path>,
) -> Vec<OsString> {
    let mut args = Vec::with_capacity(7);
    args.push(OsString::from("-g"));
    if let Some(home) = owo_home.filter(|v| !v.is_empty()) {
        args.push(OsString::from("--env"));
        let mut kv = OsString::from("OWO_HOME=");
        kv.push(home);
        args.push(kv);
    }
    if let Some(sock) = socket_path.filter(|p| !p.as_os_str().is_empty()) {
        args.push(OsString::from("--env"));
        let mut kv = OsString::from("OWO_CTL_SOCK=");
        kv.push(sock.as_os_str());
        args.push(kv);
    }
    args.push(OsString::from("-a"));
    args.push(bundle_path.as_os_str().to_os_string());
    args
}

fn is_system_owo_app_bundle(path: &Path) -> bool {
    is_system_applications_bundle(path)
        && path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.starts_with("OwO ") && name.ends_with(".app"))
}

fn check_launch_bundle_owner_and_mode(
    path: &Path,
    uid: u32,
    mode: u32,
    expected_uid: u32,
) -> Result<(), String> {
    let allow_root_owner = is_system_owo_app_bundle(path);
    if !is_trusted_bundle_owner_and_mode(uid, mode, expected_uid, allow_root_owner) {
        return Err(format!(
            "app bundle '{}' has insecure uid/mode (uid={uid}, mode={mode:04o})",
            path.display(),
        ));
    }
    Ok(())
}

fn verify_launch_bundle(path: &Path) -> Result<(), String> {
    let meta = owo_ctl::manifest::check_not_symlink(path)
        .map_err(|err| format!("app bundle '{}': {err}", path.display()))?
        .ok_or_else(|| format!("app bundle '{}' does not exist", path.display()))?;
    if !meta.is_dir() {
        return Err(format!(
            "app bundle '{}' is not a directory",
            path.display()
        ));
    }
    let expected_uid = owo_ctl::transport::current_euid();
    let mode = meta.mode() & 0o7777;
    check_launch_bundle_owner_and_mode(path, meta.uid(), mode, expected_uid)
}

/// Configuration for initializing a [`MicrokernelHub`].
#[derive(Debug, Clone)]
pub struct HubConfig {
    pub owo_db_path: PathBuf,
    pub owo_log_db_path: PathBuf,
    pub shm_dir: Option<PathBuf>,
    pub component_dirs: Vec<PathBuf>,
    pub app_bundle_dirs: Vec<PathBuf>,
    pub install_prefix: Option<PathBuf>,
    pub server: ServerConfig,
    pub boot_reconcile_window_ms: u64,
    pub hung_eviction_ms: u64,
    pub cold_start_timeout_ms: u64,
    pub supervisor: Option<SupervisorConfig>,
}

impl HubConfig {
    /// Constructs a [`HubConfig`] rooted at a flat `root_dir` (`owo.db`, `owo-log.db`, `shm/`,
    /// `components/`), convenient for ephemeral integration test roots.
    #[must_use]
    pub fn in_dir(root_dir: &Path) -> Self {
        let mut server = ServerConfig {
            ping_interval_ms: APP_NAP_PING_INTERVAL_MS,
            ..ServerConfig::default()
        };
        server.hub_epoch = generate_hub_epoch();
        Self {
            owo_db_path: root_dir.join("owo.db"),
            owo_log_db_path: root_dir.join("owo-log.db"),
            shm_dir: Some(root_dir.join("shm")),
            component_dirs: vec![root_dir.join("components")],
            app_bundle_dirs: Vec::new(),
            install_prefix: None,
            server,
            boot_reconcile_window_ms: DEFAULT_BOOT_RECONCILE_WINDOW_MS,
            hung_eviction_ms: DEFAULT_HUNG_EVICTION_MS,
            cold_start_timeout_ms: DEFAULT_COLD_START_TIMEOUT_MS,
            supervisor: None,
        }
    }

    /// Constructs a [`HubConfig`] matching the canonical `~/.owo/global/` layout (`CHARTER.md` §4):
    /// `global/db/{owo.db,owo-log.db}`, priority-ordered multi-root component discovery
    /// (`<install_prefix>/share/owo/components/`, `global/components/`, `/Applications/OwO *.app`,
    /// `~/Applications/OwO *.app`), and `global/run/shm/`.
    #[must_use]
    pub fn in_global_root(global_dir: &Path) -> Self {
        let mut cfg = Self::in_dir(&global_dir.join("db"));
        let install_prefix = derive_install_prefix();
        let mut component_dirs = Vec::new();
        if let Some(ref prefix) = install_prefix {
            component_dirs.push(prefix.join("share").join("owo").join("components"));
        }
        component_dirs.push(global_dir.join("components"));
        cfg.install_prefix = install_prefix;
        cfg.component_dirs = component_dirs;
        cfg.app_bundle_dirs = default_app_bundle_dirs();
        cfg.shm_dir = Some(global_dir.join("run").join("shm"));
        #[cfg(not(debug_assertions))]
        {
            match owo_ctl::resolve_current_build_peer_auth() {
                Ok(resolved) => cfg.apply_signing_policy(&resolved),
                Err(_) => {
                    // Fail closed on reserved `owo-*` / `shm` if release self-inspection fails.
                    cfg.server.enforce_team_id_for_owo = true;
                    cfg.server.required_team_id = None;
                }
            }
        }
        cfg
    }

    /// Applies resolved code-signing and Team-ID enforcement settings onto `self.server`.
    pub fn apply_signing_policy(&mut self, resolved: &ResolvedPeerAuth) {
        self.server.enforce_team_id_for_owo = resolved.enforce_team_id_for_owo;
        self.server.required_team_id = resolved.peer_policy.required_team_id.clone();
    }

    /// Builder variant of [`HubConfig::apply_signing_policy`].
    #[must_use]
    pub fn with_signing_policy(mut self, resolved: &ResolvedPeerAuth) -> Self {
        self.apply_signing_policy(resolved);
        self
    }

    /// Enables component supervision with the given [`SupervisorConfig`].
    #[must_use]
    pub const fn with_supervisor(mut self, supervisor: SupervisorConfig) -> Self {
        self.supervisor = Some(supervisor);
        self
    }

    /// Returns the hardened `0700` Pillar 5 approvals directory for this hub configuration
    /// (`~/.owo/global/approvals` under `in_global_root`, or `<root_dir>/approvals` under `in_dir`).
    #[must_use]
    pub fn approvals_dir(&self) -> PathBuf {
        let parent = self
            .owo_db_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        if parent.file_name() == Some(OsStr::new("db")) {
            if let Some(global_root) = parent.parent() {
                return global_root.join(APPROVALS_DIR_NAME);
            }
        }
        parent.join(APPROVALS_DIR_NAME)
    }

    /// Builds the priority-ordered [`ComponentScanRoot`] list for this configuration.
    #[must_use]
    pub fn component_scan_roots(&self) -> Vec<ComponentScanRoot> {
        let mut roots = Vec::with_capacity(
            self.component_dirs
                .len()
                .saturating_add(self.app_bundle_dirs.len()),
        );
        for dir in &self.component_dirs {
            roots.push(ComponentScanRoot::components_dir(
                dir.clone(),
                infer_owning_root_for_component_dir(dir, self.install_prefix.as_deref()),
            ));
        }
        for app_dir in &self.app_bundle_dirs {
            roots.push(ComponentScanRoot::AppBundlesDir(app_dir.clone()));
        }
        roots
    }
}

/// Authenticated peer context supplied to [`MicrokernelHub`] request/notify dispatch.
#[derive(Debug, Clone)]
pub struct SessionContext {
    pub session_id: String,
    pub client_id: String,
    pub subscriber_id: u64,
    pub role: PeerRole,
    pub service_id: Option<String>,
    pub owner: OwnerIdentity,
    pub direct_local_socket: bool,
    pub negotiated_features: Vec<String>,
    pub peer_code_signing: Option<PeerCodeSigningIdentity>,
    pub protocol_version: Option<String>,
    pub negotiated_protocol_version: Option<String>,
    pub protocol_compat: Option<ProtocolCompat>,
}

impl SessionContext {
    /// Returns `true` if `feature` was negotiated during `hello`.
    #[must_use]
    pub fn has_feature(&self, feature: &str) -> bool {
        self.negotiated_features.iter().any(|f| f == feature)
    }

    fn as_stream_ctx<'a>(&'a self, server: &'a ServerConfig) -> StreamPeerContext<'a> {
        StreamPeerContext {
            session_id: &self.session_id,
            owner: self.owner,
            direct_local_socket: self.direct_local_socket,
            negotiated_scm_rights: self.has_feature(FEATURE_SCM_RIGHTS),
            local_host_id: server.local_host_id.as_deref(),
            enforce_team_id_for_owo: server.enforce_team_id_for_owo,
            required_team_id: server.required_team_id.as_deref(),
            peer_code_signing: self.peer_code_signing.as_ref(),
        }
    }
}

/// Zero-parse forwarded `service.call` frame ready to write directly to the target service socket.
#[derive(Debug, Clone)]
pub struct ForwardedRawCall {
    pub routing: ValidatedCall,
    pub caller_req_id: u64,
    pub target_req_id: u64,
    /// Pre-framed `u32 BE` length-prefixed wire bytes with raw `arguments` untouched.
    pub wire_frame: Vec<u8>,
}

/// Zero-copy borrowed routing header parsed from `service.call` `params: &RawValue`
/// without parsing `arguments` (`deny_unknown_fields` matches `owo_ctl::ServiceCallParams`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BorrowedServiceCallHeader<'a> {
    #[serde(borrow)]
    service_id: Cow<'a, str>,
    #[serde(borrow)]
    action: Cow<'a, str>,
    #[serde(default)]
    arguments: Option<&'a RawValue>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    call_stack: Vec<Cow<'a, str>>,
    #[serde(default)]
    deadline_unix_ms: Option<u64>,
    #[serde(default, borrow)]
    idempotency_key: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    target_host: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    approval_token: Option<Cow<'a, str>>,
}

/// Single-pass zero-copy borrowed `service.call` envelope for direct frame forwarding.
#[derive(Debug, Deserialize)]
struct BorrowedServiceCallWire<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    id: u64,
    #[serde(borrow)]
    method: Cow<'a, str>,
    #[serde(borrow)]
    params: BorrowedServiceCallHeader<'a>,
}

/// Outbound forwarded `service.call` params embedding `arguments: &'a RawValue` with zero parsing
/// and uniform kernel-verified caller metadata (`caller_pid`, `caller_role`, `caller_service_id`).
#[derive(Serialize)]
struct ForwardedCallParams<'a> {
    service_id: &'a str,
    action: &'a str,
    arguments: &'a RawValue,
    timeout_ms: u64,
    call_stack: &'a [String],
    deadline_unix_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    idempotency_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_host: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    approval_token: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller_pid: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller_role: Option<PeerRole>,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller_service_id: Option<&'a str>,
}

/// Outbound `req` envelope embedding pre-serialized `ForwardedCallParams` directly.
#[derive(Serialize)]
struct ForwardedCallEnvelope<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: u64,
    method: &'static str,
    params: ForwardedCallParams<'a>,
}

/// Snapshot returned by `service.health` / `health.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubHealthSnapshot {
    pub service: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_commit: Option<String>,
    #[serde(default)]
    pub hub_pid: u32,
    pub hub_epoch: u64,
    pub boot_reconciling: bool,
    pub boot_reconcile_remaining_ms: u64,
    pub draining: bool,
    pub config_rev: u64,
    pub registry_rev: u64,
    pub services: Vec<ServiceHealthRecord>,
    #[serde(default)]
    pub supervised: Vec<SupervisedComponentHealth>,
    /// Count of forwarded `service.call` waiters currently outstanding.
    #[serde(default)]
    pub inflight_calls: u64,
    /// Cumulative forwarded calls that expired past their deadline.
    #[serde(default)]
    pub expired_calls: u64,
    /// `LogStore` batches that failed to persist.
    #[serde(default)]
    pub log_failed_batches: u64,
    /// `LogStore` pending rows dropped because the queue was full.
    #[serde(default)]
    pub log_dropped_pending_rows: u64,
    /// `true` when the `LogStore` writer thread is dead.
    #[serde(default)]
    pub log_writer_dead: bool,
    /// Last `LogStore` writer error, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_last_write_error: Option<String>,
}

/// Summary of a lifecycle maintenance sweep (`EVFILT_PROC` exits, TTL expiries, hung evictions).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintenanceReport {
    pub exited_owners: Vec<OwnerIdentity>,
    pub evicted_services: Vec<EvictedService>,
    pub removed_state_deltas: Vec<StateDeltaParams>,
    pub released_leases: usize,
    pub released_streams: usize,
}

#[derive(Debug, Deserialize)]
struct StateLeaseParams {
    namespace: String,
    key: String,
    #[serde(default)]
    tier: u8,
    ttl_ms: u64,
}

#[derive(Debug, Deserialize)]
struct StateReleaseParams {
    namespace: String,
    key: String,
}

#[derive(Debug, Deserialize)]
struct StatePublishWireParams {
    service_id: String,
    key: String,
    #[serde(default)]
    summary_state: Option<owo_ctl::SummaryState>,
    payload: Map<String, Value>,
    #[serde(default)]
    host_id: Option<String>,
    #[serde(default)]
    ttl_ms: Option<u64>,
}

#[derive(Debug, Deserialize, Default)]
struct ConfigGetWireParams {
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    file: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ConfigTagWireParams {
    #[serde(default)]
    rev: Option<u64>,
    tag: String,
}

#[derive(Debug, Deserialize)]
struct ConfigRollbackWireParams {
    #[serde(default)]
    rev: Option<u64>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    approval_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ConfigWorkspaceSetWireParams {
    host_id: String,
    workspace_id: String,
    local_root_path: String,
}

#[derive(Debug, Deserialize, Default)]
struct ConfigWorkspaceListWireParams {
    #[serde(default)]
    host_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ConfigWorkspaceResolveWireParams {
    uri: String,
}

#[derive(Debug, Deserialize, Default)]
struct ConfigUndoWireParams {
    #[serde(default)]
    rev: Option<u64>,
    #[serde(default)]
    batch_id: Option<String>,
    #[serde(default)]
    actor_id: Option<String>,
    #[serde(default)]
    approval_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ConfigImportBatchWireParams {
    entries: Vec<ConfigSetEntry>,
    #[serde(default)]
    expected_rev: Option<u64>,
    #[serde(default)]
    batch_id: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    approval_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EventUnsubscribeWireParams {
    topics: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ServiceStartWireParams {
    service_id: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ServiceStopWireParams {
    service_id: String,
    #[serde(default)]
    self_stop: bool,
}

#[derive(Debug, Deserialize)]
struct WireErrorCodeHeader {
    code: ErrorCode,
}

/// Typed effect produced by the authoritative 5-verb + `rpc.cancel` dispatch state machine.
#[derive(Debug, Clone, PartialEq)]
pub enum DispatchEffect {
    /// Immediate successful reply.
    ReplyOk {
        /// JSON result object.
        result: Map<String, Value>,
    },
    /// Immediate error reply.
    ReplyErr {
        /// Typed control-plane error.
        error: ErrorObject,
    },
    /// Forward a `service.call` to an online target session.
    ForwardCall {
        /// Target service id.
        service_id: String,
        /// Target session id.
        target_session_id: String,
        /// Caller request id.
        caller_req_id: u64,
        /// Effective timeout in milliseconds.
        timeout_ms: u64,
    },
    /// Queue a cold-start waiter and launch the offline component.
    EnqueueColdStart {
        /// Service to launch.
        service_id: String,
        /// Caller session id.
        caller_session_id: String,
        /// Caller request id.
        caller_req_id: u64,
        /// Optional caller timeout override.
        timeout_ms: Option<u64>,
        /// Waiter kind (`service.call`, `service.start`, or `stream.open`).
        kind: String,
    },
    /// Offload blocking work to the worker pool.
    OffloadWorker {
        /// Method name.
        method: String,
    },
    /// Stop a service, optionally notifying the target and failing waiters.
    StopService {
        /// Target service id.
        service_id: String,
        /// Emit `lifecycle.quit` to the target peer.
        notify_quit: bool,
        /// Fail in-flight waiters targeting this service.
        fail_waiters: bool,
        /// Fail pending cold-start waiters for this service.
        fail_cold_starts: bool,
        /// Offload `launcher.stop_component` to the worker pool.
        worker_stop: bool,
        /// Clean self-stop skips process kill.
        clean_self_stop: bool,
        /// Whether the service was online when stop was decided.
        was_running: bool,
        /// PID captured before the registry marked the service stopped.
        running_pid: Option<i32>,
    },
    /// Broker a `stream.open` handoff to an online target.
    BrokerStreamHandoff {
        /// Target service id.
        service_id: String,
    },
    /// Cancel an in-flight caller request and optionally forward `rpc.cancel`.
    CancelPeerRequest {
        /// Target request id being cancelled.
        target_id: u64,
        /// Whether the request was active and is now cancelled.
        cancelled: bool,
        /// Whether a forwarded cancel notify must be sent to the target service.
        forward_to_target: bool,
    },
    /// Flush live `log.subscribe` / state / event deliveries.
    FlushSubscriptions,
    /// One-way notify emitted by a dispatch decision (`lifecycle.quit`, `rpc.cancel`).
    Notify {
        /// Destination session id.
        session_id: String,
        /// Notify method.
        method: String,
        /// Notify params.
        params: Map<String, Value>,
    },
    /// Request accepted; terminal reply arrives later.
    Pending,
}

#[derive(Debug, Clone)]
struct HubDispatchSession {
    ctx: SessionContext,
    inflight: InflightTracker,
}

#[derive(Debug, Clone)]
struct HubForwardedCall {
    caller_session_id: String,
    caller_req_id: u64,
    target_session_id: String,
    target_service_id: String,
    deadline_mono_ms: u64,
    skip_journal: bool,
}

#[derive(Debug, Clone)]
struct HubColdStartWaiter {
    caller_session_id: String,
    caller_req_id: u64,
    deadline_mono_ms: u64,
    kind: String,
    cancelled: bool,
    skip_journal: bool,
}

#[derive(Debug, Clone)]
struct HubColdStart {
    deadline_mono_ms: u64,
    waiters: Vec<HubColdStartWaiter>,
}

/// Notify queued by the in-process dispatch executor.
#[derive(Debug, Clone, PartialEq)]
pub struct HubPendingNotify {
    /// Destination session id.
    pub session_id: String,
    /// Notify method.
    pub method: String,
    /// Notify params.
    pub params: Map<String, Value>,
}

/// Terminal reply queued for a waiter (cancel, timeout, cold-start resume).
#[derive(Debug, Clone, PartialEq)]
pub struct HubPendingTerminal {
    /// Caller session id.
    pub session_id: String,
    /// Caller request id.
    pub req_id: u64,
    /// `Ok` result or `Err` error object.
    pub outcome: Result<Map<String, Value>, ErrorObject>,
}

/// Core 5-primitive microkernel hub owning `ServiceRegistry`, `ConfigStore`, `StateTable`,
/// `EventBus`, `LogStore`, `StreamBroker`, and `ProcExitWatcher`.
pub struct MicrokernelHub {
    config: HubConfig,
    clock: Arc<dyn Clock + Send + Sync>,
    shared_seq: Arc<AtomicU64>,
    registry: ServiceRegistry,
    config_store: Arc<Mutex<ConfigStore>>,
    config_rev: Arc<AtomicU64>,
    approval_store: Arc<Mutex<ApprovalStore>>,
    config_idempotency: Arc<Mutex<IdempotencyTable>>,
    state_table: StateTable,
    event_bus: EventBus,
    log_store: Arc<LogStore>,
    log_subscriptions: HashMap<u64, LogSubscription>,
    stream_broker: StreamBroker,
    proc_watcher: ProcExitWatcher,
    launcher: Arc<dyn ComponentLauncher>,
    supervisor: Option<Supervisor>,
    socket_path: Option<PathBuf>,
    draining: Option<HubDrainingParams>,
    enforce_live_pid_watch: bool,
    rpc_journal_count: u64,
    inflight_calls: u64,
    expired_calls: u64,
    dispatch_sessions: HashMap<String, HubDispatchSession>,
    forwarded_calls: HashMap<(String, u64), HubForwardedCall>,
    cold_starts: HashMap<String, HubColdStart>,
    pending_notifies: Vec<HubPendingNotify>,
    pending_terminals: Vec<HubPendingTerminal>,
    last_effects: Vec<DispatchEffect>,
}

impl MicrokernelHub {
    /// Opens `owo.db` and `owo-log.db` and initializes the 5-primitive microkernel using the
    /// production macOS `CLOCK_UPTIME_RAW` [`UptimeClock`].
    pub fn open(config: HubConfig) -> Result<Self, CtlError> {
        Self::open_with_clock(config, Arc::new(UptimeClock::new()))
    }

    /// Opens the microkernel with an injectable monotonic [`Clock`] (enabling deterministic
    /// testing of `1.5s` boot-reconcile, `2s` hung-daemon eviction, and `CLOCK_UPTIME_RAW` TTLs).
    pub fn open_with_clock(
        mut config: HubConfig,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<Self, CtlError> {
        let hub_epoch = config.server.hub_epoch.max(1);
        config.server.hub_epoch = hub_epoch;
        let shared_seq = Arc::new(AtomicU64::new(1));

        let config_store = ConfigStore::open(&config.owo_db_path).map_err(config_err_to_ctl)?;
        let initial_config_rev = config_store.current_rev().map_err(config_err_to_ctl)?;
        let log_store = LogStore::open_with_clock(
            LogStoreConfig::new(config.owo_log_db_path.clone()),
            Arc::clone(&clock),
        )
        .map_err(log_err_to_ctl)?;
        // Start the boot-reconcile window after the log store's one-time keystroke purge (#314).
        let boot_started_ms = clock.now_ms();

        let mut registry = ServiceRegistry::with_windows(
            boot_started_ms,
            config.boot_reconcile_window_ms,
            config.hung_eviction_ms,
        );
        registry.set_enforce_signed_trust(config.server.enforce_team_id_for_owo);
        // Run an initial best-effort multi-root component manifest scan at startup so cold-start
        // and `service.component.list` work immediately without requiring an explicit rescan RPC.
        // Errors on tampered roots remain observable fail-closed via `service.component.rescan`.
        let initial_roots = config.component_scan_roots();
        let _ = registry.rescan_component_roots(&initial_roots);

        let state_table = StateTable::new(hub_epoch, Arc::clone(&shared_seq));
        let event_bus = EventBus::new(
            hub_epoch,
            Arc::clone(&shared_seq),
            config.server.local_host_id.clone(),
        );
        if let Some(ref shm_dir) = config.shm_dir {
            if matches!(
                std::fs::symlink_metadata(shm_dir),
                Err(ref err) if err.kind() == io::ErrorKind::NotFound
            ) {
                std::fs::create_dir_all(shm_dir).map_err(|e| CtlError::io("create shm_dir", e))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(shm_dir, std::fs::Permissions::from_mode(0o700))
                        .map_err(|e| CtlError::io("chmod 0700 shm_dir", e))?;
                }
            }
        }
        let approvals_dir = config.approvals_dir();
        let stream_broker = StreamBroker::new();
        let proc_watcher = ProcExitWatcher::new()?;
        let supervisor = config.supervisor.map(Supervisor::new);

        Ok(Self {
            config,
            clock,
            shared_seq,
            registry,
            config_store: Arc::new(Mutex::new(config_store)),
            config_rev: Arc::new(AtomicU64::new(initial_config_rev)),
            approval_store: Arc::new(Mutex::new(ApprovalStore::new(approvals_dir))),
            config_idempotency: Arc::new(Mutex::new(IdempotencyTable::default())),
            state_table,
            event_bus,
            log_store: Arc::new(log_store),
            log_subscriptions: HashMap::new(),
            stream_broker,
            proc_watcher,
            launcher: Arc::new(SystemComponentLauncher::new()),
            supervisor,
            socket_path: None,
            draining: None,
            enforce_live_pid_watch: false,
            rpc_journal_count: 0,
            inflight_calls: 0,
            expired_calls: 0,
            dispatch_sessions: HashMap::new(),
            forwarded_calls: HashMap::new(),
            cold_starts: HashMap::new(),
            pending_notifies: Vec::new(),
            pending_terminals: Vec::new(),
            last_effects: Vec::new(),
        })
    }

    /// Replaces the [`ComponentLauncher`] used for on-demand cold-start, `service.start`, and
    /// `service.stop` (builder pattern for deterministic tests).
    #[must_use]
    pub fn with_launcher(mut self, launcher: Arc<dyn ComponentLauncher>) -> Self {
        self.launcher = launcher;
        self
    }

    /// Replaces the [`ComponentLauncher`] in place.
    pub fn set_launcher(&mut self, launcher: Arc<dyn ComponentLauncher>) {
        self.launcher = launcher;
    }

    /// Returns a cloned handle to the configured [`ComponentLauncher`].
    #[must_use]
    pub fn launcher(&self) -> Arc<dyn ComponentLauncher> {
        Arc::clone(&self.launcher)
    }

    /// Returns the configured transparent cold-start timeout in milliseconds (`<= 5s`).
    #[must_use]
    pub const fn cold_start_timeout_ms(&self) -> u64 {
        self.config.cold_start_timeout_ms
    }

    /// Returns the priority-ordered component scan roots for this hub.
    #[must_use]
    pub fn component_scan_roots(&self) -> Vec<ComponentScanRoot> {
        self.config.component_scan_roots()
    }

    /// Returns the hub's [`ServerConfig`].
    #[must_use]
    pub const fn server_config(&self) -> &ServerConfig {
        &self.config.server
    }

    /// Returns the hub's authoritative `hub_epoch` (`>= 1`).
    #[must_use]
    pub const fn hub_epoch(&self) -> u64 {
        self.config.server.hub_epoch
    }

    /// Returns the hub's shared monotonic sequence counter.
    #[must_use]
    pub fn shared_seq(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.shared_seq)
    }

    /// Returns current monotonic uptime milliseconds (`CLOCK_UPTIME_RAW` in production).
    #[must_use]
    pub fn now_mono_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    /// Returns whether the hub is still inside its `1.5s` boot-reconcile window.
    #[must_use]
    pub fn is_in_boot_reconcile(&self) -> bool {
        self.registry.is_in_boot_reconcile(self.clock.now_ms())
    }

    /// Immutable access to [`ServiceRegistry`].
    #[must_use]
    pub const fn registry(&self) -> &ServiceRegistry {
        &self.registry
    }

    /// Mutable access to [`ServiceRegistry`].
    pub fn registry_mut(&mut self) -> &mut ServiceRegistry {
        &mut self.registry
    }

    /// Immutable access to [`StateTable`].
    #[must_use]
    pub const fn state_table(&self) -> &StateTable {
        &self.state_table
    }

    /// Immutable access to [`EventBus`].
    #[must_use]
    pub const fn event_bus(&self) -> &EventBus {
        &self.event_bus
    }

    /// Immutable access to [`StreamBroker`].
    #[must_use]
    pub const fn stream_broker(&self) -> &StreamBroker {
        &self.stream_broker
    }

    /// Returns the underlying `EVFILT_PROC` kqueue descriptor on macOS so the reactor can watch
    /// process exits without periodic polling.
    #[must_use]
    pub fn proc_watcher_fd(&self) -> Option<RawFd> {
        #[cfg(target_os = "macos")]
        {
            Some(self.proc_watcher.as_raw_fd())
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    /// Returns the earliest monotonic maintenance deadline (`CLOCK_UPTIME_RAW` state/lease TTL
    /// expiry, `2s` hung-daemon eviction probe, or supervisor timer), or `None` when idle.
    #[must_use]
    pub fn next_maintenance_deadline_ms(&self) -> Option<u64> {
        let state_dl = self.state_table.next_expiry_mono_ms();
        let hung_dl = self.registry.next_hung_eviction_deadline_ms();
        let sup_dl = if self.is_draining() {
            None
        } else {
            self.supervisor
                .as_ref()
                .and_then(Supervisor::next_deadline_ms)
        };
        [state_dl, hung_dl, sup_dl].into_iter().flatten().min()
    }

    fn arm_supervisor_on_boot(&mut self) {
        self.sync_supervisor_components();
    }

    fn sync_supervisor_components(&mut self) {
        let now_mono = self.clock.now_ms();
        let components = self.registry.supervisable_components();
        let registry = &self.registry;
        if let Some(ref mut sup) = self.supervisor {
            sup.sync_components(
                components,
                |id| registry.get(id).is_some_and(|svc| svc.online),
                now_mono,
            );
        }
    }

    fn mark_supervisor_stopped(&mut self, service_id: &str) {
        if let Some(ref mut sup) = self.supervisor {
            sup.on_stop(service_id);
        }
    }

    fn mark_supervisor_started(&mut self, service_id: &str, now_mono_ms: u64) {
        if let Some(ref mut sup) = self.supervisor {
            sup.on_start(service_id, now_mono_ms);
        }
    }

    fn supervisor_boot_grace_ms(&self) -> u64 {
        self.supervisor
            .as_ref()
            .map_or(self.config.cold_start_timeout_ms, |s| {
                s.config().boot_grace_ms
            })
    }

    fn notify_supervisor_evictions(&mut self, evicted: &[EvictedService], now_mono_ms: u64) {
        if self.draining.is_some() {
            return;
        }
        let mut degraded_alerts = Vec::new();
        if let Some(ref mut sup) = self.supervisor {
            for ev in evicted {
                if ev.reason == EvictionReason::ExplicitUnregister {
                    continue;
                }
                if let Some(SupervisorAction::Degraded {
                    service_id,
                    recent_launches,
                }) = sup.on_crash(&ev.service_id, now_mono_ms)
                {
                    degraded_alerts.push((service_id, recent_launches));
                }
            }
        }
        for (service_id, recent_launches) in degraded_alerts {
            self.emit_supervisor_degraded_log(&service_id, recent_launches, now_mono_ms);
        }
    }

    fn poll_supervisor_due(&mut self) -> Vec<String> {
        if self.is_draining() {
            return Vec::new();
        }
        let now_mono = self.clock.now_ms();
        let actions = {
            let registry = &self.registry;
            let Some(ref mut sup) = self.supervisor else {
                return Vec::new();
            };
            sup.poll_due(now_mono, |id| {
                registry.get(id).is_some_and(|svc| svc.online)
            })
        };
        let mut launches = Vec::new();
        for action in actions {
            match action {
                SupervisorAction::Launch { service_id, .. } => launches.push(service_id),
                SupervisorAction::Degraded {
                    service_id,
                    recent_launches,
                } => self.emit_supervisor_degraded_log(&service_id, recent_launches, now_mono),
            }
        }
        launches
    }

    fn emit_supervisor_degraded_log(
        &self,
        service_id: &str,
        recent_launches: usize,
        now_mono_ms: u64,
    ) {
        let mut payload = Map::new();
        payload.insert("service_id".into(), Value::String(service_id.to_owned()));
        payload.insert(
            "recent_launches".into(),
            Value::from(recent_launches as u64),
        );
        let _ = self.log_store.emit(LogEmitInput {
            ts_ms: None,
            ts_mono_ns: Some(now_mono_ms.saturating_mul(1_000_000)),
            level: LogLevel::Warn,
            service: "owod".to_owned(),
            session_id: None,
            op_id: None,
            kind: LogKind::Event,
            message: "component.degraded".to_owned(),
            payload: Value::Object(payload),
        });
    }

    fn config_store_handles(&self) -> ConfigHandles {
        ConfigHandles {
            store: Arc::clone(&self.config_store),
            config_rev: Arc::clone(&self.config_rev),
            approval_store: Arc::clone(&self.approval_store),
            idempotency: Arc::clone(&self.config_idempotency),
            clock: Arc::clone(&self.clock),
        }
    }

    /// Shared [`LogStore`] handle for isolated health and writer-fault tests.
    #[must_use]
    pub fn log_store_handle(&self) -> Arc<LogStore> {
        Arc::clone(&self.log_store)
    }

    fn socket_path_clone(&self) -> Option<PathBuf> {
        self.socket_path.clone()
    }

    const fn is_draining(&self) -> bool {
        self.draining.is_some()
    }

    /// Shared config-triggered autostart decision used by sync and live dispatch.
    fn autostart_targets_after_config(&self, outcome: &ConfigWriteOutcome) -> Vec<String> {
        if outcome.dry_run || outcome.no_op {
            return Vec::new();
        }
        crate::kernel_policy::autostart_targets_for_config_change(
            &self.registry,
            &outcome.changed_keys,
            |key| match self.config_store.lock() {
                Ok(guard) => match guard.get(key) {
                    Ok(Some(entry)) => entry.value.as_bool() == Some(true),
                    Ok(None) | Err(_) => false,
                },
                Err(_) => false,
            },
        )
    }

    /// Starts every component whose autostart config key flipped to boolean `true`.
    fn autostart_from_config_change(&mut self, outcome: &ConfigWriteOutcome) {
        let targets = self.autostart_targets_after_config(outcome);
        let now_mono = self.clock.now_ms();
        for service_id in targets {
            if self.registry.get(&service_id).is_some_and(|svc| svc.online) {
                continue;
            }
            let Ok(spec) = resolve_launchable_spec(&self.registry, &service_id) else {
                continue;
            };
            self.mark_supervisor_started(&service_id, now_mono);
            let _ = self
                .launcher
                .start_component(&service_id, &spec, self.socket_path.as_deref());
        }
    }

    /// Returns `true` when at least one live `log.subscribe` subscriber is registered.
    #[must_use]
    pub fn has_log_subscribers(&self) -> bool {
        !self.log_subscriptions.is_empty()
    }

    /// Registers an `EVFILT_PROC` `NOTE_EXIT` watch for `owner`. If the process already exited
    /// (`ESRCH`), immediately cleans up all resources owned by `owner`.
    pub fn watch_process(&mut self, owner: OwnerIdentity) -> Result<bool, CtlError> {
        let alive = self.proc_watcher.watch(owner)?;
        if !alive {
            let _ = self.cleanup_owner(owner);
        }
        Ok(alive)
    }

    /// Polls `EVFILT_PROC` for exited processes, sweeps expired `CLOCK_UPTIME_RAW` TTLs, and
    /// enforces `2s` on-demand hung-daemon eviction.
    pub fn run_maintenance(
        &mut self,
        proc_poll_timeout: Duration,
    ) -> Result<MaintenanceReport, CtlError> {
        let now_mono_ms = self.clock.now_ms();
        let now_unix = now_unix_ms();
        let mut report = MaintenanceReport::default();

        // 1. Kernel `EVFILT_PROC` `NOTE_EXIT` cleanup (matched on exact `(pid, pidversion)`).
        let exited = self.proc_watcher.poll_exited(proc_poll_timeout)?;
        for owner in exited {
            report.exited_owners.push(owner);
            let sub = self.cleanup_owner(owner);
            report.evicted_services.extend(sub.evicted_services);
            report.removed_state_deltas.extend(sub.removed_state_deltas);
            report.released_leases = report.released_leases.saturating_add(sub.released_leases);
            report.released_streams = report.released_streams.saturating_add(sub.released_streams);
        }

        // 2. `CLOCK_UPTIME_RAW` TTL sweep for state entries and leases.
        let expired = self.state_table.sweep_expired(now_mono_ms, now_unix);
        report
            .removed_state_deltas
            .extend(expired.removed_state_deltas);
        report.released_leases = report
            .released_leases
            .saturating_add(expired.released_leases);

        // 3. `2s` on-demand hung-daemon eviction.
        let hung = self.registry.evict_hung_services(now_mono_ms);
        self.notify_supervisor_evictions(&hung, now_mono_ms);
        for ev in hung {
            let cleanup = self.state_table.cleanup_owner(ev.owner, now_unix);
            let streams = self.stream_broker.cleanup_owner(ev.owner);
            report
                .removed_state_deltas
                .extend(cleanup.removed_state_deltas);
            report.released_leases = report
                .released_leases
                .saturating_add(cleanup.released_leases);
            report.released_streams = report.released_streams.saturating_add(streams);
            report.evicted_services.push(ev);
        }

        Ok(report)
    }

    /// Immediately cleans up every service, state entry, lease, and stream slot stamped with
    /// exact `(owner.pid, owner.pidversion)`.
    pub fn cleanup_owner(&mut self, owner: OwnerIdentity) -> MaintenanceReport {
        let now_mono_ms = self.clock.now_ms();
        let now_unix = now_unix_ms();
        let evicted_services = self.registry.handle_owner_exit(owner, now_mono_ms);
        self.notify_supervisor_evictions(&evicted_services, now_mono_ms);
        let CleanupSummary {
            removed_state_deltas,
            released_leases,
        } = self.state_table.cleanup_owner(owner, now_unix);
        let released_streams = self.stream_broker.cleanup_owner(owner);
        self.proc_watcher.unwatch(owner);
        MaintenanceReport {
            exited_owners: vec![owner],
            evicted_services,
            removed_state_deltas,
            released_leases,
            released_streams,
        }
    }

    /// Cleans up subscriptions, services, state entries, leases, and stream slots scoped strictly
    /// to `ctx.session_id` without disturbing sibling sessions owned by the same process.
    pub fn cleanup_session(&mut self, ctx: &SessionContext) -> MaintenanceReport {
        let now_mono_ms = self.clock.now_ms();
        let now_unix = now_unix_ms();
        self.state_table.unwatch(ctx.subscriber_id);
        self.event_bus.remove_subscriber(ctx.subscriber_id);
        self.log_subscriptions.remove(&ctx.subscriber_id);
        let evicted_services = self.registry.unregister_session(
            &ctx.session_id,
            now_mono_ms,
            EvictionReason::PeerDisconnected,
        );
        self.notify_supervisor_evictions(&evicted_services, now_mono_ms);
        let CleanupSummary {
            removed_state_deltas,
            released_leases,
        } = self.state_table.cleanup_session(&ctx.session_id, now_unix);
        let released_streams = self.stream_broker.cleanup_session(&ctx.session_id);
        let still_has_live_service = self
            .registry
            .health_snapshot()
            .iter()
            .any(|s| s.online && s.owner == ctx.owner);
        if !still_has_live_service {
            self.proc_watcher.unwatch(ctx.owner);
        }
        MaintenanceReport {
            exited_owners: Vec::new(),
            evicted_services,
            removed_state_deltas,
            released_leases,
            released_streams,
        }
    }

    /// Transitions the hub into graceful drain (`hub.draining`) for `launchd` bound-FD handoff
    /// or self-bound restart, stamping authoritative `hub_epoch` and monotonic `seq`.
    pub fn initiate_drain(
        &mut self,
        target_version: String,
        reason: HubDrainingReason,
        deadline_ms: u64,
        reconnect_after_ms: u64,
        handoff_mode: HubHandoffMode,
    ) -> Result<HubDrainingParams, CtlError> {
        let seq = next_monotonic_seq(&self.shared_seq);
        let params = HubDrainingParams {
            target_version,
            reason,
            deadline_ms,
            reconnect_after_ms,
            handoff_mode,
            hub_epoch: Some(self.hub_epoch()),
            seq: Some(seq),
        };
        params.validate()?;
        self.draining = Some(params.clone());
        Ok(params)
    }

    /// Returns a [`HelloSnapshot`] summarizing current config rev for `hello` replies.
    #[must_use]
    pub fn hello_snapshot(&self) -> HelloSnapshot {
        let config_rev = self.config_rev.load(Ordering::Acquire);
        HelloSnapshot {
            theme_preset: None,
            config_rev,
        }
    }

    /// Builds a [`HubHealthSnapshot`] reflecting `boot_reconciling`, `draining`, `hub_epoch`,
    /// and cached service health states.
    pub fn health_snapshot(&self) -> Result<HubHealthSnapshot, CtlError> {
        let now_mono_ms = self.clock.now_ms();
        let config_rev = self.config_rev.load(Ordering::Acquire);
        let supervised = self
            .supervisor
            .as_ref()
            .map(|sup| {
                sup.snapshot(now_mono_ms, |id| {
                    self.registry.get(id).is_some_and(|svc| svc.online)
                })
            })
            .unwrap_or_default();
        let log_stats = match self.log_store.stats() {
            Ok(stats) => stats,
            Err(err) => LogStoreStats {
                writer_dead: true,
                last_write_error: Some(err.to_string()),
                failed_batches: 1,
                ..LogStoreStats::default()
            },
        };
        Ok(HubHealthSnapshot {
            service: "owod".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            build_commit: owo_ctl::compiled_build_commit().map(str::to_owned),
            hub_pid: std::process::id(),
            hub_epoch: self.hub_epoch(),
            boot_reconciling: self.registry.is_in_boot_reconcile(now_mono_ms),
            boot_reconcile_remaining_ms: self.registry.boot_reconcile_remaining_ms(now_mono_ms),
            draining: self.draining.is_some(),
            config_rev,
            registry_rev: self.registry.registry_rev(),
            services: self.registry.health_snapshot(),
            supervised,
            inflight_calls: self.inflight_calls,
            expired_calls: self.expired_calls,
            log_failed_batches: log_stats.failed_batches,
            log_dropped_pending_rows: log_stats.dropped_pending_rows,
            log_writer_dead: log_stats.writer_dead,
            log_last_write_error: log_stats.last_write_error,
        })
    }

    /// Zero-parse `&RawValue` forwarding hot path for `service.call` (`< 50us` p50 / `< 150us` p99).
    ///
    /// Performs a single-pass borrowed JSON parse (`BorrowedServiceCallWire`) leaving `arguments`
    /// as an untouched `&RawValue`, enforces `hub.draining`, `call_stack` cycles (`CycleDetected`),
    /// deadlines, and circuit breakers, and emits a pre-framed `u32 BE` wire packet.
    pub fn prepare_zero_parse_service_call(
        &mut self,
        ctx: &SessionContext,
        raw_json_payload: &[u8],
        target_req_id: u64,
        max_frame_bytes: usize,
    ) -> Result<ForwardedRawCall, CtlError> {
        if raw_json_payload.is_empty() {
            return Err(CtlError::InvalidFrame(
                "zero-length payload is forbidden".into(),
            ));
        }
        if matches!(raw_json_payload.last(), Some(b'\n' | b'\r')) {
            return Err(CtlError::InvalidFrame(
                "trailing CR/LF is forbidden on wire frames".into(),
            ));
        }
        let text = std::str::from_utf8(raw_json_payload)
            .map_err(|err| CtlError::InvalidUtf8(format!("invalid UTF-8 payload: {err}")))?;
        owo_ctl::check_json_depth(raw_json_payload, owo_ctl::MAX_JSON_DEPTH)?;

        let wire: BorrowedServiceCallWire<'_> = serde_json::from_str(text).map_err(|err| {
            CtlError::InvalidParams(format!("invalid service.call envelope/params: {err}"))
        })?;
        if wire.kind.as_ref() != "req" {
            return Err(CtlError::InvalidFrame(
                "zero-parse service.call forwarder expects a Req envelope".into(),
            ));
        }
        if wire.id == 0 {
            return Err(CtlError::InvalidParams("req.id must be >= 1".into()));
        }
        if wire.method.as_ref() != "service.call" {
            return Err(CtlError::InvalidParams(format!(
                "expected method 'service.call', got '{}'",
                wire.method
            )));
        }

        self.prepare_zero_parse_header(
            ctx,
            wire.id,
            wire.params,
            raw_json_payload.len(),
            max_frame_bytes,
            |_| Ok(target_req_id),
        )
    }

    /// Single-pass live-socket variant taking `params: &RawValue` already borrowed from
    /// `BorrowedRawEnvelope::Req` so live `service.call` frames never re-scan the outer envelope.
    fn prepare_zero_parse_service_call_from_params<F>(
        &mut self,
        ctx: &SessionContext,
        caller_req_id: u64,
        params_raw: &RawValue,
        max_frame_bytes: usize,
        alloc_target_req_id: F,
    ) -> Result<ForwardedRawCall, CtlError>
    where
        F: FnOnce(&ValidatedCall) -> Result<u64, CtlError>,
    {
        let header: BorrowedServiceCallHeader<'_> = serde_json::from_str(params_raw.get())
            .map_err(|err| {
                CtlError::InvalidParams(format!("invalid service.call params: {err}"))
            })?;
        self.prepare_zero_parse_header(
            ctx,
            caller_req_id,
            header,
            params_raw.get().len().saturating_add(64),
            max_frame_bytes,
            alloc_target_req_id,
        )
    }

    fn prepare_zero_parse_header<F>(
        &mut self,
        ctx: &SessionContext,
        caller_req_id: u64,
        header: BorrowedServiceCallHeader<'_>,
        estimated_len: usize,
        max_frame_bytes: usize,
        alloc_target_req_id: F,
    ) -> Result<ForwardedRawCall, CtlError>
    where
        F: FnOnce(&ValidatedCall) -> Result<u64, CtlError>,
    {
        if self.draining.is_some() {
            return Err(crate::kernel_policy::draining_error());
        }

        // Validate `arguments` shape BEFORE advancing any `HalfOpen` circuit breaker probe.
        let owned_default;
        let raw_args: &RawValue = match header.arguments {
            Some(args) => {
                let trimmed = args.get().trim();
                if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
                    return Err(CtlError::InvalidParams(
                        "service.call arguments must be a JSON object".into(),
                    ));
                }
                args
            }
            None => {
                owned_default = RawValue::from_string("{}".to_owned()).map_err(|err| {
                    CtlError::InvalidFrame(format!("failed to create default raw arguments: {err}"))
                })?;
                owned_default.as_ref()
            }
        };

        let call_stack_owned: Vec<String> = header
            .call_stack
            .iter()
            .map(|s| s.as_ref().to_owned())
            .collect();
        let now_unix = now_unix_ms();
        let routing = self.registry.validate_and_route_raw_call(
            ctx.service_id.as_deref(),
            header.service_id.as_ref(),
            header.action.as_ref(),
            &call_stack_owned,
            header.timeout_ms,
            header.deadline_unix_ms,
            header.idempotency_key.as_deref(),
            header.target_host.as_deref(),
            header.approval_token.as_deref(),
            now_unix,
            self.clock.now_ms(),
        )?;

        // Enforce single-use Pillar 5 approval binding ONLY on approval-gated actions (passing
        // through downstream policy tokens when `requires_approval == false`, preserving both
        // zero-parse `&RawValue` hot path and external policy engines like `owo-harness-mcp`).
        // Split verify vs consume so FrameTooLarge/serialization errors never burn a valid token.
        let pending_approval = if routing.requires_approval {
            let digest = match canonical_raw_args_digest(raw_args.get()) {
                Ok(d) => d,
                Err(err) => {
                    self.registry.release_half_open_probe(&routing.service_id);
                    return Err(err);
                }
            };
            let check_res = {
                let mut store = match self.approval_store.lock() {
                    Ok(guard) => guard,
                    Err(_) => {
                        self.registry.release_half_open_probe(&routing.service_id);
                        return Err(CtlError::LockPoisoned);
                    }
                };
                store.verify_or_challenge(&ApprovalCheckRequest {
                    caller_role: ctx.role,
                    caller_service_id: ctx.service_id.as_deref(),
                    caller_pid: ctx.owner.pid,
                    target_service: &routing.service_id,
                    action_or_keys: &routing.action,
                    canonical_args_digest: &digest,
                    approval_token: header.approval_token.as_deref(),
                    required: true,
                    now_unix_ms: now_unix,
                })
            };
            match check_res {
                Ok(verified) => verified,
                Err(err) => {
                    self.registry.release_half_open_probe(&routing.service_id);
                    return Err(err);
                }
            }
        } else {
            None
        };

        let target_req_id = match alloc_target_req_id(&routing) {
            Ok(id) => id,
            Err(err) => {
                self.registry.release_half_open_probe(&routing.service_id);
                return Err(err);
            }
        };

        let (stamped_pid, stamped_role, stamped_svc) = if routing.caller_identity_enabled {
            (
                Some(ctx.owner.pid),
                Some(ctx.role),
                ctx.service_id.as_deref(),
            )
        } else {
            let legacy_forward_pid = crate::kernel_policy::resolve_call_policy(
                &self.registry,
                &routing.service_id,
                &routing.action,
            )
            .forward_caller_pid;
            (
                legacy_forward_pid.then_some(ctx.owner.pid),
                None,
                None,
            )
        };

        let forwarded = ForwardedCallEnvelope {
            kind: "req",
            id: target_req_id,
            method: "service.call",
            params: ForwardedCallParams {
                service_id: &routing.service_id,
                action: &routing.action,
                arguments: raw_args,
                timeout_ms: routing.effective_timeout_ms,
                call_stack: &routing.next_call_stack,
                deadline_unix_ms: routing.deadline_unix_ms,
                idempotency_key: header.idempotency_key.as_deref(),
                target_host: header.target_host.as_deref(),
                approval_token: header.approval_token.as_deref(),
                caller_pid: stamped_pid,
                caller_role: stamped_role,
                caller_service_id: stamped_svc,
            },
        };
        let mut wire_frame = Vec::with_capacity(estimated_len.saturating_add(96));
        wire_frame.extend_from_slice(&[0u8; 4]);
        if let Err(err) = serde_json::to_writer(&mut wire_frame, &forwarded) {
            self.registry.release_half_open_probe(&routing.service_id);
            return Err(CtlError::InvalidFrame(format!(
                "failed to serialize forwarded service.call: {err}"
            )));
        }
        let payload_len = wire_frame.len().saturating_sub(4);
        let cap = max_frame_bytes.min(MAX_FRAME_BYTES);
        if payload_len > cap {
            self.registry.release_half_open_probe(&routing.service_id);
            return Err(CtlError::FrameTooLarge {
                len: payload_len,
                max: cap,
            });
        }
        let len_u32 = match u32::try_from(payload_len) {
            Ok(v) => v,
            Err(_) => {
                self.registry.release_half_open_probe(&routing.service_id);
                return Err(CtlError::FrameTooLarge {
                    len: payload_len,
                    max: cap,
                });
            }
        };
        wire_frame[..4].copy_from_slice(&len_u32.to_be_bytes());

        if let Some(verified) = pending_approval {
            let consume_res = {
                let mut store = match self.approval_store.lock() {
                    Ok(guard) => guard,
                    Err(_) => {
                        self.registry.release_half_open_probe(&routing.service_id);
                        return Err(CtlError::LockPoisoned);
                    }
                };
                store.consume(verified)
            };
            if let Err(err) = consume_res {
                self.registry.release_half_open_probe(&routing.service_id);
                return Err(err);
            }
        }

        Ok(ForwardedRawCall {
            routing,
            caller_req_id,
            target_req_id,
            wire_frame,
        })
    }

    /// Zero-parse `&RawValue` response correlation rewriter: swaps ONLY the outer `id` back to
    /// `caller_req_id` without deserializing `result` (or `error` body beyond extracting `code`).
    pub fn rewrite_zero_parse_response(
        raw_response_payload: &[u8],
        caller_req_id: u64,
        max_frame_bytes: usize,
    ) -> Result<(Vec<u8>, Option<ErrorCode>), CtlError> {
        let env = decode_borrowed_raw_payload(raw_response_payload)?;
        let (rewritten, err_code) = match env {
            BorrowedRawEnvelope::ResOk { result, .. } => (
                BorrowedRawEnvelope::ResOk {
                    id: caller_req_id,
                    result,
                },
                None,
            ),
            BorrowedRawEnvelope::ResErr { error, .. } => {
                let code = serde_json::from_str::<WireErrorCodeHeader>(error.get())
                    .map(|h| h.code)
                    .unwrap_or(ErrorCode::InternalError);
                (
                    BorrowedRawEnvelope::ResErr {
                        id: caller_req_id,
                        error,
                    },
                    Some(code),
                )
            }
            _ => {
                return Err(CtlError::InvalidFrame(
                    "zero-parse response rewriter expects ResOk or ResErr".into(),
                ));
            }
        };
        let frame = encode_borrowed_raw_frame(&rewritten, max_frame_bytes)?;
        Ok((frame, err_code))
    }

    /// Registers an in-process or live session so dispatch can track inflight IDs and cancels.
    pub fn attach_dispatch_session(&mut self, ctx: SessionContext) {
        self.dispatch_sessions.insert(
            ctx.session_id.clone(),
            HubDispatchSession {
                ctx,
                inflight: InflightTracker::new(),
            },
        );
    }

    /// Tracks an incoming request ID on the session's hub-owned [`InflightTracker`].
    pub fn track_dispatch_request(
        &mut self,
        session_id: &str,
        req_id: u64,
    ) -> Result<(), CtlError> {
        let session = self.dispatch_sessions.get_mut(session_id).ok_or_else(|| {
            CtlError::stream(ErrorCode::Unavailable, "dispatch session is not attached")
        })?;
        session.inflight.track_incoming(req_id)
    }

    /// Returns the effects produced by the most recent [`Self::dispatch_effects`] call.
    #[must_use]
    pub fn last_dispatch_effects(&self) -> &[DispatchEffect] {
        &self.last_effects
    }

    /// Drains notifies queued by in-process dispatch (`lifecycle.quit`, forwarded `rpc.cancel`).
    pub fn take_pending_notifies(&mut self) -> Vec<HubPendingNotify> {
        std::mem::take(&mut self.pending_notifies)
    }

    /// Drains terminal waiter replies queued by cancel, timeout, stop, or cold-start resume.
    pub fn take_pending_terminals(&mut self) -> Vec<HubPendingTerminal> {
        std::mem::take(&mut self.pending_terminals)
    }

    /// Authoritative 5-verb + `rpc.cancel` decision entry. Records [`DispatchEffect`]s and
    /// mutates hub-owned inflight, forwarded-call, and cold-start tables.
    pub fn dispatch_effects(
        &mut self,
        ctx: &mut SessionContext,
        method: &str,
        params: Map<String, Value>,
        req_id: u64,
    ) -> Result<Vec<DispatchEffect>, CtlError> {
        self.ensure_dispatch_session(ctx);
        if let Some(session) = self.dispatch_sessions.get_mut(&ctx.session_id) {
            session.ctx = ctx.clone();
        }
        if self.draining.is_some() && !matches!(method, "service.health" | "health.get") {
            return Err(crate::kernel_policy::draining_error());
        }
        let effects = match method {
            "service.start" => self.plan_service_start(ctx, params, req_id)?,
            "service.stop" => self.plan_service_stop(ctx, params, req_id)?,
            "service.call" => self.plan_service_call(ctx, params, req_id)?,
            "stream.open" => self.plan_stream_open(ctx, params, req_id)?,
            "rpc.cancel" => self.plan_rpc_cancel(ctx, params, req_id)?,
            other => {
                let result = self.dispatch_request_inner(ctx, other, params)?;
                vec![DispatchEffect::ReplyOk { result }]
            }
        };
        self.last_effects = effects.clone();
        Ok(effects)
    }

    fn ensure_dispatch_session(&mut self, ctx: &SessionContext) {
        self.dispatch_sessions
            .entry(ctx.session_id.clone())
            .or_insert_with(|| HubDispatchSession {
                ctx: ctx.clone(),
                inflight: InflightTracker::new(),
            });
    }

    fn plan_service_start(
        &mut self,
        ctx: &SessionContext,
        params: Map<String, Value>,
        req_id: u64,
    ) -> Result<Vec<DispatchEffect>, CtlError> {
        let parsed: ServiceStartWireParams = parse_params(params, "service.start")?;
        if !is_valid_service_id(&parsed.service_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{}'",
                parsed.service_id
            )));
        }
        if let Some(svc) = self.registry.get(&parsed.service_id) {
            if svc.online {
                let mut out = Map::new();
                out.insert("started".into(), Value::Bool(true));
                out.insert("already_running".into(), Value::Bool(true));
                out.insert("service_id".into(), Value::String(parsed.service_id));
                if let Ok(pid) = u32::try_from(svc.owner.pid) {
                    out.insert("pid".into(), Value::from(pid));
                }
                return Ok(vec![DispatchEffect::ReplyOk { result: out }]);
            }
        }
        let now_mono = self.clock.now_ms();
        if self.registry.is_in_boot_reconcile(now_mono) {
            let remaining = self.registry.boot_reconcile_remaining_ms(now_mono).max(50);
            return Err(unavailable_service_error(
                &parsed.service_id,
                "boot_reconciling",
                Some(remaining),
                true,
            ));
        }
        let _spec = resolve_launchable_spec(&self.registry, &parsed.service_id)?;
        self.mark_supervisor_started(&parsed.service_id, now_mono);
        let timeout_ms = parsed.timeout_ms;
        self.enqueue_hub_cold_start(
            &parsed.service_id,
            &ctx.session_id,
            req_id,
            timeout_ms,
            "service.start",
            false,
        );
        Ok(vec![
            DispatchEffect::EnqueueColdStart {
                service_id: parsed.service_id,
                caller_session_id: ctx.session_id.clone(),
                caller_req_id: req_id,
                timeout_ms,
                kind: "service.start".to_owned(),
            },
            DispatchEffect::OffloadWorker {
                method: "service.start".to_owned(),
            },
            DispatchEffect::Pending,
        ])
    }

    fn plan_service_stop(
        &mut self,
        ctx: &SessionContext,
        params: Map<String, Value>,
        _req_id: u64,
    ) -> Result<Vec<DispatchEffect>, CtlError> {
        let parsed: ServiceStopWireParams = parse_params(params, "service.stop")?;
        if !is_valid_service_id(&parsed.service_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{}'",
                parsed.service_id
            )));
        }
        let running = self
            .registry
            .get(&parsed.service_id)
            .filter(|svc| svc.online)
            .map(|svc| (svc.owner.pid, svc.session_id.clone()));
        let spec = self.registry.launch_spec(&parsed.service_id).cloned();
        let known_component = self.registry.component_info(&parsed.service_id).is_some();
        if running.is_none() && !known_component {
            return Err(cold_start_error(
                ErrorCode::Unavailable,
                &parsed.service_id,
                "unknown_component",
                &format!(
                    "service '{}' is not registered or discovered",
                    parsed.service_id
                ),
                None,
                "owo component list",
            ));
        }
        if running.is_none()
            && !spec
                .as_ref()
                .is_some_and(ComponentLaunchSpec::is_launchable)
        {
            return Err(cold_start_error(
                ErrorCode::Unavailable,
                &parsed.service_id,
                "cold_start_unsupported",
                &format!(
                    "component '{}' is not running and has no launch spec",
                    parsed.service_id
                ),
                None,
                "owo doctor",
            ));
        }
        let hello_service = self
            .dispatch_sessions
            .get(&ctx.session_id)
            .and_then(|s| s.ctx.service_id.clone())
            .or_else(|| ctx.service_id.clone());
        let is_clean_self_stop = match running.as_ref() {
            Some((_, running_sid)) => ctx.session_id == *running_sid,
            None => {
                parsed.self_stop
                    && ctx.role == PeerRole::Product
                    && hello_service.as_deref() == Some(parsed.service_id.as_str())
            }
        };
        let now_mono = self.clock.now_ms();
        self.mark_supervisor_stopped(&parsed.service_id);
        let was_running = self
            .registry
            .mark_service_stopped(&parsed.service_id, now_mono)
            .is_some();
        let notify_quit = running.is_some() && !is_clean_self_stop;
        if notify_quit {
            if let Some((_, ref target_session)) = running {
                let mut quit_params = Map::new();
                quit_params.insert(
                    "service_id".into(),
                    Value::String(parsed.service_id.clone()),
                );
                quit_params.insert("reason".into(), Value::String("service.stop".to_owned()));
                self.pending_notifies.push(HubPendingNotify {
                    session_id: target_session.clone(),
                    method: "lifecycle.quit".to_owned(),
                    params: quit_params.clone(),
                });
            }
        }
        self.fail_hub_waiters_for_service(&parsed.service_id, "stopped");
        self.fail_hub_cold_starts(&parsed.service_id);
        let mut effects = vec![DispatchEffect::StopService {
            service_id: parsed.service_id.clone(),
            notify_quit,
            fail_waiters: true,
            fail_cold_starts: true,
            worker_stop: !is_clean_self_stop,
            clean_self_stop: is_clean_self_stop,
            was_running,
            running_pid: running.as_ref().map(|(pid, _)| *pid),
        }];
        if notify_quit {
            if let Some((_, ref target_session)) = running {
                let mut quit_params = Map::new();
                quit_params.insert(
                    "service_id".into(),
                    Value::String(parsed.service_id.clone()),
                );
                quit_params.insert("reason".into(), Value::String("service.stop".to_owned()));
                effects.push(DispatchEffect::Notify {
                    session_id: target_session.clone(),
                    method: "lifecycle.quit".to_owned(),
                    params: quit_params,
                });
            }
        }
        let _ = (spec, was_running);
        Ok(effects)
    }

    fn plan_service_call(
        &mut self,
        ctx: &SessionContext,
        params: Map<String, Value>,
        req_id: u64,
    ) -> Result<Vec<DispatchEffect>, CtlError> {
        if self.draining.is_some() {
            return Err(crate::kernel_policy::draining_error());
        }
        let parsed: ServiceCallParams = parse_params(params, "service.call")?;
        parsed.validate()?;
        let timeout_ms = parsed.timeout_ms.unwrap_or(30_000);
        if let Some(svc) = self.registry.get(&parsed.service_id) {
            if svc.online {
                let requires_approval = crate::registry::check_advertised_command_approval(
                    &svc.abilities.commands,
                    &parsed.service_id,
                    &parsed.action,
                )?;
                if requires_approval {
                    let digest = canonical_args_digest(&parsed.arguments);
                    let mut store = self
                        .approval_store
                        .lock()
                        .map_err(|_| CtlError::LockPoisoned)?;
                    if let Some(verified) = store.verify_or_challenge(&ApprovalCheckRequest {
                        caller_role: ctx.role,
                        caller_service_id: ctx.service_id.as_deref(),
                        caller_pid: ctx.owner.pid,
                        target_service: &parsed.service_id,
                        action_or_keys: &parsed.action,
                        canonical_args_digest: &digest,
                        approval_token: parsed.approval_token.as_deref(),
                        required: true,
                        now_unix_ms: now_unix_ms(),
                    })? {
                        store.consume(verified)?;
                    }
                }
                let target_session_id = svc.session_id.clone();
                let deadline = self.clock.now_ms().saturating_add(timeout_ms);
                let skip_journal = crate::kernel_policy::resolve_call_policy(
                    &self.registry,
                    &parsed.service_id,
                    &parsed.action,
                )
                .skip_journal;
                self.forwarded_calls.insert(
                    (ctx.session_id.clone(), req_id),
                    HubForwardedCall {
                        caller_session_id: ctx.session_id.clone(),
                        caller_req_id: req_id,
                        target_session_id: target_session_id.clone(),
                        target_service_id: parsed.service_id.clone(),
                        deadline_mono_ms: deadline,
                        skip_journal,
                    },
                );
                self.inflight_calls = self.inflight_calls.saturating_add(1);
                if !skip_journal {
                    self.record_rpc_journal(
                        Some(&ctx.session_id),
                        ctx.service_id.as_deref().unwrap_or(&ctx.client_id),
                        "service.call",
                        {
                            let mut journal = Map::new();
                            journal.insert(
                                "service_id".into(),
                                Value::String(parsed.service_id.clone()),
                            );
                            journal.insert("action".into(), Value::String(parsed.action.clone()));
                            journal
                        },
                    );
                }
                return Ok(vec![
                    DispatchEffect::ForwardCall {
                        service_id: parsed.service_id,
                        target_session_id,
                        caller_req_id: req_id,
                        timeout_ms,
                    },
                    DispatchEffect::Pending,
                ]);
            }
        }
        let now_mono = self.clock.now_ms();
        if self.registry.is_in_boot_reconcile(now_mono) {
            let remaining = self.registry.boot_reconcile_remaining_ms(now_mono).max(50);
            return Err(unavailable_service_error(
                &parsed.service_id,
                "boot_reconciling",
                Some(remaining),
                true,
            ));
        }
        resolve_launchable_spec(&self.registry, &parsed.service_id)?;
        let skip_journal = crate::kernel_policy::resolve_call_policy(
            &self.registry,
            &parsed.service_id,
            &parsed.action,
        )
        .skip_journal;
        self.enqueue_hub_cold_start(
            &parsed.service_id,
            &ctx.session_id,
            req_id,
            parsed.timeout_ms,
            "service.call",
            skip_journal,
        );
        Ok(vec![
            DispatchEffect::EnqueueColdStart {
                service_id: parsed.service_id,
                caller_session_id: ctx.session_id.clone(),
                caller_req_id: req_id,
                timeout_ms: parsed.timeout_ms,
                kind: "service.call".to_owned(),
            },
            DispatchEffect::Pending,
        ])
    }

    fn plan_stream_open(
        &mut self,
        ctx: &SessionContext,
        params: Map<String, Value>,
        req_id: u64,
    ) -> Result<Vec<DispatchEffect>, CtlError> {
        let parsed: StreamOpenParams = parse_params(params.clone(), "stream.open")?;
        let target_online = self
            .registry
            .get(&parsed.service_id)
            .is_some_and(|svc| svc.online);
        if target_online {
            return Ok(vec![
                DispatchEffect::BrokerStreamHandoff {
                    service_id: parsed.service_id,
                },
                DispatchEffect::Pending,
            ]);
        }
        // Valid offline ids validate then cold-start when a launch spec exists.
        // Invalid ids skip field validation here so the live reactor can fail closed
        // as UNAVAILABLE without turning them into INVALID_PARAMS.
        if is_valid_service_id(&parsed.service_id) {
            parsed.validate()?;
            if resolve_launchable_spec(&self.registry, &parsed.service_id).is_ok() {
                self.enqueue_hub_cold_start(
                    &parsed.service_id,
                    &ctx.session_id,
                    req_id,
                    None,
                    "stream.open",
                    false,
                );
                return Ok(vec![
                    DispatchEffect::EnqueueColdStart {
                        service_id: parsed.service_id,
                        caller_session_id: ctx.session_id.clone(),
                        caller_req_id: req_id,
                        timeout_ms: None,
                        kind: "stream.open".to_owned(),
                    },
                    DispatchEffect::Pending,
                ]);
            }
        }
        // In-process origin path: broker even when the target is unregistered so
        // Team-ID, quota, and transport checks still run. The live reactor fail-closes
        // unknown/offline peers as UNAVAILABLE after consulting these effects.
        Ok(vec![
            DispatchEffect::BrokerStreamHandoff {
                service_id: parsed.service_id,
            },
            DispatchEffect::Pending,
        ])
    }

    fn plan_rpc_cancel(
        &mut self,
        ctx: &SessionContext,
        params: Map<String, Value>,
        _req_id: u64,
    ) -> Result<Vec<DispatchEffect>, CtlError> {
        let parsed: RpcCancelParams = parse_params(params, "rpc.cancel")?;
        parsed.validate()?;
        self.ensure_dispatch_session(ctx);
        let (cancelled, already_completed, forward) = {
            let session = self
                .dispatch_sessions
                .get_mut(&ctx.session_id)
                .ok_or_else(|| {
                    CtlError::stream(ErrorCode::Unavailable, "dispatch session is not attached")
                })?;
            let (res, should_emit) = session
                .inflight
                .cancel(parsed.target_id, parsed.reason.as_deref())?;
            (res.cancelled, res.already_completed, should_emit)
        };
        let mut forward_to_target = false;
        if cancelled {
            self.cancel_hub_cold_start_waiter(&ctx.session_id, parsed.target_id);
            if let Some(fwd) = self
                .forwarded_calls
                .remove(&(ctx.session_id.clone(), parsed.target_id))
            {
                self.inflight_calls = self.inflight_calls.saturating_sub(1);
                forward_to_target = true;
                let mut cancel_params = Map::new();
                cancel_params.insert("target_id".into(), Value::from(fwd.caller_req_id));
                if let Some(reason) = parsed.reason.as_deref() {
                    cancel_params.insert("reason".into(), Value::String(reason.to_owned()));
                }
                self.pending_notifies.push(HubPendingNotify {
                    session_id: fwd.target_session_id.clone(),
                    method: "rpc.cancel".to_owned(),
                    params: cancel_params.clone(),
                });
                let msg = match parsed.reason.as_deref() {
                    Some(r) => format!("request {} cancelled: {r}", parsed.target_id),
                    None => format!("request {} cancelled", parsed.target_id),
                };
                self.pending_terminals.push(HubPendingTerminal {
                    session_id: ctx.session_id.clone(),
                    req_id: parsed.target_id,
                    outcome: Err(ErrorObject::new(ErrorCode::Cancelled, msg)),
                });
                if !fwd.skip_journal {
                    self.record_terminal_call_outcome(
                        Some(&ctx.session_id),
                        "service.call",
                        "cancelled",
                    );
                }
            } else {
                let msg = match parsed.reason.as_deref() {
                    Some(r) => format!("request {} cancelled: {r}", parsed.target_id),
                    None => format!("request {} cancelled", parsed.target_id),
                };
                self.pending_terminals.push(HubPendingTerminal {
                    session_id: ctx.session_id.clone(),
                    req_id: parsed.target_id,
                    outcome: Err(ErrorObject::new(ErrorCode::Cancelled, msg)),
                });
            }
        }
        let mut out = Map::new();
        out.insert("target_id".into(), Value::from(parsed.target_id));
        out.insert("cancelled".into(), Value::Bool(cancelled));
        out.insert("already_completed".into(), Value::Bool(already_completed));
        let mut effects = vec![DispatchEffect::CancelPeerRequest {
            target_id: parsed.target_id,
            cancelled,
            forward_to_target,
        }];
        if forward_to_target {
            effects.push(DispatchEffect::Notify {
                session_id: self
                    .pending_notifies
                    .last()
                    .map(|n| n.session_id.clone())
                    .unwrap_or_default(),
                method: "rpc.cancel".to_owned(),
                params: self
                    .pending_notifies
                    .last()
                    .map(|n| n.params.clone())
                    .unwrap_or_default(),
            });
        }
        effects.push(DispatchEffect::ReplyOk { result: out });
        let _ = forward;
        Ok(effects)
    }

    fn enqueue_hub_cold_start(
        &mut self,
        service_id: &str,
        caller_session_id: &str,
        caller_req_id: u64,
        timeout_ms: Option<u64>,
        kind: &str,
        skip_journal: bool,
    ) {
        let now = self.clock.now_ms();
        let budget = timeout_ms
            .unwrap_or(self.config.cold_start_timeout_ms)
            .clamp(50, self.config.cold_start_timeout_ms.max(50));
        let deadline = now.saturating_add(budget);
        let waiter = HubColdStartWaiter {
            caller_session_id: caller_session_id.to_owned(),
            caller_req_id,
            deadline_mono_ms: deadline,
            kind: kind.to_owned(),
            cancelled: false,
            skip_journal,
        };
        self.cold_starts
            .entry(service_id.to_owned())
            .and_modify(|group| {
                group.deadline_mono_ms = group.deadline_mono_ms.max(deadline);
                group.waiters.push(waiter.clone());
            })
            .or_insert(HubColdStart {
                deadline_mono_ms: deadline,
                waiters: vec![waiter],
            });
    }

    fn cancel_hub_cold_start_waiter(&mut self, session_id: &str, req_id: u64) {
        for group in self.cold_starts.values_mut() {
            for waiter in &mut group.waiters {
                if waiter.caller_session_id == session_id && waiter.caller_req_id == req_id {
                    waiter.cancelled = true;
                }
            }
        }
    }

    fn fail_hub_cold_starts(&mut self, service_id: &str) {
        if let Some(group) = self.cold_starts.remove(service_id) {
            let err = cold_start_error(
                ErrorCode::Unavailable,
                service_id,
                "service_stopped",
                &format!("service '{service_id}' was stopped during cold-start"),
                None,
                &format!("owo component restart {service_id}"),
            )
            .to_error_object();
            for waiter in group.waiters {
                if waiter.cancelled {
                    continue;
                }
                self.pending_terminals.push(HubPendingTerminal {
                    session_id: waiter.caller_session_id,
                    req_id: waiter.caller_req_id,
                    outcome: Err(err.clone()),
                });
            }
        }
    }

    fn fail_hub_waiters_for_service(&mut self, service_id: &str, reason: &str) {
        let keys: Vec<(String, u64)> = self
            .forwarded_calls
            .iter()
            .filter(|(_, fwd)| fwd.target_service_id == service_id)
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            if let Some(fwd) = self.forwarded_calls.remove(&key) {
                self.inflight_calls = self.inflight_calls.saturating_sub(1);
                self.pending_terminals.push(HubPendingTerminal {
                    session_id: fwd.caller_session_id,
                    req_id: fwd.caller_req_id,
                    outcome: Err(ErrorObject::new(
                        ErrorCode::Unavailable,
                        format!("service '{service_id}' {reason}"),
                    )),
                });
            }
        }
    }

    /// Completes a forwarded call and journals the terminal outcome.
    pub fn complete_forwarded_call(
        &mut self,
        caller_session_id: &str,
        caller_req_id: u64,
        outcome: Result<Map<String, Value>, ErrorObject>,
    ) -> bool {
        let Some(fwd) = self
            .forwarded_calls
            .remove(&(caller_session_id.to_owned(), caller_req_id))
        else {
            return false;
        };
        self.inflight_calls = self.inflight_calls.saturating_sub(1);
        if let Some(session) = self.dispatch_sessions.get_mut(caller_session_id) {
            let _ = session.inflight.complete(caller_req_id);
        }
        let label = match &outcome {
            Ok(_) => "ok",
            Err(err) => err.code.as_str(),
        };
        if !fwd.skip_journal {
            self.record_terminal_call_outcome(Some(caller_session_id), "service.call", label);
        }
        self.pending_terminals.push(HubPendingTerminal {
            session_id: caller_session_id.to_owned(),
            req_id: caller_req_id,
            outcome,
        });
        true
    }

    /// Sweeps expired forwarded calls and cold-start waiters using the hub clock.
    pub fn sweep_dispatch_deadlines(&mut self) {
        let now = self.clock.now_ms();
        let expired_keys: Vec<(String, u64)> = self
            .forwarded_calls
            .iter()
            .filter(|(_, fwd)| now >= fwd.deadline_mono_ms)
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired_keys {
            if let Some(fwd) = self.forwarded_calls.remove(&key) {
                self.inflight_calls = self.inflight_calls.saturating_sub(1);
                self.expired_calls = self.expired_calls.saturating_add(1);
                if let Some(session) = self.dispatch_sessions.get_mut(&fwd.caller_session_id) {
                    let _ = session.inflight.complete(fwd.caller_req_id);
                }
                if !fwd.skip_journal {
                    self.record_terminal_call_outcome(
                        Some(&fwd.caller_session_id),
                        "service.call",
                        "timeout",
                    );
                }
                self.pending_terminals.push(HubPendingTerminal {
                    session_id: fwd.caller_session_id,
                    req_id: fwd.caller_req_id,
                    outcome: Err(ErrorObject::new(
                        ErrorCode::Timeout,
                        format!("service.call to '{}' timed out", fwd.target_service_id),
                    )),
                });
            }
        }
        let expired_services: Vec<String> = self
            .cold_starts
            .iter()
            .filter(|(_, group)| now >= group.deadline_mono_ms)
            .map(|(sid, _)| sid.clone())
            .collect();
        for service_id in expired_services {
            if let Some(group) = self.cold_starts.remove(&service_id) {
                for waiter in group.waiters {
                    if waiter.cancelled {
                        continue;
                    }
                    self.pending_terminals.push(HubPendingTerminal {
                        session_id: waiter.caller_session_id,
                        req_id: waiter.caller_req_id,
                        outcome: Err(ErrorObject::new(
                            ErrorCode::Timeout,
                            format!("cold-start of '{service_id}' timed out"),
                        )),
                    });
                }
            }
        }
    }

    /// Replays non-cancelled cold-start waiters after `service.register`.
    pub fn resume_cold_starts_after_register(&mut self, service_id: &str) {
        let Some(group) = self.cold_starts.remove(service_id) else {
            return;
        };
        for waiter in group.waiters {
            if waiter.cancelled {
                continue;
            }
            match waiter.kind.as_str() {
                "service.start" => {
                    let mut out = Map::new();
                    out.insert("started".into(), Value::Bool(true));
                    out.insert("already_running".into(), Value::Bool(false));
                    out.insert("service_id".into(), Value::String(service_id.to_owned()));
                    self.pending_terminals.push(HubPendingTerminal {
                        session_id: waiter.caller_session_id,
                        req_id: waiter.caller_req_id,
                        outcome: Ok(out),
                    });
                }
                "service.call" => {
                    if let Some(svc) = self.registry.get(service_id) {
                        if svc.online {
                            let target_session_id = svc.session_id.clone();
                            self.forwarded_calls.insert(
                                (waiter.caller_session_id.clone(), waiter.caller_req_id),
                                HubForwardedCall {
                                    caller_session_id: waiter.caller_session_id.clone(),
                                    caller_req_id: waiter.caller_req_id,
                                    target_session_id,
                                    target_service_id: service_id.to_owned(),
                                    deadline_mono_ms: waiter.deadline_mono_ms,
                                    skip_journal: waiter.skip_journal,
                                },
                            );
                            self.inflight_calls = self.inflight_calls.saturating_add(1);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn record_terminal_call_outcome(
        &mut self,
        session_id: Option<&str>,
        method: &str,
        outcome: &str,
    ) {
        let mut params = Map::new();
        params.insert("outcome".into(), Value::String(outcome.to_owned()));
        params.insert("method".into(), Value::String(method.to_owned()));
        self.record_rpc_journal(session_id, "owod", &format!("{method}.{outcome}"), params);
    }

    /// Records a live forwarded `service.call` so `service.health` can report in-flight work.
    pub fn note_live_forwarded_call(&mut self) {
        self.inflight_calls = self.inflight_calls.saturating_add(1);
    }

    /// Tracks a live forwarded call in the hub table used by cancel, stop, and health.
    pub fn track_live_forwarded_call(
        &mut self,
        caller_session_id: &str,
        caller_req_id: u64,
        target_session_id: &str,
        target_service_id: &str,
        timeout_ms: u64,
        skip_journal: bool,
    ) {
        let deadline = self.clock.now_ms().saturating_add(timeout_ms);
        let inserted = self
            .forwarded_calls
            .insert(
                (caller_session_id.to_owned(), caller_req_id),
                HubForwardedCall {
                    caller_session_id: caller_session_id.to_owned(),
                    caller_req_id,
                    target_session_id: target_session_id.to_owned(),
                    target_service_id: target_service_id.to_owned(),
                    deadline_mono_ms: deadline,
                    skip_journal,
                },
            )
            .is_none();
        if inserted {
            self.inflight_calls = self.inflight_calls.saturating_add(1);
        }
    }

    /// Records a live forwarded-call completion.
    ///
    /// Terminal journaling belongs to [`Self::complete_forwarded_call`], which knows
    /// whether the original dispatch skipped the wire-replay journal.
    pub fn note_live_forwarded_complete(&mut self, _session_id: Option<&str>, _outcome: &str) {
        self.inflight_calls = self.inflight_calls.saturating_sub(1);
    }

    /// Records a live forwarded-call deadline expiry.
    pub fn note_live_forwarded_timeout(&mut self, _session_id: Option<&str>) {
        self.inflight_calls = self.inflight_calls.saturating_sub(1);
        self.expired_calls = self.expired_calls.saturating_add(1);
    }

    /// Dispatches one request belonging strictly to the 5 frozen kernel primitives:
    /// `service.*`, `config.*`, `state.*`/`events.*`, `log.*`, or `stream.open`.
    ///
    /// The 5-verb + `rpc.cancel` decisions go through [`Self::dispatch_effects`]. Other methods
    /// keep the existing in-process match. Any method outside the 5 frozen primitives fails
    /// closed with [`ErrorCode::MethodNotFound`].
    pub fn dispatch_request(
        &mut self,
        ctx: &mut SessionContext,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<Map<String, Value>, CtlError> {
        if matches!(
            method,
            "service.start" | "service.stop" | "service.call" | "stream.open" | "rpc.cancel"
        ) {
            self.ensure_dispatch_session(ctx);
            let req_id = {
                let session = self.dispatch_sessions.get(&ctx.session_id).ok_or_else(|| {
                    CtlError::stream(ErrorCode::Unavailable, "dispatch session is not attached")
                })?;
                let mut id = 1u64;
                while session.inflight.is_active(id) {
                    id = id.saturating_add(2);
                }
                id
            };
            if let Some(session) = self.dispatch_sessions.get_mut(&ctx.session_id) {
                let _ = session.inflight.track_incoming(req_id);
            }
            let exec_params = params.clone();
            let effects = match self.dispatch_effects(ctx, method, params, req_id) {
                Ok(effects) => effects,
                Err(err) => {
                    if let Some(session) = self.dispatch_sessions.get_mut(&ctx.session_id) {
                        let _ = session.inflight.complete(req_id);
                    }
                    return Err(err);
                }
            };
            self.execute_sync_dispatch_effects(ctx, method, exec_params, req_id, effects)
        } else {
            self.dispatch_request_inner(ctx, method, params)
        }
    }

    fn execute_sync_dispatch_effects(
        &mut self,
        ctx: &SessionContext,
        method: &str,
        params: Map<String, Value>,
        req_id: u64,
        effects: Vec<DispatchEffect>,
    ) -> Result<Map<String, Value>, CtlError> {
        let mut reply_ok = None;
        let mut reply_err = None;
        let mut start_service = None;
        let mut stop_service: Option<(String, bool, bool, bool, Option<i32>)> = None;
        let mut broker_stream = false;
        let mut pending = false;
        for effect in effects {
            match effect {
                DispatchEffect::ReplyOk { result } => reply_ok = Some(result),
                DispatchEffect::ReplyErr { error } => reply_err = Some(error),
                DispatchEffect::EnqueueColdStart {
                    service_id, kind, ..
                } if kind == "service.start" => start_service = Some(service_id),
                DispatchEffect::StopService {
                    service_id,
                    worker_stop,
                    clean_self_stop,
                    was_running,
                    running_pid,
                    ..
                } => {
                    stop_service = Some((
                        service_id,
                        worker_stop,
                        clean_self_stop,
                        was_running,
                        running_pid,
                    ))
                }
                DispatchEffect::BrokerStreamHandoff { .. } => broker_stream = true,
                DispatchEffect::Pending
                | DispatchEffect::EnqueueColdStart { .. }
                | DispatchEffect::ForwardCall { .. } => pending = true,
                DispatchEffect::OffloadWorker { .. }
                | DispatchEffect::CancelPeerRequest { .. }
                | DispatchEffect::Notify { .. }
                | DispatchEffect::FlushSubscriptions => {}
            }
        }
        let finish = |hub: &mut Self, result: Result<Map<String, Value>, CtlError>| {
            if let Some(session) = hub.dispatch_sessions.get_mut(&ctx.session_id) {
                let _ = session.inflight.complete(req_id);
            }
            result
        };
        if let Some(error) = reply_err {
            return finish(self, Err(CtlError::Remote(error)));
        }
        if let Some(service_id) = start_service {
            let spec = match resolve_launchable_spec(&self.registry, &service_id) {
                Ok(spec) => spec,
                Err(err) => return finish(self, Err(err)),
            };
            let outcome =
                match self
                    .launcher
                    .start_component(&service_id, &spec, self.socket_path.as_deref())
                {
                    Ok(outcome) => outcome,
                    Err(failure) => {
                        return finish(
                            self,
                            Err(cold_start_error(
                                ErrorCode::Unavailable,
                                &service_id,
                                "cold_start_failed",
                                &failure.message,
                                failure.stderr_tail.as_deref(),
                                &failure.recovery_cmd,
                            )),
                        );
                    }
                };
            let mut out = Map::new();
            out.insert("started".into(), Value::Bool(true));
            out.insert("already_running".into(), Value::Bool(false));
            out.insert("service_id".into(), Value::String(service_id));
            out.insert("method".into(), Value::String(outcome.method));
            if let Some(pid) = outcome.pid {
                out.insert("pid".into(), Value::from(pid));
            }
            if let Some(detail) = outcome.detail {
                out.insert("detail".into(), Value::String(detail));
            }
            return finish(self, Ok(out));
        }
        if let Some((service_id, worker_stop, clean_self_stop, was_running, running_pid)) =
            stop_service
        {
            let spec = self.registry.launch_spec(&service_id).cloned();
            let detail = if clean_self_stop || !worker_stop {
                "clean self-stop".to_owned()
            } else {
                match self
                    .launcher
                    .stop_component(&service_id, spec.as_ref(), running_pid)
                {
                    Ok(detail) => detail,
                    Err(failure) => {
                        return finish(
                            self,
                            Err(cold_start_error(
                                ErrorCode::Unavailable,
                                &service_id,
                                "stop_failed",
                                &failure.message,
                                failure.stderr_tail.as_deref(),
                                &failure.recovery_cmd,
                            )),
                        );
                    }
                }
            };
            let mut out = Map::new();
            out.insert("stopped".into(), Value::Bool(true));
            out.insert("was_running".into(), Value::Bool(was_running));
            out.insert("service_id".into(), Value::String(service_id));
            out.insert("detail".into(), Value::String(detail));
            return finish(self, Ok(out));
        }
        if broker_stream {
            let parsed: StreamOpenParams = match parse_params(params, method) {
                Ok(parsed) => parsed,
                Err(err) => return finish(self, Err(err)),
            };
            let brokered = match self.open_stream(ctx, &parsed) {
                Ok(brokered) => brokered,
                Err(err) => return finish(self, Err(err)),
            };
            return finish(self, to_result_map(&brokered.result));
        }
        if let Some(result) = reply_ok {
            return finish(self, Ok(result));
        }
        if pending {
            let mut pending_map = Map::new();
            pending_map.insert("pending".into(), Value::Bool(true));
            pending_map.insert("req_id".into(), Value::from(req_id));
            return Ok(pending_map);
        }
        finish(
            self,
            Err(CtlError::stream(
                ErrorCode::InternalError,
                format!("dispatch_effects for '{method}' produced no executable reply"),
            )),
        )
    }

    fn dispatch_request_inner(
        &mut self,
        ctx: &mut SessionContext,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<Map<String, Value>, CtlError> {
        let _metric = owo_ctl::metrics::span("owod", "rpc.dispatch").with_field("method", method);
        if self.draining.is_some() && !matches!(method, "service.health" | "health.get") {
            return Err(crate::kernel_policy::draining_error());
        }

        match method {
            // 1. `service.*` primitive family
            "service.register" => {
                if ctx.role != PeerRole::Product {
                    return Err(CtlError::stream(
                        ErrorCode::Forbidden,
                        format!("role '{:?}' cannot register a service", ctx.role),
                    ));
                }
                let parsed: RegisterParams = parse_params(params, method)?;
                let now_mono = self.clock.now_ms();
                let res = self.registry.register(
                    parsed.clone(),
                    ctx.owner,
                    ctx.session_id.clone(),
                    ctx.client_id.clone(),
                    ctx.protocol_version.clone(),
                    ctx.negotiated_protocol_version.clone(),
                    ctx.protocol_compat,
                    ctx.peer_code_signing.as_ref(),
                    self.config.server.required_team_id.as_deref(),
                    self.config.server.enforce_team_id_for_owo,
                    now_mono,
                )?;
                self.registry.set_caller_identity_enabled(
                    &res.service_id,
                    ctx.has_feature(FEATURE_CALLER_IDENTITY),
                );
                let alive = self.proc_watcher.watch(ctx.owner)?;
                if !alive && self.enforce_live_pid_watch {
                    let _ = self.cleanup_owner(ctx.owner);
                    return Err(CtlError::stream(
                        ErrorCode::Unavailable,
                        format!("registering process {} already exited", ctx.owner.pid),
                    ));
                }
                if let Some(ref mut sup) = self.supervisor {
                    sup.on_online(&parsed.service_id);
                }
                ctx.service_id = Some(parsed.service_id);
                to_result_map(&res)
            }
            "service.discover" | "abilities.get" => {
                let parsed: AbilitiesGetParams = parse_params(params, method)?;
                let res = self.registry.discover(&parsed)?;
                to_result_map(&res)
            }
            "service.health" | "health.get" => {
                let snap = self.health_snapshot()?;
                to_result_map(&snap)
            }
            "service.health.report" => {
                let parsed: HealthReportParams = parse_params(params, method)?;
                let now_mono = self.clock.now_ms();
                let last_err = parsed.last_error.map(|e| e.message);
                self.registry.ack_health_probe(
                    &parsed.service_id,
                    ctx.owner,
                    parsed.status,
                    last_err,
                    now_mono,
                )?;
                let mut out = Map::new();
                out.insert("acknowledged".into(), Value::Bool(true));
                out.insert("service_id".into(), Value::String(parsed.service_id));
                Ok(out)
            }
            "service.component.rescan" => {
                let roots = self.config.component_scan_roots();
                let res = self.registry.rescan_component_roots(&roots)?;
                self.sync_supervisor_components();
                to_result_map(&res)
            }
            "service.component.list" => {
                let parsed: ComponentListParams = if params.is_empty() {
                    ComponentListParams::default()
                } else {
                    parse_params(params, method)?
                };
                let res = self.registry.components(parsed.include_stopped);
                to_result_map(&res)
            }
            "service.start" => {
                let parsed: ServiceStartWireParams = parse_params(params, method)?;
                if !is_valid_service_id(&parsed.service_id) {
                    return Err(CtlError::InvalidParams(format!(
                        "invalid service_id '{}'",
                        parsed.service_id
                    )));
                }
                if let Some(svc) = self.registry.get(&parsed.service_id) {
                    if svc.online {
                        let mut out = Map::new();
                        out.insert("started".into(), Value::Bool(true));
                        out.insert("already_running".into(), Value::Bool(true));
                        out.insert("service_id".into(), Value::String(parsed.service_id));
                        if let Ok(pid) = u32::try_from(svc.owner.pid) {
                            out.insert("pid".into(), Value::from(pid));
                        }
                        return Ok(out);
                    }
                }
                let now_mono = self.clock.now_ms();
                if self.registry.is_in_boot_reconcile(now_mono) {
                    let remaining = self
                        .registry
                        .boot_reconcile_remaining_ms(now_mono)
                        .max(50);
                    return Err(unavailable_service_error(
                        &parsed.service_id,
                        "boot_reconciling",
                        Some(remaining),
                        true,
                    ));
                }
                let spec = resolve_launchable_spec(&self.registry, &parsed.service_id)?;
                self.mark_supervisor_started(&parsed.service_id, now_mono);
                let outcome = self
                    .launcher
                    .start_component(&parsed.service_id, &spec, self.socket_path.as_deref())
                    .map_err(|failure| {
                        cold_start_error(
                            ErrorCode::Unavailable,
                            &parsed.service_id,
                            "cold_start_failed",
                            &failure.message,
                            failure.stderr_tail.as_deref(),
                            &failure.recovery_cmd,
                        )
                    })?;
                let mut out = Map::new();
                out.insert("started".into(), Value::Bool(true));
                out.insert("already_running".into(), Value::Bool(false));
                out.insert("service_id".into(), Value::String(parsed.service_id));
                out.insert("method".into(), Value::String(outcome.method));
                if let Some(pid) = outcome.pid {
                    out.insert("pid".into(), Value::from(pid));
                }
                if let Some(detail) = outcome.detail {
                    out.insert("detail".into(), Value::String(detail));
                }
                Ok(out)
            }
            "service.stop" => {
                let parsed: ServiceStopWireParams = parse_params(params, method)?;
                if !is_valid_service_id(&parsed.service_id) {
                    return Err(CtlError::InvalidParams(format!(
                        "invalid service_id '{}'",
                        parsed.service_id
                    )));
                }
                let running_pid = self
                    .registry
                    .get(&parsed.service_id)
                    .filter(|svc| svc.online)
                    .map(|svc| svc.owner.pid);
                let spec = self.registry.launch_spec(&parsed.service_id).cloned();
                let known_component = self.registry.component_info(&parsed.service_id).is_some();
                if running_pid.is_none() && !known_component {
                    return Err(cold_start_error(
                        ErrorCode::Unavailable,
                        &parsed.service_id,
                        "unknown_component",
                        &format!("service '{}' is not registered or discovered", parsed.service_id),
                        None,
                        "owo component list",
                    ));
                }
                if running_pid.is_none()
                    && !spec.as_ref().is_some_and(ComponentLaunchSpec::is_launchable)
                {
                    return Err(cold_start_error(
                        ErrorCode::Unavailable,
                        &parsed.service_id,
                        "cold_start_unsupported",
                        &format!(
                            "component '{}' is not running and has no launch spec",
                            parsed.service_id
                        ),
                        None,
                        "owo doctor",
                    ));
                }
                let is_clean_self_stop = match running_pid {
                    Some(_) => ctx.service_id.as_deref() == Some(parsed.service_id.as_str()),
                    None => parsed.self_stop && ctx.role == PeerRole::Product,
                };
                let detail = if is_clean_self_stop {
                    "clean self-stop".to_owned()
                } else {
                    self.launcher
                        .stop_component(&parsed.service_id, spec.as_ref(), running_pid)
                        .map_err(|failure| {
                            cold_start_error(
                                ErrorCode::Unavailable,
                                &parsed.service_id,
                                "stop_failed",
                                &failure.message,
                                failure.stderr_tail.as_deref(),
                                &failure.recovery_cmd,
                            )
                        })?
                };
                let now_mono = self.clock.now_ms();
                self.mark_supervisor_stopped(&parsed.service_id);
                let was_running = self
                    .registry
                    .mark_service_stopped(&parsed.service_id, now_mono)
                    .is_some();
                let mut out = Map::new();
                out.insert("stopped".into(), Value::Bool(true));
                out.insert("was_running".into(), Value::Bool(was_running));
                out.insert("service_id".into(), Value::String(parsed.service_id));
                out.insert("detail".into(), Value::String(detail));
                Ok(out)
            }

            // 2. `config.*` primitive family
            "config.schema"
            | "config.get"
            | "config.set"
            | "config.reload"
            | "config.export"
            | "config.import_batch"
            | "config.history"
            | "config.tag"
            | "config.undo"
            | "config.rollback"
            | "config.workspace_set"
            | "config.workspace_list"
            | "config.workspace_resolve" => {
                let journal_params = is_journaled_config_mutation(method).then(|| params.clone());
                let handles = self.config_store_handles();
                let (out, changed) = execute_config_request(
                    &handles,
                    ConfigCallerCtx {
                        role: ctx.role,
                        service_id: ctx.service_id.as_deref(),
                        caller_pid: ctx.owner.pid,
                        client_id: &ctx.client_id,
                    },
                    method,
                    params,
                )?;
                if let Some(outcome) = changed {
                    self.emit_config_changed(&outcome);
                    if !outcome.dry_run {
                        if let Some(raw_params) = journal_params {
                            let actor = ctx.service_id.as_deref().unwrap_or(&ctx.client_id);
                            self.record_rpc_journal(Some(&ctx.session_id), actor, method, raw_params);
                        }
                        self.autostart_from_config_change(&outcome);
                    }
                }
                Ok(out)
            }

            // 3. `state.*` / `events.*` primitive family
            "state.publish" => {
                let journal_params = params.clone();
                let parsed: StatePublishWireParams = parse_params(params, method)?;
                if self.enforce_live_pid_watch
                    && !self
                        .registry
                        .is_live_owner(&parsed.service_id, ctx.owner, &ctx.session_id)
                {
                    return Err(CtlError::stream(
                        ErrorCode::Forbidden,
                        format!(
                            "state.publish requires live service.register ownership of '{}'",
                            parsed.service_id
                        ),
                    ));
                }
                let wire = StatePublishParams {
                    service_id: parsed.service_id,
                    key: parsed.key,
                    summary_state: parsed.summary_state,
                    payload: parsed.payload,
                    host_id: parsed.host_id,
                };
                let delta = self.state_table.publish(
                    ctx.role,
                    ctx.service_id.as_deref(),
                    ctx.owner,
                    ctx.session_id.clone(),
                    Some(ctx.client_id.clone()),
                    wire,
                    parsed.ttl_ms,
                    now_unix_ms(),
                    self.clock.now_ms(),
                )?;
                let actor = ctx.service_id.as_deref().unwrap_or(&ctx.client_id);
                self.record_rpc_journal(Some(&ctx.session_id), actor, "state.publish", journal_params);
                to_result_map(&delta)
            }
            "state.get" => {
                let parsed: StateGetParams = parse_params(params, method)?;
                let res = self.state_table.get(&parsed, self.clock.now_ms())?;
                to_result_map(&res)
            }
            "state.watch" => {
                let parsed: StateWatchParams = parse_params(params, method)?;
                let outcome: StateWatchOutcome = self.state_table.watch(
                    ctx.subscriber_id,
                    parsed,
                    DEFAULT_SUBSCRIBER_RING_CAPACITY,
                    self.clock.now_ms(),
                )?;
                let mut map = to_result_map(&outcome.result)?;
                map.insert(
                    "resync_required".into(),
                    Value::Bool(outcome.resync_required),
                );
                map.insert(
                    "replayed_deltas".into(),
                    serde_json::to_value(&outcome.replayed_deltas).map_err(|e| {
                        CtlError::InvalidFrame(format!("serialize replayed_deltas: {e}"))
                    })?,
                );
                Ok(map)
            }
            "state.lease" => {
                let parsed: StateLeaseParams = parse_params(params, method)?;
                let lease: LeaseRecord = self.state_table.acquire_or_renew_lease(
                    ctx.role,
                    &parsed.namespace,
                    &parsed.key,
                    ctx.owner,
                    ctx.session_id.clone(),
                    parsed.tier,
                    parsed.ttl_ms,
                    self.clock.now_ms(),
                )?;
                let _ = self.proc_watcher.watch(ctx.owner)?;
                to_result_map(&lease)
            }
            "state.release" => {
                let parsed: StateReleaseParams = parse_params(params, method)?;
                let released = self.state_table.release_lease(
                    &parsed.namespace,
                    &parsed.key,
                    ctx.owner,
                )?;
                let mut out = Map::new();
                out.insert("released".into(), Value::Bool(released));
                Ok(out)
            }
            "events.emit" | "event.emit" => {
                let parsed: EventEmitParams = parse_params(params, method)?;
                if self.enforce_live_pid_watch
                    && !self
                        .registry
                        .is_live_owner(&parsed.source_service, ctx.owner, &ctx.session_id)
                {
                    return Err(CtlError::stream(
                        ErrorCode::Forbidden,
                        format!(
                            "events.emit requires live service.register ownership of '{}'",
                            parsed.source_service
                        ),
                    ));
                }
                let stamped = self.event_bus.emit_from_peer(
                    ctx.role,
                    ctx.service_id.as_deref(),
                    parsed,
                )?;
                to_result_map(&stamped)
            }
            "events.subscribe" => {
                let parsed: EventSubscribeParams = parse_params(params, method)?;
                let outcome: EventSubscribeOutcome = self.event_bus.subscribe(
                    ctx.subscriber_id,
                    parsed,
                    DEFAULT_SUBSCRIBER_RING_CAPACITY,
                )?;
                let mut map = to_result_map(&outcome.result)?;
                map.insert(
                    "resync_required".into(),
                    Value::Bool(outcome.resync_required),
                );
                map.insert(
                    "replayed_events".into(),
                    serde_json::to_value(&outcome.replayed_events).map_err(|e| {
                        CtlError::InvalidFrame(format!("serialize replayed_events: {e}"))
                    })?,
                );
                Ok(map)
            }
            "events.unsubscribe" => {
                let parsed: EventUnsubscribeWireParams = parse_params(params, method)?;
                let res = self
                    .event_bus
                    .unsubscribe(ctx.subscriber_id, &parsed.topics)?;
                to_result_map(&res)
            }

            // 4. `log.*` primitive family
            "log.emit" => {
                let input: LogEmitInput = parse_params(params, method)?;
                let seq = self.log_store.emit(input).map_err(log_err_to_ctl)?;
                let mut out = Map::new();
                out.insert("seq".into(), Value::from(seq));
                out.insert("hub_epoch".into(), Value::from(self.hub_epoch()));
                Ok(out)
            }
            "log.query" => {
                let filter: LogQueryFilter = parse_params(params, method)?;
                self.log_store.flush().map_err(log_err_to_ctl)?;
                let records = self.log_store.query(&filter).map_err(log_err_to_ctl)?;
                let mut out = Map::new();
                out.insert(
                    "records".into(),
                    serde_json::to_value(&records)
                        .map_err(|e| CtlError::InvalidFrame(format!("serialize log records: {e}")))?,
                );
                Ok(out)
            }
            "log.subscribe" => {
                let mut filter: LogSubscribeFilter = parse_params(params, method)?;
                // `CHARTER.md` §6 Guardrail #2: default self-log suppression for product daemons.
                if filter.exclude_service.is_none() {
                    filter.exclude_service = ctx.service_id.clone();
                }
                let sub = self.log_store.subscribe(filter).map_err(log_err_to_ctl)?;
                self.log_subscriptions.insert(ctx.subscriber_id, sub);
                let mut out = Map::new();
                out.insert("subscribed".into(), Value::Bool(true));
                out.insert("hub_epoch".into(), Value::from(self.hub_epoch()));
                Ok(out)
            }
            "log.unsubscribe" => {
                let removed = self.log_subscriptions.remove(&ctx.subscriber_id).is_some();
                let mut out = Map::new();
                out.insert("unsubscribed".into(), Value::Bool(removed));
                out.insert("hub_epoch".into(), Value::from(self.hub_epoch()));
                Ok(out)
            }

            // 5. `stream.open` primitive
            "stream.open" => {
                let parsed: StreamOpenParams = parse_params(params, method)?;
                let brokered = self.open_stream(ctx, &parsed)?;
                to_result_map(&brokered.result)
            }

            // Protocol control verb (cancel)
            "rpc.cancel" => {
                let parsed: RpcCancelParams = parse_params(params, method)?;
                parsed.validate()?;
                let mut out = Map::new();
                out.insert("target_id".into(), Value::from(parsed.target_id));
                out.insert("cancelled".into(), Value::Bool(false));
                Ok(out)
            }

            // Strict 5-primitive freeze: reject any 6th kernel verb fail-closed.
            other => Err(CtlError::stream(
                ErrorCode::MethodNotFound,
                format!(
                    "method '{other}' is not part of the frozen 5-primitive owod microkernel (service.*, config.*, state.*/events.*, log.*, stream.open)"
                ),
            )),
        }
    }

    /// Dispatches one-way `notify` frames (`log.emit`, `state.publish`, `events.emit`,
    /// `stream.credit`, `stream.close`, `rpc.cancel`).
    pub fn dispatch_notify(
        &mut self,
        ctx: &mut SessionContext,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<(), CtlError> {
        if self.draining.is_some() {
            return Err(crate::kernel_policy::draining_error());
        }
        match method {
            "log.emit" => {
                let input: LogEmitInput = parse_params(params, method)?;
                let _ = self.log_store.emit(input).map_err(log_err_to_ctl)?;
                Ok(())
            }
            "state.publish" => {
                let _ = self.dispatch_request(ctx, "state.publish", params)?;
                Ok(())
            }
            "events.emit" | "event.emit" => {
                let _ = self.dispatch_request(ctx, "events.emit", params)?;
                Ok(())
            }
            METHOD_STREAM_CREDIT => {
                let parsed: StreamCreditParams = parse_params(params, method)?;
                parsed.validate()?;
                validate_peering_notification(
                    parsed.origin_host.as_deref(),
                    parsed.hop_count,
                    self.config.server.local_host_id.as_deref(),
                )?;
                let _ = self
                    .stream_broker
                    .authorize_inband_stream(parsed.stream_id, &ctx.session_id)?;
                Ok(())
            }
            METHOD_STREAM_CLOSE => {
                let parsed: StreamCloseParams = parse_params(params, method)?;
                let _ = self.route_stream_close(ctx, &parsed)?;
                Ok(())
            }
            "rpc.cancel" => {
                let parsed: RpcCancelParams = parse_params(params, method)?;
                parsed.validate()?;
                Ok(())
            }
            other => Err(CtlError::stream(
                ErrorCode::MethodNotFound,
                format!("notify method '{other}' is not supported by owod"),
            )),
        }
    }

    /// Validates a `stream.credit` notification and resolves the opposite endpoint's `session_id`
    /// for live forwarding.
    pub fn route_stream_credit(
        &self,
        ctx: &SessionContext,
        params: &StreamCreditParams,
    ) -> Result<String, CtlError> {
        if self.draining.is_some() {
            return Err(crate::kernel_policy::draining_error());
        }
        params.validate()?;
        validate_peering_notification(
            params.origin_host.as_deref(),
            params.hop_count,
            self.config.server.local_host_id.as_deref(),
        )?;
        self.stream_broker
            .resolve_inband_peer(params.stream_id, &ctx.session_id)
            .map(str::to_owned)
    }

    /// Validates a `stream.close` notification, releases the caller's `StreamBroker` quota slot,
    /// and returns the opposite endpoint's `session_id` (if bound) for live forwarding.
    pub fn route_stream_close(
        &mut self,
        ctx: &SessionContext,
        params: &StreamCloseParams,
    ) -> Result<Option<String>, CtlError> {
        if self.draining.is_some() {
            return Err(crate::kernel_policy::draining_error());
        }
        params.validate()?;
        validate_peering_notification(
            params.origin_host.as_deref(),
            params.hop_count,
            self.config.server.local_host_id.as_deref(),
        )?;
        self.stream_broker
            .close_stream_for_session(params.stream_id, &ctx.session_id)
    }

    /// Brokers a `stream.open` request and returns the negotiated result plus any ephemeral
    /// OS FDs (`socketpair` or `shm`) ready for immediate 1-FD `SCM_RIGHTS` handoff + drop.
    pub fn open_stream(
        &mut self,
        ctx: &SessionContext,
        params: &StreamOpenParams,
    ) -> Result<BrokeredStream, CtlError> {
        if self.draining.is_some() {
            return Err(crate::kernel_policy::draining_error());
        }
        let target_session_id = self
            .registry
            .get(&params.service_id)
            .filter(|svc| svc.online)
            .map(|svc| svc.session_id.clone());
        let stream_ctx = ctx.as_stream_ctx(&self.config.server);
        self.stream_broker.open_stream(
            &stream_ctx,
            params,
            self.config.shm_dir.as_deref(),
            target_session_id,
        )
    }

    /// Creates a live [`LogSubscription`] handle for direct `log.subscribe` callers.
    pub fn subscribe_logs(&self, filter: LogSubscribeFilter) -> Result<LogSubscription, CtlError> {
        self.log_store.subscribe(filter).map_err(log_err_to_ctl)
    }

    /// Emits a structured debug [`owo_ctl::MetricSample`] directly into `owo-log.db` using the
    /// canonical `log.emit` schema (`level: "debug"`, `kind: "event"`, `message: "metric.<name>"`).
    pub fn record_metric_to_log_store(
        &mut self,
        sample: &owo_ctl::MetricSample,
    ) -> Result<u64, CtlError> {
        let input: LogEmitInput = parse_params(sample.to_log_emit_params(), "log.emit")?;
        self.log_store.emit(input).map_err(log_err_to_ctl)
    }

    /// Non-blocking drain of pending records/lag notices for a `dispatch_request("log.subscribe")`
    /// subscriber.
    pub fn drain_log_subscriber(&self, subscriber_id: u64) -> Vec<LogSubscriptionItem> {
        let Some(sub) = self.log_subscriptions.get(&subscriber_id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        while let Some(item) = sub.try_recv() {
            out.push(item);
        }
        out
    }

    /// Drains queued `StateTable` deltas for `subscriber_id`.
    pub fn drain_state_watcher(&mut self, subscriber_id: u64) -> Vec<StateDelivery> {
        self.state_table.drain_watcher(subscriber_id)
    }

    /// Drains queued `EventBus` notifications for `subscriber_id`.
    pub fn drain_event_subscriber(&mut self, subscriber_id: u64) -> Vec<EventDelivery> {
        self.event_bus.drain_subscriber(subscriber_id)
    }

    fn emit_config_changed(&mut self, outcome: &ConfigWriteOutcome) {
        let Some(ref notif) = outcome.notification else {
            return;
        };
        let mut ev_payload = Map::new();
        ev_payload.insert("config_rev".into(), Value::from(notif.config_rev));
        ev_payload.insert("batch_id".into(), Value::String(notif.batch_id.clone()));
        ev_payload.insert(
            "changed_keys".into(),
            Value::Array(
                notif
                    .changed_keys
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
        if let Some(ref origin) = notif.origin_client_id {
            ev_payload.insert("origin_client_id".into(), Value::String(origin.clone()));
        }
        let _ = self.event_bus.emit_internal(EventEmitParams {
            topic: "config.changed".into(),
            source_service: "owod".into(),
            payload: ev_payload,
            hub_epoch: None,
            seq: None,
            origin_host: None,
            hop_count: None,
        });
    }

    /// Pushes a non-blocking `LogKind::Rpc` wire-replay record (`seq`, `ts_mono_ns`, `actor`,
    /// `method`, `params_redacted`, `config_rev`) into `LogStore`'s bounded queue, plus periodic
    /// compact `StateTable` checkpoints every `WIRE_REPLAY_CHECKPOINT_INTERVAL` mutating RPCs.
    pub fn record_rpc_journal(
        &mut self,
        session_id: Option<&str>,
        actor: &str,
        method: &str,
        params: Map<String, Value>,
    ) {
        let now_mono_ms = self.clock.now_ms();
        let ts_mono_ns = now_mono_ms.saturating_mul(1_000_000);
        let config_rev = self.config_rev.load(Ordering::Acquire);
        let params_redacted = redact_rpc_journal_params(params);

        let mut payload = Map::new();
        payload.insert("actor".into(), Value::String(actor.to_owned()));
        payload.insert("method".into(), Value::String(method.to_owned()));
        payload.insert("params_redacted".into(), Value::Object(params_redacted));
        payload.insert("config_rev".into(), Value::from(config_rev));

        let _ = self.log_store.emit_journal(LogEmitInput {
            ts_ms: None,
            ts_mono_ns: Some(ts_mono_ns),
            level: LogLevel::Info,
            service: "owod".to_owned(),
            session_id: session_id.map(str::to_owned),
            op_id: None,
            kind: LogKind::Rpc,
            message: method.to_owned(),
            payload: Value::Object(payload),
        });

        self.rpc_journal_count = self.rpc_journal_count.saturating_add(1);
        if self
            .rpc_journal_count
            .is_multiple_of(WIRE_REPLAY_CHECKPOINT_INTERVAL)
        {
            self.emit_state_checkpoint(ts_mono_ns, now_mono_ms, config_rev);
        }
    }

    fn emit_state_checkpoint(&self, ts_mono_ns: u64, now_mono_ms: u64, config_rev: u64) {
        let query = StateGetParams {
            service_id: None,
            key: None,
            host_id: None,
        };
        let Ok(snapshot) = self.state_table.get(&query, now_mono_ms) else {
            return;
        };
        let entries: Vec<Value> = snapshot
            .entries
            .into_iter()
            .take(WIRE_REPLAY_CHECKPOINT_MAX_ENTRIES)
            .map(|entry| {
                let mut m = Map::new();
                m.insert("service_id".into(), Value::String(entry.service_id));
                m.insert("key".into(), Value::String(entry.key));
                m.insert(
                    "summary_state".into(),
                    serde_json::to_value(entry.summary_state).unwrap_or(Value::Null),
                );
                m.insert(
                    "payload".into(),
                    Value::Object(redact_rpc_journal_params(entry.payload)),
                );
                Value::Object(m)
            })
            .collect();

        let mut checkpoint = Map::new();
        checkpoint.insert("config_rev".into(), Value::from(config_rev));
        checkpoint.insert(
            "state_seq".into(),
            Value::from(self.state_table.latest_seq()),
        );
        checkpoint.insert("entry_count".into(), Value::from(entries.len() as u64));
        checkpoint.insert("entries".into(), Value::Array(entries));

        let _ = self.log_store.emit_journal(LogEmitInput {
            ts_ms: None,
            ts_mono_ns: Some(ts_mono_ns),
            level: LogLevel::Info,
            service: "owod".to_owned(),
            session_id: None,
            op_id: None,
            kind: LogKind::State,
            message: "state.checkpoint".to_owned(),
            payload: Value::Object(checkpoint),
        });
    }
}

/// Periodic compact `StateTable` checkpoint interval in journaled mutating RPCs.
const WIRE_REPLAY_CHECKPOINT_INTERVAL: u64 = 64;

/// Maximum state entries embedded in one compact `StateTable` checkpoint record.
const WIRE_REPLAY_CHECKPOINT_MAX_ENTRIES: usize = 64;

/// Maximum raw `service.call` JSON bytes parsed for wire-replay `params_redacted` capture
/// (larger payloads record metadata + byte count only to protect the HFT hot path).
const MAX_JOURNALED_SERVICE_CALL_BYTES: usize = 4_096;

fn is_journaled_config_mutation(method: &str) -> bool {
    matches!(
        method,
        "config.set" | "config.import_batch" | "config.rollback" | "config.undo"
    )
}

fn redact_rpc_journal_params(params: Map<String, Value>) -> Map<String, Value> {
    let scrubbed = redact_fields(params);
    scrub_sibling_secret_entries_map(scrubbed)
}

fn scrub_sibling_secret_entries_map(map: Map<String, Value>) -> Map<String, Value> {
    let sibling_secret = map
        .get("key")
        .or_else(|| map.get("name"))
        .and_then(Value::as_str)
        .is_some_and(is_legacy_secret_key);
    map.into_iter()
        .map(|(k, v)| {
            if sibling_secret && matches!(k.as_str(), "value" | "old_value" | "new_value") {
                let keep_ref = matches!(&v, Value::Null)
                    || matches!(&v, Value::String(s) if s.starts_with("keychain://"));
                if keep_ref {
                    (k, v)
                } else {
                    (k, Value::String(REDACTED.to_owned()))
                }
            } else {
                (k, scrub_sibling_secret_entries_value(v))
            }
        })
        .collect()
}

fn scrub_sibling_secret_entries_value(val: Value) -> Value {
    match val {
        Value::Object(map) => Value::Object(scrub_sibling_secret_entries_map(map)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(scrub_sibling_secret_entries_value)
                .collect(),
        ),
        other => other,
    }
}

struct RpcJournalEntry {
    session_id: String,
    actor: String,
    method: String,
    params: Map<String, Value>,
}

#[derive(Clone, Copy)]
struct ConfigCallerCtx<'a> {
    role: PeerRole,
    service_id: Option<&'a str>,
    caller_pid: i32,
    client_id: &'a str,
}

#[derive(Clone)]
struct ConfigHandles {
    store: Arc<Mutex<ConfigStore>>,
    config_rev: Arc<AtomicU64>,
    approval_store: Arc<Mutex<ApprovalStore>>,
    idempotency: Arc<Mutex<IdempotencyTable>>,
    clock: Arc<dyn Clock + Send + Sync>,
}

fn canonical_config_set_idempotency_args(
    entries: &[ConfigSetEntry],
    expected_rev: Option<u64>,
    batch_id: Option<&str>,
    dry_run: bool,
) -> Map<String, Value> {
    let (_, entries_digest) = canonical_config_entries_binding(entries);
    let mut args = Map::new();
    args.insert("entries_digest".into(), Value::String(entries_digest));
    if let Some(rev) = expected_rev {
        args.insert("expected_rev".into(), Value::from(rev));
    }
    if let Some(bid) = batch_id {
        args.insert("batch_id".into(), Value::String(bid.to_owned()));
    }
    args.insert("dry_run".into(), Value::Bool(dry_run));
    args
}

fn apply_gated_config_entries(
    cfg: &mut ConfigStore,
    approval_store: &Arc<Mutex<ApprovalStore>>,
    caller: ConfigCallerCtx<'_>,
    req: ConfigWriteRequest,
    is_import_batch: bool,
    approval_token: Option<&str>,
) -> Result<ConfigWriteOutcome, CtlError> {
    for entry in &req.entries {
        validate_product_write_scope(caller.role, caller.service_id, None, Some(&entry.key))?;
    }

    // Pre-validate schema, secrets, duplicate keys, expected_rev CAS, and batch_id via dry_run
    // before touching Pillar 5 approvals so invalid writes or stale CAS conflicts never burn a
    // single-use approval token.
    let precheck = cfg
        .set_batch(ConfigWriteRequest {
            dry_run: true,
            ..req.clone()
        })
        .map_err(config_err_to_ctl)?;

    if req.dry_run {
        return Ok(precheck);
    }

    let requires_approval = req
        .entries
        .iter()
        .any(|e| cfg.schema().key_requires_approval(&e.key));
    let verified = if requires_approval {
        let (keys_csv, digest) = canonical_config_entries_binding(&req.entries);
        let mut approvals = approval_store.lock().map_err(|_| CtlError::LockPoisoned)?;
        approvals.verify_or_challenge(&ApprovalCheckRequest {
            caller_role: caller.role,
            caller_service_id: caller.service_id,
            caller_pid: caller.caller_pid,
            target_service: "config",
            action_or_keys: &keys_csv,
            canonical_args_digest: &digest,
            approval_token,
            required: true,
            now_unix_ms: now_unix_ms(),
        })?
    } else {
        None
    };

    if precheck.no_op {
        return Ok(precheck);
    }

    // Consume fail-closed BEFORE committing SQLite so an unwritable approvals dir cannot commit
    // a privileged write while leaving the token unconsumed on disk.
    if let Some(v) = verified {
        let mut approvals = approval_store.lock().map_err(|_| CtlError::LockPoisoned)?;
        approvals.consume(v)?;
    }

    if is_import_batch {
        cfg.import_batch(
            req.entries,
            req.actor_id,
            req.origin_client_id,
            req.expected_rev,
            req.batch_id,
            req.tag,
        )
        .map_err(config_err_to_ctl)
    } else {
        cfg.set_batch(req).map_err(config_err_to_ctl)
    }
}

/// Executes a `config.*` request against `handles.store` without requiring a `MicrokernelHub` lock,
/// keeping `config_rev` synchronized for lock-free `hello_snapshot()` / `health_snapshot()`.
fn execute_config_request(
    handles: &ConfigHandles,
    caller: ConfigCallerCtx<'_>,
    method: &str,
    params: Map<String, Value>,
) -> Result<(Map<String, Value>, Option<ConfigWriteOutcome>), CtlError> {
    let ConfigCallerCtx {
        role,
        service_id,
        caller_pid,
        client_id,
    } = caller;
    let store = &handles.store;
    let config_rev = &handles.config_rev;
    let approval_store = &handles.approval_store;
    if method == "config.set" {
        let parsed: ConfigSetParams = parse_params(params, method)?;
        parsed.validate()?;
        let entries = if !parsed.entries.is_empty() {
            parsed.entries
        } else if let Some(patch) = parsed.patch.or(parsed.config) {
            patch
                .into_iter()
                .map(|(key, value)| ConfigSetEntry {
                    key,
                    value,
                    extra: Map::new(),
                })
                .collect()
        } else {
            return Err(CtlError::InvalidParams(
                "config.set requires entries, patch, or config".into(),
            ));
        };
        // PROG-064: enforce non-empty batch and product write-scope checks BEFORE reserving
        // an entry in the shared hub `IdempotencyTable` so unauthorized products cannot evict
        // legitimate client entries.
        if entries.is_empty() {
            return Err(CtlError::InvalidParams(
                "config.set requires at least one entry".into(),
            ));
        }
        for entry in &entries {
            validate_product_write_scope(role, service_id, None, Some(&entry.key))?;
        }

        let mut idem_guard = if let Some(ref ik) = parsed.idempotency_key {
            let caller_identity = CallerIdentity {
                pid: Some(caller_pid),
                service_id: service_id.map(str::to_owned),
                role: Some(role),
            };
            let args_map = canonical_config_set_idempotency_args(
                &entries,
                parsed.expected_rev,
                parsed.batch_id.as_deref(),
                parsed.dry_run,
            );
            let now_ms = handles.clock.now_ms();
            let decision = {
                let mut table = handles
                    .idempotency
                    .lock()
                    .map_err(|_| CtlError::LockPoisoned)?;
                table.begin(&caller_identity, "config.set", ik, &args_map, now_ms)
            };
            match decision {
                IdempotencyDecision::ReplayOk(cached) => return Ok((cached, None)),
                IdempotencyDecision::ReplayErr(err)
                | IdempotencyDecision::InFlight(err)
                | IdempotencyDecision::Conflict(err) => return Err(CtlError::Remote(err)),
                IdempotencyDecision::Execute(reservation) => Some(IdempotencyAbortGuard::new(
                    Arc::clone(&handles.idempotency),
                    Some(reservation),
                )),
            }
        } else {
            None
        };

        let actor_id = service_id.unwrap_or(client_id).to_owned();
        let origin_client_id = parsed.client_id.or_else(|| Some(client_id.to_owned()));
        let exec_res: Result<(Map<String, Value>, Option<ConfigWriteOutcome>), CtlError> = (|| {
            let mut cfg = store.lock().map_err(|_| CtlError::LockPoisoned)?;
            let outcome = apply_gated_config_entries(
                &mut cfg,
                approval_store,
                caller,
                ConfigWriteRequest {
                    entries,
                    actor_id,
                    origin_client_id,
                    expected_rev: parsed.expected_rev,
                    batch_id: parsed.batch_id,
                    tag: None,
                    dry_run: parsed.dry_run,
                },
                false,
                parsed.approval_token.as_deref(),
            )?;
            config_rev.store(outcome.config_rev, Ordering::Release);
            let out = config_outcome_to_map(&outcome)?;
            Ok((out, Some(outcome)))
        })();
        if let Some(ref mut guard) = idem_guard {
            let finish_ms = handles.clock.now_ms();
            match &exec_res {
                Ok((out, _)) => guard.complete_ok(out.clone(), finish_ms),
                Err(err) => guard.complete_err(err.to_error_object(), finish_ms),
            }
        }
        return exec_res;
    }

    let mut cfg = store.lock().map_err(|_| CtlError::LockPoisoned)?;
    match method {
        "config.schema" => {
            let fields: Vec<_> = cfg.schema().fields().values().cloned().collect();
            let mut out = Map::new();
            out.insert(
                "fields".into(),
                serde_json::to_value(&fields)
                    .map_err(|e| CtlError::InvalidFrame(format!("serialize config.schema: {e}")))?,
            );
            Ok((out, None))
        }
        "config.get" => {
            let parsed: ConfigGetWireParams = parse_params(params, method)?;
            let rev = cfg.current_rev().map_err(config_err_to_ctl)?;
            config_rev.store(rev, Ordering::Release);
            let mut out = Map::new();
            out.insert("config_rev".into(), Value::from(rev));
            if let Some(ref file) = parsed.file {
                out.insert("file".into(), Value::String(file.clone()));
            }
            if let Some(ref key) = parsed.key {
                let snap = cfg.get(key).map_err(config_err_to_ctl)?;
                out.insert("key".into(), Value::String(key.clone()));
                out.insert(
                    "value".into(),
                    snap.as_ref().map_or(Value::Null, |s| s.value.clone()),
                );
                out.insert("found".into(), Value::Bool(snap.is_some()));
            } else {
                let all = cfg.get_all().map_err(config_err_to_ctl)?;
                let map: Map<String, Value> = all.into_iter().collect();
                out.insert("config".into(), Value::Object(map));
            }
            Ok((out, None))
        }
        "config.reload" => {
            let lkg = cfg.write_lkg().map_err(config_err_to_ctl)?;
            let rev = cfg.current_rev().map_err(config_err_to_ctl)?;
            config_rev.store(rev, Ordering::Release);
            let mut out = Map::new();
            out.insert("config_rev".into(), Value::from(rev));
            out.insert(
                "lkg_filename".into(),
                Value::String(
                    lkg.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("owo.db.lkg")
                        .to_owned(),
                ),
            );
            Ok((out, None))
        }
        "config.export" => {
            let exported = cfg.export_non_secret().map_err(config_err_to_ctl)?;
            let rev = cfg.current_rev().map_err(config_err_to_ctl)?;
            config_rev.store(rev, Ordering::Release);
            let mut out = Map::new();
            out.insert("config_rev".into(), Value::from(rev));
            out.insert(
                "config".into(),
                Value::Object(exported.into_iter().collect()),
            );
            Ok((out, None))
        }
        "config.import_batch" => {
            let parsed: ConfigImportBatchWireParams = parse_params(params, method)?;
            let actor_id = service_id.unwrap_or(client_id).to_owned();
            let outcome = apply_gated_config_entries(
                &mut cfg,
                approval_store,
                caller,
                ConfigWriteRequest {
                    entries: parsed.entries,
                    actor_id,
                    origin_client_id: Some(client_id.to_owned()),
                    expected_rev: parsed.expected_rev,
                    batch_id: parsed.batch_id,
                    tag: parsed.tag,
                    dry_run: parsed.dry_run,
                },
                true,
                parsed.approval_token.as_deref(),
            )?;
            config_rev.store(outcome.config_rev, Ordering::Release);
            let out = config_outcome_to_map(&outcome)?;
            Ok((out, Some(outcome)))
        }
        "config.history" => {
            let rows = cfg
                .history(&ConfigHistoryFilter::default())
                .map_err(config_err_to_ctl)?;
            let mut out = Map::new();
            out.insert(
                "rows".into(),
                serde_json::to_value(&rows)
                    .map_err(|e| CtlError::InvalidFrame(format!("serialize history: {e}")))?,
            );
            Ok((out, None))
        }
        "config.tag" => {
            forbid_product_global_config(role, method)?;
            let parsed: ConfigTagWireParams = parse_params(params, method)?;
            let rev = cfg
                .tag_rev(parsed.rev, &parsed.tag)
                .map_err(config_err_to_ctl)?;
            let mut out = Map::new();
            out.insert("rev".into(), Value::from(rev));
            out.insert("tag".into(), Value::String(parsed.tag));
            Ok((out, None))
        }
        "config.undo" => {
            forbid_product_global_config(role, method)?;
            let parsed: ConfigUndoWireParams = parse_params(params, method)?;
            let rows = cfg
                .history(&ConfigHistoryFilter::default())
                .map_err(config_err_to_ctl)?;
            let latest_rev = cfg.current_rev().map_err(config_err_to_ctl)?;
            let touches_privileged = if let Some(rev) = parsed.rev {
                rows.iter()
                    .any(|r| r.rev == rev && cfg.schema().key_requires_approval(&r.key))
            } else if let Some(ref bid) = parsed.batch_id {
                rows.iter().any(|r| {
                    r.batch_id == *bid && cfg.schema().key_requires_approval(&r.key)
                })
            } else if let Some(ref target_actor) = parsed.actor_id {
                let actor_rev = rows
                    .iter()
                    .filter(|r| r.actor_id == *target_actor)
                    .map(|r| r.rev)
                    .max();
                actor_rev.is_some_and(|ar| {
                    rows.iter()
                        .any(|r| r.rev == ar && cfg.schema().key_requires_approval(&r.key))
                })
            } else {
                rows.iter()
                    .any(|r| r.rev == latest_rev && cfg.schema().key_requires_approval(&r.key))
            };
            let verified = if touches_privileged {
                let mut bind_args = Map::new();
                if let Some(rev) = parsed.rev {
                    bind_args.insert("rev".into(), Value::from(rev));
                }
                if let Some(ref bid) = parsed.batch_id {
                    bind_args.insert("batch_id".into(), Value::String(bid.clone()));
                }
                if let Some(ref a) = parsed.actor_id {
                    bind_args.insert("actor_id".into(), Value::String(a.clone()));
                }
                let digest = canonical_args_digest(&bind_args);
                let mut approvals = approval_store.lock().map_err(|_| CtlError::LockPoisoned)?;
                approvals.verify_or_challenge(&ApprovalCheckRequest {
                    caller_role: role,
                    caller_service_id: service_id,
                    caller_pid,
                    target_service: "config",
                    action_or_keys: "undo",
                    canonical_args_digest: &digest,
                    approval_token: parsed.approval_token.as_deref(),
                    required: true,
                    now_unix_ms: now_unix_ms(),
                })?
            } else {
                None
            };
            if let Some(v) = verified {
                let mut approvals = approval_store.lock().map_err(|_| CtlError::LockPoisoned)?;
                approvals.consume(v)?;
            }
            let actor = service_id.unwrap_or(client_id).to_owned();
            let origin = Some(client_id.to_owned());
            let outcome = if let Some(rev) = parsed.rev {
                cfg.undo_rev(rev, &actor, origin)
            } else if let Some(ref bid) = parsed.batch_id {
                cfg.undo_batch(bid, &actor, origin)
            } else if let Some(ref target_actor) = parsed.actor_id {
                cfg.undo_last_by_actor(target_actor, &actor, origin)
            } else {
                cfg.undo_rev(latest_rev, &actor, origin)
            }
            .map_err(config_err_to_ctl)?;
            config_rev.store(outcome.config_rev, Ordering::Release);
            let out = config_outcome_to_map(&outcome)?;
            Ok((out, Some(outcome)))
        }
        "config.rollback" => {
            forbid_product_global_config(role, method)?;
            let parsed: ConfigRollbackWireParams = parse_params(params, method)?;
            let rows = cfg
                .history(&ConfigHistoryFilter::default())
                .map_err(config_err_to_ctl)?;
            let touches_privileged = if let Some(rev) = parsed.rev {
                rows.iter()
                    .any(|r| r.rev > rev && cfg.schema().key_requires_approval(&r.key))
            } else if parsed.tag.is_some() {
                rows.iter()
                    .any(|r| cfg.schema().key_requires_approval(&r.key))
            } else {
                false
            };
            let verified = if touches_privileged {
                let mut bind_args = Map::new();
                if let Some(rev) = parsed.rev {
                    bind_args.insert("rev".into(), Value::from(rev));
                }
                if let Some(ref tag) = parsed.tag {
                    bind_args.insert("tag".into(), Value::String(tag.clone()));
                }
                let digest = canonical_args_digest(&bind_args);
                let mut approvals = approval_store.lock().map_err(|_| CtlError::LockPoisoned)?;
                approvals.verify_or_challenge(&ApprovalCheckRequest {
                    caller_role: role,
                    caller_service_id: service_id,
                    caller_pid,
                    target_service: "config",
                    action_or_keys: "rollback",
                    canonical_args_digest: &digest,
                    approval_token: parsed.approval_token.as_deref(),
                    required: true,
                    now_unix_ms: now_unix_ms(),
                })?
            } else {
                None
            };
            let actor = service_id.unwrap_or(client_id).to_owned();
            let origin = Some(client_id.to_owned());
            let outcome = if let Some(ref tag) = parsed.tag {
                cfg.rollback_to_tag(tag, &actor, origin)
            } else if let Some(rev) = parsed.rev {
                cfg.rollback_to_rev(rev, &actor, origin)
            } else {
                return Err(CtlError::InvalidParams(
                    "config.rollback requires 'rev' or 'tag'".into(),
                ));
            }
            .map_err(config_err_to_ctl)?;
            if let Some(v) = verified {
                let mut approvals = approval_store.lock().map_err(|_| CtlError::LockPoisoned)?;
                approvals.consume(v)?;
            }
            config_rev.store(outcome.config_rev, Ordering::Release);
            let out = config_outcome_to_map(&outcome)?;
            Ok((out, Some(outcome)))
        }
        "config.workspace_set" => {
            forbid_product_global_config(role, method)?;
            let parsed: ConfigWorkspaceSetWireParams = parse_params(params, method)?;
            let rec = cfg
                .upsert_workspace(
                    &parsed.host_id,
                    &parsed.workspace_id,
                    &parsed.local_root_path,
                )
                .map_err(config_err_to_ctl)?;
            let out = to_result_map(&rec)?;
            Ok((out, None))
        }
        "config.workspace_list" => {
            let parsed: ConfigWorkspaceListWireParams = parse_params(params, method)?;
            let workspaces = cfg
                .list_workspaces(parsed.host_id.as_deref())
                .map_err(config_err_to_ctl)?;
            let mut out = Map::new();
            out.insert(
                "workspaces".into(),
                serde_json::to_value(&workspaces).map_err(|e| {
                    CtlError::InvalidFrame(format!("serialize config.workspace_list: {e}"))
                })?,
            );
            Ok((out, None))
        }
        "config.workspace_resolve" => {
            let parsed: ConfigWorkspaceResolveWireParams = parse_params(params, method)?;
            let resolved = cfg
                .resolve_workspace_uri(&parsed.uri)
                .map_err(config_err_to_ctl)?;
            let mut out = Map::new();
            out.insert("host_id".into(), Value::String(resolved.uri.host_id));
            out.insert(
                "workspace_id".into(),
                Value::String(resolved.uri.workspace_id),
            );
            if let Some(rel) = resolved.uri.rel_path {
                out.insert("rel_path".into(), Value::String(rel));
            }
            out.insert(
                "local_root_path".into(),
                Value::String(resolved.local_root_path),
            );
            out.insert(
                "resolved_path".into(),
                Value::String(resolved.resolved_path.display().to_string()),
            );
            Ok((out, None))
        }
        other => Err(CtlError::stream(
            ErrorCode::MethodNotFound,
            format!("unsupported config method '{other}'"),
        )),
    }
}

/// Fixed bounded blocking worker pool size for `owod` (`owod-worker-0..3`).
pub const WORKER_POOL_THREADS: usize = 4;

/// Maximum queued blocking worker jobs before failing fast with `TooManyInflight`.
const WORKER_QUEUE_CAPACITY: usize = 256;

/// Normative slow-consumer write deadline (`2s`).
const SLOW_CONSUMER_WRITE_DEADLINE_MS: u64 = 2_000;

/// Per-peer outbound byte cap (`8 MiB`) to prevent a stalled subscriber from exhausting memory.
const MAX_OUTBOUND_QUEUE_BYTES: usize = 8 * 1024 * 1024;

/// Maximum bytes drained from one peer socket per reactor turn (`266_240` B = full `MAX_FRAME_BYTES` MTU + 4 KiB headroom).
const MAX_READ_BYTES_PER_TURN: usize = MAX_FRAME_BYTES + 4_096;

/// Per-syscall read buffer chunk size (`64 KiB`) used when draining peer sockets.
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// Bounded best-effort flush window for `hub.draining` during graceful shutdown.
const DRAIN_FLUSH_BUDGET: Duration = Duration::from_millis(50);

enum WorkerJob {
    ComponentRescan {
        peer_token: usize,
        req_id: u64,
        roots: Vec<ComponentScanRoot>,
    },
    ColdStartLaunch {
        service_id: String,
        spec: ComponentLaunchSpec,
        launcher: Arc<dyn ComponentLauncher>,
        socket_path: Option<PathBuf>,
    },
    StopComponent {
        peer_token: usize,
        req_id: u64,
        service_id: String,
        spec: Option<ComponentLaunchSpec>,
        running_pid: Option<i32>,
        was_running: bool,
        launcher: Arc<dyn ComponentLauncher>,
    },
    LogQuery {
        peer_token: usize,
        req_id: u64,
        log_store: Arc<LogStore>,
        filter: LogQueryFilter,
    },
    ConfigRpc {
        peer_token: usize,
        req_id: u64,
        session_id: String,
        handles: ConfigHandles,
        role: PeerRole,
        service_id: Option<String>,
        caller_pid: i32,
        client_id: String,
        method: String,
        params: Map<String, Value>,
    },
}

enum WorkerCompletion {
    ComponentRescan {
        peer_token: usize,
        req_id: u64,
        result: Result<BTreeMap<String, DiscoveredComponent>, CtlError>,
    },
    ColdStartLaunched {
        service_id: String,
        result: Result<LaunchOutcome, LaunchFailure>,
    },
    ComponentStopped {
        peer_token: usize,
        req_id: u64,
        service_id: String,
        was_running: bool,
        result: Result<String, LaunchFailure>,
    },
    RpcResult {
        peer_token: usize,
        req_id: u64,
        result: Result<Map<String, Value>, CtlError>,
        config_changed: Option<Box<ConfigWriteOutcome>>,
        start_buddy_for_enabled: bool,
        journal: Option<Box<RpcJournalEntry>>,
    },
}

struct WorkerQueue {
    jobs: VecDeque<WorkerJob>,
    closed: bool,
}

struct WorkerShared {
    queue: Mutex<WorkerQueue>,
    cv: Condvar,
    completions: Mutex<VecDeque<WorkerCompletion>>,
    completed_count: Arc<AtomicU64>,
    waker: ReactorWaker,
}

/// Bounded 4-thread blocking worker pool (`owod-worker-0..3`) sleeping via `Condvar` at `0.0%`
/// idle CPU and posting completions back to the reactor via [`ReactorWaker`].
struct WorkerPool {
    shared: Arc<WorkerShared>,
    handles: Vec<JoinHandle<()>>,
}

impl WorkerPool {
    fn start(waker: ReactorWaker) -> Result<Self, CtlError> {
        let shared = Arc::new(WorkerShared {
            queue: Mutex::new(WorkerQueue {
                jobs: VecDeque::with_capacity(64),
                closed: false,
            }),
            cv: Condvar::new(),
            completions: Mutex::new(VecDeque::with_capacity(64)),
            completed_count: Arc::new(AtomicU64::new(0)),
            waker,
        });

        let mut handles = Vec::with_capacity(WORKER_POOL_THREADS);
        for idx in 0..WORKER_POOL_THREADS {
            let worker_shared = Arc::clone(&shared);
            match thread::Builder::new()
                .name(format!("owod-worker-{idx}"))
                .spawn(move || {
                    if let Err(err) =
                        owo_ctl::set_current_thread_qos(owo_ctl::ThreadQos::UserInitiated)
                    {
                        eprintln!(
                            "owod: failed to set UserInitiated QoS on owod-worker-{idx}: {err}"
                        );
                    }
                    run_worker_loop(&worker_shared);
                }) {
                Ok(handle) => handles.push(handle),
                Err(err) => {
                    if let Ok(mut q) = shared.queue.lock() {
                        q.closed = true;
                        shared.cv.notify_all();
                    }
                    for h in handles {
                        let _ = h.join();
                    }
                    return Err(CtlError::io(format!("spawn owod-worker-{idx}"), err));
                }
            }
        }

        Ok(Self { shared, handles })
    }

    fn try_submit(&self, job: WorkerJob) -> Result<(), CtlError> {
        let mut q = self
            .shared
            .queue
            .lock()
            .map_err(|_| CtlError::LockPoisoned)?;
        if q.closed {
            return Err(CtlError::stream(
                ErrorCode::Unavailable,
                "owod worker pool is shutting down",
            ));
        }
        if q.jobs.len() >= WORKER_QUEUE_CAPACITY {
            return Err(CtlError::stream(
                ErrorCode::TooManyInflight,
                format!("owod blocking worker queue full ({WORKER_QUEUE_CAPACITY})"),
            ));
        }
        q.jobs.push_back(job);
        self.shared.cv.notify_one();
        Ok(())
    }

    fn drain_completions(&self, out: &mut Vec<WorkerCompletion>) {
        if let Ok(mut q) = self.shared.completions.lock() {
            out.extend(q.drain(..));
        }
    }

    fn completed_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.shared.completed_count)
    }

    fn shutdown(&mut self) {
        if let Ok(mut q) = self.shared.queue.lock() {
            q.closed = true;
            q.jobs.clear();
            self.shared.cv.notify_all();
        }
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

fn run_worker_loop(shared: &WorkerShared) {
    loop {
        let job = {
            let Ok(mut guard) = shared.queue.lock() else {
                return;
            };
            while guard.jobs.is_empty() && !guard.closed {
                match shared.cv.wait(guard) {
                    Ok(next) => guard = next,
                    Err(_) => return,
                }
            }
            if guard.closed && guard.jobs.is_empty() {
                return;
            }
            guard.jobs.pop_front()
        };

        let Some(job) = job else {
            continue;
        };

        let completion = execute_worker_job(job);
        if let Ok(mut out) = shared.completions.lock() {
            out.push_back(completion);
        }
        shared.completed_count.fetch_add(1, Ordering::Release);
        shared.waker.wake();
    }
}

fn execute_worker_job(job: WorkerJob) -> WorkerCompletion {
    match job {
        WorkerJob::ComponentRescan {
            peer_token,
            req_id,
            roots,
        } => {
            let result = ServiceRegistry::scan_component_roots(&roots);
            WorkerCompletion::ComponentRescan {
                peer_token,
                req_id,
                result,
            }
        }
        WorkerJob::ColdStartLaunch {
            service_id,
            spec,
            launcher,
            socket_path,
        } => {
            let result = launcher.start_component(&service_id, &spec, socket_path.as_deref());
            WorkerCompletion::ColdStartLaunched { service_id, result }
        }
        WorkerJob::StopComponent {
            peer_token,
            req_id,
            service_id,
            spec,
            running_pid,
            was_running,
            launcher,
        } => {
            let result = launcher.stop_component(&service_id, spec.as_ref(), running_pid);
            WorkerCompletion::ComponentStopped {
                peer_token,
                req_id,
                service_id,
                was_running,
                result,
            }
        }
        WorkerJob::LogQuery {
            peer_token,
            req_id,
            log_store,
            filter,
        } => {
            let result = log_store
                .flush()
                .and_then(|()| log_store.query(&filter))
                .map_err(log_err_to_ctl)
                .and_then(|records| {
                    let mut out = Map::new();
                    out.insert(
                        "records".into(),
                        serde_json::to_value(&records).map_err(|e| {
                            CtlError::InvalidFrame(format!("serialize log records: {e}"))
                        })?,
                    );
                    Ok(out)
                });
            WorkerCompletion::RpcResult {
                peer_token,
                req_id,
                result,
                config_changed: None,
                start_buddy_for_enabled: false,
                journal: None,
            }
        }
        WorkerJob::ConfigRpc {
            peer_token,
            req_id,
            session_id,
            handles,
            role,
            service_id,
            caller_pid,
            client_id,
            method,
            params,
        } => {
            let journal_params = is_journaled_config_mutation(&method).then(|| params.clone());
            match execute_config_request(
                &handles,
                ConfigCallerCtx {
                    role,
                    service_id: service_id.as_deref(),
                    caller_pid,
                    client_id: &client_id,
                },
                &method,
                params,
            ) {
                Ok((out, changed)) => {
                    let start_buddy_for_enabled = changed
                        .as_ref()
                        .is_some_and(|o| !o.dry_run && !o.no_op && !o.changed_keys.is_empty());
                    let journal = if changed.as_ref().is_some_and(|o| !o.dry_run) {
                        journal_params.map(|raw_params| {
                            Box::new(RpcJournalEntry {
                                session_id,
                                actor: service_id.unwrap_or(client_id),
                                method,
                                params: raw_params,
                            })
                        })
                    } else {
                        None
                    };
                    WorkerCompletion::RpcResult {
                        peer_token,
                        req_id,
                        result: Ok(out),
                        config_changed: changed.map(Box::new),
                        start_buddy_for_enabled,
                        journal,
                    }
                }
                Err(err) => WorkerCompletion::RpcResult {
                    peer_token,
                    req_id,
                    result: Err(err),
                    config_changed: None,
                    start_buddy_for_enabled: false,
                    journal: None,
                },
            }
        }
    }
}

/// Non-blocking waiter stored on the target service's reactor peer state so mutual/concurrent
/// `service.call`s between two services never block or deadlock.
struct PendingForward {
    caller_token: usize,
    caller_req_id: u64,
    target_service_id: String,
    deadline_mono_ms: u64,
}

struct ForwardedCallHandle {
    target_token: usize,
    target_req_id: u64,
}

/// Non-blocking state while awaiting the caller's single `SCM_RIGHTS` `O_RDONLY` regular-file FD
/// immediately following a `stream.open` (`transport: "fd", fd_kind: "blob"`) request.
struct PendingBlobHandoff {
    req_id: u64,
    stream_id: u32,
    target_token: usize,
    purpose: String,
    extra: Map<String, Value>,
    res_map: Map<String, Value>,
    deadline_mono_ms: u64,
}

enum PendingBlobStatus {
    Waiting,
    Completed,
}

enum OutboundItem {
    Bytes { data: Vec<u8>, offset: usize },
    FdHandoff { tag: [u8; 4], fd: OwnedFd },
}

struct ActivePeer {
    ctx: SessionContext,
    max_frame_bytes: usize,
    next_even_id: u64,
    inflight: InflightTracker,
    pending: HashMap<u64, PendingForward>,
    forwarded_calls: HashMap<u64, ForwardedCallHandle>,
    pending_blob: Option<PendingBlobHandoff>,
    registered_service: Option<String>,
}

impl ActivePeer {
    fn alloc_even_id(&mut self) -> u64 {
        let id = self.next_even_id;
        self.next_even_id = self.next_even_id.saturating_add(2);
        id
    }
}

enum PeerPhase {
    Handshaking {
        peer: VerifiedPeer,
        deadline_mono_ms: u64,
        buf: Vec<u8>,
    },
    Active(Box<ActivePeer>),
}

struct PeerState {
    seq_num: u64,
    session_id: String,
    stream: UnixStream,
    decoder: FrameDecoder,
    outbound: VecDeque<OutboundItem>,
    outbound_bytes: usize,
    write_armed: bool,
    write_blocked_since_ms: Option<u64>,
    close_after_flush: bool,
    phase: PeerPhase,
}

impl PeerState {
    fn max_frame_bytes(&self) -> usize {
        match &self.phase {
            PeerPhase::Handshaking { .. } => MAX_FRAME_BYTES,
            PeerPhase::Active(active) => active.max_frame_bytes,
        }
    }

    /// Remaining byte headroom before `FrameDecoder::push` hits its `2 * (4 + max_frame_bytes)`
    /// hard cap, keeping pipelined small-MTU peers from triggering spurious `FrameTooLarge` errors.
    fn decoder_read_room(&self) -> usize {
        match &self.phase {
            PeerPhase::Handshaking { .. } => READ_CHUNK_BYTES,
            PeerPhase::Active(active) => {
                let hard_cap = FRAME_HEADER_LEN
                    .saturating_add(active.max_frame_bytes)
                    .saturating_mul(2);
                hard_cap.saturating_sub(self.decoder.buffered_len()).max(1)
            }
        }
    }
}

enum ReactorCommand {
    DrainAndStop {
        notify: Envelope,
        ack: mpsc::SyncSender<()>,
    },
    Stop,
    Wake,
}

struct ReactorControl {
    shutdown: AtomicBool,
    commands: Mutex<VecDeque<ReactorCommand>>,
    waker: ReactorWaker,
    wakeup_count: AtomicU64,
    worker_completed: Arc<AtomicU64>,
}

/// Live `AF_UNIX` microkernel daemon server driven by a single-threaded persistent `kqueue`
/// reactor (`EVFILT_READ` + `EVFILT_USER` + on-demand `EVFILT_TIMER`) and a bounded 4-thread
/// blocking worker pool (`owod-worker-0..3`) for `0.0%` idle CPU.
pub struct HubServer {
    hub: Option<Arc<Mutex<MicrokernelHub>>>,
    control: Arc<ReactorControl>,
    launchd_managed: bool,
    reactor_thread: Option<JoinHandle<()>>,
}

impl HubServer {
    /// Returns a cloned handle to the underlying [`MicrokernelHub`] mutex (used by `owod`
    /// daemon housekeeping such as draining debug metrics into `owo-log.db`).
    ///
    /// Returns `None` after [`Self::stop`], which releases the hub and its SQLite writer flocks.
    #[must_use]
    pub fn hub_handle(&self) -> Option<Arc<Mutex<MicrokernelHub>>> {
        self.hub.as_ref().map(Arc::clone)
    }

    /// Returns the fixed size of the bounded blocking worker pool (`4`).
    #[must_use]
    pub const fn worker_pool_size(&self) -> usize {
        WORKER_POOL_THREADS
    }

    /// Returns the cumulative number of `kevent`/`poll` reactor wakeups observed since startup.
    #[must_use]
    pub fn reactor_wakeup_count(&self) -> u64 {
        self.control.wakeup_count.load(Ordering::Acquire)
    }

    /// Returns the cumulative number of blocking jobs completed by the 4-thread worker pool.
    #[must_use]
    pub fn worker_completed_count(&self) -> u64 {
        self.control.worker_completed.load(Ordering::Acquire)
    }

    /// Wakes the reactor immediately (e.g., after external housekeeping writes to `hub_handle()`).
    pub fn wake(&self) {
        if let Ok(mut cmds) = self.control.commands.lock() {
            cmds.push_back(ReactorCommand::Wake);
        }
        self.control.waker.wake();
    }

    fn listener_peer_auth_policy(hub: &MicrokernelHub) -> PeerAuthPolicy {
        if hub.config.server.enforce_team_id_for_owo {
            PeerAuthPolicy {
                verify_code_signing: true,
                required_team_id: hub.config.server.required_team_id.clone(),
                ..PeerAuthPolicy::default()
            }
        } else {
            PeerAuthPolicy::default()
        }
    }

    /// Binds a new `0600` `AF_UNIX` listener at `socket_path` and starts serving `hub`.
    pub fn bind(socket_path: &Path, hub: MicrokernelHub) -> Result<Self, CtlError> {
        let policy = Self::listener_peer_auth_policy(&hub);
        let listener = CtlUnixListener::bind_with_policy(socket_path, policy)?;
        Self::start_with_listener(listener, hub)
    }

    /// Adopts a `launchd`-handed-off listening `AF_UNIX` FD via `CtlUnixListener::from_launchd_fd`
    /// so `owod.sock` is preserved on disk across graceful `hub.draining` handoffs.
    pub fn from_launchd_fd(
        fd: OwnedFd,
        socket_path: &Path,
        hub: MicrokernelHub,
    ) -> Result<Self, CtlError> {
        let policy = Self::listener_peer_auth_policy(&hub);
        let listener = CtlUnixListener::from_launchd_fd_with_policy(fd, socket_path, policy)?;
        Self::start_with_listener(listener, hub)
    }

    /// Starts serving `hub` on an already-bound or already-adopted [`CtlUnixListener`].
    ///
    /// Useful in `main.rs` so `--launchd-fd` is adopted and verified BEFORE opening SQLite/kqueue
    /// descriptors (avoiding FD number aliasing if `--launchd-fd` was invalid).
    pub fn start_with_listener(
        listener: CtlUnixListener,
        mut hub: MicrokernelHub,
    ) -> Result<Self, CtlError> {
        listener.set_nonblocking(true)?;
        hub.enforce_live_pid_watch = true;
        hub.socket_path = Some(listener.path().to_path_buf());
        hub.arm_supervisor_on_boot();
        let launchd_managed = listener.is_launchd_managed();
        let proc_watcher_fd = hub.proc_watcher_fd();

        let (reactor, waker) = Reactor::new(listener.as_raw_fd(), proc_watcher_fd)?;
        let worker_pool = WorkerPool::start(waker.clone())?;
        let worker_completed = worker_pool.completed_counter();

        let hub = Arc::new(Mutex::new(hub));
        let control = Arc::new(ReactorControl {
            shutdown: AtomicBool::new(false),
            commands: Mutex::new(VecDeque::new()),
            waker,
            wakeup_count: AtomicU64::new(0),
            worker_completed,
        });

        let hub_clone = Arc::clone(&hub);
        let control_clone = Arc::clone(&control);
        let reactor_thread = thread::Builder::new()
            .name("owod-reactor".to_owned())
            .spawn(move || {
                if let Err(err) =
                    owo_ctl::set_current_thread_qos(owo_ctl::ThreadQos::UserInteractive)
                {
                    eprintln!("owod: failed to set UserInteractive QoS on owod-reactor: {err}");
                }
                let mut runtime = ReactorRuntime {
                    listener,
                    reactor,
                    hub: hub_clone,
                    control: control_clone,
                    worker_pool,
                    peers: HashMap::new(),
                    session_to_token: HashMap::new(),
                    inflight_cold_starts: HashMap::new(),
                    next_seq: 1,
                    next_token: TOKEN_PEER_BASE,
                };
                runtime.run();
                runtime.shutdown();
            })
            .map_err(|err| CtlError::io("spawn owod-reactor thread", err))?;

        Ok(Self {
            hub: Some(hub),
            control,
            launchd_managed,
            reactor_thread: Some(reactor_thread),
        })
    }

    /// Returns `true` when adopting a `launchd` bound FD (preserving `owod.sock` on drop).
    #[must_use]
    pub const fn is_launchd_managed(&self) -> bool {
        self.launchd_managed
    }

    /// Broadcasts `hub.draining` to every connected peer and initiates graceful shutdown.
    ///
    /// Automatically chooses [`HubHandoffMode::LaunchdFd`] when `is_launchd_managed()` is true
    /// (leaving `owod.sock` intact on disk for the successor daemon) and
    /// [`HubHandoffMode::SelfBound`] otherwise.
    pub fn drain_and_stop(
        &mut self,
        target_version: String,
        reason: HubDrainingReason,
        deadline_ms: u64,
        reconnect_after_ms: u64,
    ) -> Result<HubDrainingParams, CtlError> {
        let mode = if self.launchd_managed {
            HubHandoffMode::LaunchdFd
        } else {
            HubHandoffMode::SelfBound
        };
        let params = {
            let hub = self.hub.as_ref().ok_or(CtlError::LockPoisoned)?;
            let mut guard = hub.lock().map_err(|_| CtlError::LockPoisoned)?;
            guard.initiate_drain(
                target_version,
                reason,
                deadline_ms,
                reconnect_after_ms,
                mode,
            )?
        };
        let map = to_result_map(&params)?;
        let notify = Envelope::Notify {
            method: "hub.draining".to_owned(),
            seq: params.seq,
            ts_ms: Some(now_unix_ms()),
            params: map,
        };

        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if let Ok(mut cmds) = self.control.commands.lock() {
            cmds.push_back(ReactorCommand::DrainAndStop {
                notify,
                ack: ack_tx,
            });
        }
        self.control.waker.wake();
        let _ = ack_rx.recv_timeout(Duration::from_secs(2));
        self.stop();
        Ok(params)
    }

    /// Stops the reactor and joins the reactor and bounded 4-thread worker pool cleanly.
    ///
    /// A stopped server is no longer the `owo.db` / `owo-log.db` writer; dropping the hub
    /// releases those flocks so an in-process restart can acquire them.
    pub fn stop(&mut self) {
        self.control.shutdown.store(true, Ordering::Release);
        if let Ok(mut cmds) = self.control.commands.lock() {
            cmds.push_back(ReactorCommand::Stop);
        }
        self.control.waker.wake();
        if let Some(handle) = self.reactor_thread.take() {
            let _ = handle.join();
        }
        self.hub = None;
    }
}

impl Drop for HubServer {
    fn drop(&mut self) {
        self.stop();
    }
}

enum ColdStartWaiterKind {
    ServiceCall { params_raw: Box<RawValue> },
    ServiceStart,
    StreamOpen { raw_params: String },
}

struct ColdStartWaiter {
    caller_token: usize,
    caller_req_id: u64,
    deadline_mono_ms: u64,
    kind: ColdStartWaiterKind,
}

struct InflightColdStart {
    deadline_mono_ms: u64,
    timeout_budget_ms: u64,
    launch_detail: Option<String>,
    recovery_cmd: String,
    waiters: Vec<ColdStartWaiter>,
    supervisor_initiated: bool,
}

struct ReactorRuntime {
    listener: CtlUnixListener,
    reactor: Reactor,
    hub: Arc<Mutex<MicrokernelHub>>,
    control: Arc<ReactorControl>,
    worker_pool: WorkerPool,
    peers: HashMap<usize, PeerState>,
    session_to_token: HashMap<String, usize>,
    inflight_cold_starts: HashMap<String, InflightColdStart>,
    next_seq: u64,
    next_token: usize,
}

impl ReactorRuntime {
    fn run(&mut self) {
        let mut events = Vec::with_capacity(64);
        let mut completions = Vec::with_capacity(32);
        let mut read_buf = vec![0u8; READ_CHUNK_BYTES];

        while !self.control.shutdown.load(Ordering::Acquire) {
            if self.process_commands() {
                break;
            }
            self.process_worker_completions(&mut completions);

            let timeout = self.compute_next_timeout_and_sweep();
            match self.reactor.wait(timeout, &mut events) {
                Ok(n) => {
                    if n > 0 {
                        self.control.wakeup_count.fetch_add(1, Ordering::Release);
                    }
                }
                Err(_) => break,
            }

            let mut need_timer_sweep = false;
            let mut need_proc_sweep = false;
            let mut need_wake_drain = false;

            for &ev in &events {
                match ev {
                    ReactorEvent::Wake => {
                        need_wake_drain = true;
                    }
                    ReactorEvent::ListenerReadable => {
                        self.accept_pending_peers();
                    }
                    ReactorEvent::ProcWatcherReadable => {
                        need_proc_sweep = true;
                    }
                    ReactorEvent::TimerExpired => {
                        need_timer_sweep = true;
                    }
                    ReactorEvent::Peer {
                        token,
                        readable,
                        writable,
                        eof,
                    } => {
                        if writable {
                            self.handle_peer_writable(token);
                        }
                        if readable || eof {
                            self.handle_peer_readable(token, eof, &mut read_buf);
                        }
                    }
                }
            }

            if need_wake_drain {
                if self.process_commands() {
                    break;
                }
                self.process_worker_completions(&mut completions);
                self.flush_hub_subscriptions();
            }

            if need_proc_sweep || need_timer_sweep {
                self.sweep_deadlines_and_maintenance();
            }
        }
    }

    fn shutdown(&mut self) {
        let tokens: Vec<usize> = self.peers.keys().copied().collect();
        for token in tokens {
            self.disconnect_peer(token);
        }
        self.worker_pool.shutdown();
    }

    fn now_mono_ms(&self) -> u64 {
        self.hub.lock().map_or(0, |g| g.now_mono_ms())
    }

    /// Processes queued control commands. Returns `true` when the reactor should exit.
    fn process_commands(&mut self) -> bool {
        let drained: Vec<ReactorCommand> = match self.control.commands.lock() {
            Ok(mut q) => q.drain(..).collect(),
            Err(_) => return true,
        };
        for cmd in drained {
            match cmd {
                ReactorCommand::Stop => return true,
                ReactorCommand::Wake => {
                    self.flush_hub_subscriptions();
                }
                ReactorCommand::DrainAndStop { notify, ack } => {
                    self.broadcast_draining_and_flush(&notify);
                    let _ = ack.try_send(());
                    return true;
                }
            }
        }
        false
    }

    fn broadcast_draining_and_flush(&mut self, notify: &Envelope) {
        let active_tokens: Vec<usize> = self
            .peers
            .iter()
            .filter_map(|(&tok, p)| matches!(p.phase, PeerPhase::Active(_)).then_some(tok))
            .collect();
        for token in active_tokens {
            let max_bytes = self
                .peers
                .get(&token)
                .map_or(MAX_FRAME_BYTES, PeerState::max_frame_bytes);
            if let Ok(bytes) = encode_frame(notify, max_bytes) {
                self.enqueue_bytes(token, bytes);
            }
        }

        // Best-effort non-blocking flush of queued `hub.draining` frames within a short budget.
        let deadline = Instant::now() + DRAIN_FLUSH_BUDGET;
        let mut flush_events = Vec::with_capacity(16);
        while self.peers.values().any(|p| !p.outbound.is_empty()) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if self
                .reactor
                .wait(Some(remaining), &mut flush_events)
                .is_err()
            {
                break;
            }
            for ev in &flush_events {
                if let ReactorEvent::Peer {
                    token,
                    writable: true,
                    ..
                } = *ev
                {
                    self.handle_peer_writable(token);
                }
            }
        }
    }

    fn accept_pending_peers(&mut self) {
        let now_mono_ms = self.now_mono_ms();
        loop {
            match self.listener.accept_verified() {
                Ok((stream, verified_peer)) => {
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    let seq_num = self.next_seq;
                    self.next_seq = self.next_seq.saturating_add(1);
                    let token = self.next_token;
                    self.next_token = self.next_token.saturating_add(1);
                    let fd = stream.as_raw_fd();
                    if self.reactor.register_peer(fd, token).is_err() {
                        continue;
                    }
                    let session_id = format!("ses_{seq_num:016x}");
                    let peer_state = PeerState {
                        seq_num,
                        session_id,
                        stream,
                        decoder: FrameDecoder::new(MAX_FRAME_BYTES),
                        outbound: VecDeque::new(),
                        outbound_bytes: 0,
                        write_armed: false,
                        write_blocked_since_ms: None,
                        close_after_flush: false,
                        phase: PeerPhase::Handshaking {
                            peer: verified_peer,
                            deadline_mono_ms: now_mono_ms.saturating_add(HANDSHAKE_TIMEOUT_MS),
                            buf: Vec::with_capacity(512),
                        },
                    };
                    self.peers.insert(token, peer_state);
                }
                Err(CtlError::Io { ref source, .. })
                    if source.kind() == io::ErrorKind::WouldBlock =>
                {
                    break;
                }
                Err(_) => break,
            }
        }
    }

    fn compute_next_timeout_and_sweep(&mut self) -> Option<Duration> {
        let now_mono_ms = self.now_mono_ms();
        let earliest = self.earliest_deadline_ms()?;
        if earliest <= now_mono_ms {
            self.sweep_deadlines_and_maintenance();
            let refreshed_now = self.now_mono_ms();
            return self
                .earliest_deadline_ms()
                .map(|dl| Duration::from_millis(dl.saturating_sub(refreshed_now).max(1)));
        }
        Some(Duration::from_millis(earliest.saturating_sub(now_mono_ms)))
    }

    fn earliest_deadline_ms(&self) -> Option<u64> {
        let mut earliest: Option<u64> = None;
        let mut consider = |dl: u64| {
            earliest = Some(match earliest {
                Some(cur) => cur.min(dl),
                None => dl,
            });
        };

        for peer in self.peers.values() {
            if let PeerPhase::Handshaking {
                deadline_mono_ms, ..
            } = peer.phase
            {
                consider(deadline_mono_ms);
            }
            if let Some(blocked_since) = peer.write_blocked_since_ms {
                consider(blocked_since.saturating_add(SLOW_CONSUMER_WRITE_DEADLINE_MS));
            }
            if let PeerPhase::Active(ref active) = peer.phase {
                for waiter in active.pending.values() {
                    consider(waiter.deadline_mono_ms);
                }
                if let Some(ref blob) = active.pending_blob {
                    consider(blob.deadline_mono_ms);
                }
            }
        }

        for inflight in self.inflight_cold_starts.values() {
            consider(inflight.deadline_mono_ms);
            for waiter in &inflight.waiters {
                consider(waiter.deadline_mono_ms);
            }
        }

        if let Ok(guard) = self.hub.lock() {
            if let Some(dl) = guard.next_maintenance_deadline_ms() {
                consider(dl);
            }
        }

        earliest
    }

    fn sweep_deadlines_and_maintenance(&mut self) {
        let now_mono_ms = self.now_mono_ms();

        // 1. Disconnect peers exceeding 2s handshake or 2s slow-consumer write deadlines.
        let timed_out_peers: Vec<usize> = self
            .peers
            .iter()
            .filter_map(|(&token, peer)| {
                let hs_expired = matches!(
                    peer.phase,
                    PeerPhase::Handshaking { deadline_mono_ms, .. } if now_mono_ms >= deadline_mono_ms
                );
                let write_expired = peer.write_blocked_since_ms.is_some_and(|since| {
                    now_mono_ms.saturating_sub(since) >= SLOW_CONSUMER_WRITE_DEADLINE_MS
                });
                (hs_expired || write_expired).then_some(token)
            })
            .collect();
        for token in timed_out_peers {
            self.disconnect_peer(token);
        }

        // 1b. Expire pending `stream.open` (`fd_kind: "blob"`) SCM_RIGHTS handoffs past deadline.
        let mut expired_blobs: Vec<(usize, PendingBlobHandoff)> = Vec::new();
        for (&token, peer) in &mut self.peers {
            if let PeerPhase::Active(ref mut active) = peer.phase {
                if active
                    .pending_blob
                    .as_ref()
                    .is_some_and(|b| now_mono_ms >= b.deadline_mono_ms)
                {
                    if let Some(blob) = active.pending_blob.take() {
                        expired_blobs.push((token, blob));
                    }
                }
            }
        }
        for (caller_token, blob) in expired_blobs {
            if let Ok(mut guard) = self.hub.lock() {
                let _ = guard.stream_broker.close_stream(blob.stream_id);
            }
            self.finish_peer_request_err(
                caller_token,
                blob.req_id,
                ErrorObject::new(
                    ErrorCode::Timeout,
                    "timed out waiting for caller SCM_RIGHTS blob FD",
                ),
            );
        }

        // 2. Sweep timed-out forwarded RPC waiters and arm on-demand 2s health probes.
        let mut expired_entries: Vec<(usize, PendingForward)> = Vec::new();
        for (&target_token, peer) in &mut self.peers {
            if let PeerPhase::Active(ref mut active) = peer.phase {
                let expired_ids: Vec<u64> = active
                    .pending
                    .iter()
                    .filter(|(_, w)| now_mono_ms >= w.deadline_mono_ms)
                    .map(|(&id, _)| id)
                    .collect();
                for id in expired_ids {
                    if let Some(waiter) = active.pending.remove(&id) {
                        expired_entries.push((target_token, waiter));
                    }
                }
            }
        }
        for (target_token, waiter) in expired_entries {
            let mut armed_probe = false;
            if let Ok(mut guard) = self.hub.lock() {
                guard.registry_mut().record_call_error(
                    &waiter.target_service_id,
                    ErrorCode::Timeout,
                    now_mono_ms,
                );
                let caller_session =
                    self.peers
                        .get(&waiter.caller_token)
                        .and_then(|p| match &p.phase {
                            PeerPhase::Active(active) => Some(active.ctx.session_id.clone()),
                            PeerPhase::Handshaking { .. } => None,
                        });
                if let Some(session_id) = caller_session.as_deref() {
                    if !guard.complete_forwarded_call(
                        session_id,
                        waiter.caller_req_id,
                        Err(ErrorObject::new(
                            ErrorCode::Timeout,
                            format!("service.call to '{}' timed out", waiter.target_service_id),
                        )),
                    ) {
                        guard.note_live_forwarded_timeout(Some(session_id));
                    } else {
                        guard.expired_calls = guard.expired_calls.saturating_add(1);
                        let _ = guard.take_pending_terminals();
                    }
                } else {
                    guard.note_live_forwarded_timeout(None);
                }
                armed_probe = guard
                    .registry_mut()
                    .begin_health_probe(&waiter.target_service_id, now_mono_ms)
                    .is_ok();
            }
            if armed_probe {
                self.enqueue_envelope(
                    target_token,
                    &Envelope::Ping {
                        ts_ms: now_unix_ms(),
                    },
                );
            }
            self.finish_peer_request_err(
                waiter.caller_token,
                waiter.caller_req_id,
                ErrorObject::new(
                    ErrorCode::Timeout,
                    format!("service.call to '{}' timed out", waiter.target_service_id),
                )
                .with_retryable(true),
            );
        }

        // 3. Sweep timed-out cold-start waiters (`<= 5s` bounded registration timeout).
        let mut timed_out_cold_starts: Vec<(String, u64, Option<String>, String, ColdStartWaiter)> =
            Vec::new();
        let mut empty_cold_starts: Vec<String> = Vec::new();
        for (service_id, inflight) in &mut self.inflight_cold_starts {
            let group_expired = now_mono_ms >= inflight.deadline_mono_ms;
            let mut remaining = Vec::new();
            for waiter in inflight.waiters.drain(..) {
                if group_expired || now_mono_ms >= waiter.deadline_mono_ms {
                    timed_out_cold_starts.push((
                        service_id.clone(),
                        inflight.timeout_budget_ms,
                        inflight.launch_detail.clone(),
                        inflight.recovery_cmd.clone(),
                        waiter,
                    ));
                } else {
                    remaining.push(waiter);
                }
            }
            inflight.waiters = remaining;
            if group_expired || (!inflight.supervisor_initiated && inflight.waiters.is_empty()) {
                empty_cold_starts.push(service_id.clone());
            }
        }
        for service_id in empty_cold_starts {
            self.inflight_cold_starts.remove(&service_id);
        }
        if !timed_out_cold_starts.is_empty() {
            let launcher = self.hub.lock().ok().map(|g| g.launcher());
            for (service_id, budget_ms, launch_detail, recovery_cmd, waiter) in
                timed_out_cold_starts
            {
                let stderr_tail = launcher
                    .as_ref()
                    .and_then(|l| l.recent_stderr_tail(&service_id))
                    .or(launch_detail);
                let err = cold_start_error(
                    ErrorCode::Timeout,
                    &service_id,
                    "cold_start_timeout",
                    &format!(
                        "cold-start for service '{service_id}' timed out after {budget_ms}ms waiting for service.register"
                    ),
                    stderr_tail.as_deref(),
                    &recovery_cmd,
                );
                self.finish_peer_request_err(
                    waiter.caller_token,
                    waiter.caller_req_id,
                    err.to_error_object(),
                );
            }
        }

        // 4. Maintenance sweep: EVFILT_PROC exits, TTL expiry, and 2s hung-daemon eviction.
        let evicted = self
            .hub
            .lock()
            .ok()
            .and_then(|mut g| g.run_maintenance(Duration::ZERO).ok())
            .map(|r| r.evicted_services)
            .unwrap_or_default();
        for ev in evicted {
            if let Some(&target_token) = self.session_to_token.get(&ev.session_id) {
                self.fail_all_waiters(target_token, &ev.service_id, "evicted");
                if ev.reason == EvictionReason::HungTimeout {
                    self.disconnect_peer(target_token);
                }
            }
        }

        // 5. Supervisor due launches (coalesced into inflight_cold_starts; skipped while draining).
        let due_launches = self
            .hub
            .lock()
            .ok()
            .map(|mut g| g.poll_supervisor_due())
            .unwrap_or_default();
        for service_id in due_launches {
            self.try_enqueue_supervisor_launch(&service_id);
        }

        if let Ok(mut guard) = self.hub.lock() {
            guard.sweep_dispatch_deadlines();
        }
        self.flush_dispatch_io();
        self.flush_hub_subscriptions();
    }

    fn process_worker_completions(&mut self, completions: &mut Vec<WorkerCompletion>) {
        completions.clear();
        self.worker_pool.drain_completions(completions);
        if completions.is_empty() {
            return;
        }

        let mut need_flush_subs = false;
        for item in completions.drain(..) {
            match item {
                WorkerCompletion::ComponentRescan {
                    peer_token,
                    req_id,
                    result,
                } => {
                    let reply = result.and_then(|discovered| {
                        let mut guard = self.hub.lock().map_err(|_| CtlError::LockPoisoned)?;
                        let res = guard.registry_mut().apply_discovered_components(discovered);
                        guard.sync_supervisor_components();
                        to_result_map(&res)
                    });
                    match reply {
                        Ok(ok_map) => self.finish_peer_request_ok(peer_token, req_id, ok_map),
                        Err(err) => {
                            self.finish_peer_request_err(peer_token, req_id, err.to_error_object())
                        }
                    }
                }
                WorkerCompletion::ColdStartLaunched { service_id, result } => match result {
                    Ok(outcome) => {
                        if let Some(inflight) = self.inflight_cold_starts.get_mut(&service_id) {
                            if outcome.detail.is_some() {
                                inflight.launch_detail = outcome.detail;
                            }
                        }
                        // If the service registered before the launch worker finished, resume now.
                        let already_online = self.hub.lock().ok().is_some_and(|g| {
                            g.registry().get(&service_id).is_some_and(|s| s.online)
                        });
                        if already_online {
                            self.resume_cold_start_waiters(&service_id);
                        }
                    }
                    Err(failure) => {
                        let already_online = self.hub.lock().ok().is_some_and(|g| {
                            g.registry().get(&service_id).is_some_and(|s| s.online)
                        });
                        if already_online {
                            self.resume_cold_start_waiters(&service_id);
                        } else if let Some(inflight) = self.inflight_cold_starts.remove(&service_id)
                        {
                            let err = cold_start_error(
                                ErrorCode::Unavailable,
                                &service_id,
                                "cold_start_failed",
                                &failure.message,
                                failure.stderr_tail.as_deref(),
                                &failure.recovery_cmd,
                            );
                            for waiter in inflight.waiters {
                                self.finish_peer_request_err(
                                    waiter.caller_token,
                                    waiter.caller_req_id,
                                    err.to_error_object(),
                                );
                            }
                        }
                    }
                },
                WorkerCompletion::ComponentStopped {
                    peer_token,
                    req_id,
                    service_id,
                    was_running,
                    result,
                } => match result {
                    Ok(detail) => {
                        let mut out = Map::new();
                        out.insert("stopped".into(), Value::Bool(true));
                        out.insert("was_running".into(), Value::Bool(was_running));
                        out.insert("service_id".into(), Value::String(service_id));
                        out.insert("detail".into(), Value::String(detail));
                        self.finish_peer_request_ok(peer_token, req_id, out);
                    }
                    Err(failure) => {
                        let err = cold_start_error(
                            ErrorCode::Unavailable,
                            &service_id,
                            "stop_failed",
                            &failure.message,
                            failure.stderr_tail.as_deref(),
                            &failure.recovery_cmd,
                        );
                        self.finish_peer_request_err(peer_token, req_id, err.to_error_object());
                    }
                },
                WorkerCompletion::RpcResult {
                    peer_token,
                    req_id,
                    result,
                    config_changed,
                    start_buddy_for_enabled,
                    journal,
                } => {
                    if config_changed.is_some() || journal.is_some() {
                        if let Ok(mut guard) = self.hub.lock() {
                            if let Some(outcome) = config_changed.as_ref() {
                                guard.emit_config_changed(outcome);
                                need_flush_subs = true;
                            }
                            if let Some(entry) = journal {
                                guard.record_rpc_journal(
                                    Some(&entry.session_id),
                                    &entry.actor,
                                    &entry.method,
                                    entry.params,
                                );
                                need_flush_subs = true;
                            }
                        }
                    }
                    if start_buddy_for_enabled {
                        let targets = if let (Ok(guard), Some(outcome)) =
                            (self.hub.lock(), config_changed.as_ref())
                        {
                            guard.autostart_targets_after_config(outcome)
                        } else {
                            Vec::new()
                        };
                        let mut needs_direct_start = false;
                        for service_id in &targets {
                            if self.try_enqueue_supervisor_launch(service_id) {
                                if let Ok(mut guard) = self.hub.lock() {
                                    let now_mono = guard.now_mono_ms();
                                    guard.mark_supervisor_started(service_id, now_mono);
                                }
                            } else {
                                needs_direct_start = true;
                            }
                        }
                        if needs_direct_start {
                            if let (Ok(mut guard), Some(outcome)) =
                                (self.hub.lock(), config_changed.as_ref())
                            {
                                guard.autostart_from_config_change(outcome);
                            }
                        }
                    }
                    match result {
                        Ok(ok_map) => self.finish_peer_request_ok(peer_token, req_id, ok_map),
                        Err(err) => {
                            self.finish_peer_request_err(peer_token, req_id, err.to_error_object())
                        }
                    }
                }
            }
        }

        if need_flush_subs {
            self.flush_hub_subscriptions();
        }
    }

    fn handle_peer_writable(&mut self, token: usize) {
        self.flush_peer_outbound(token);
    }

    fn handle_peer_readable(&mut self, token: usize, eof_hint: bool, read_buf: &mut [u8]) {
        let mut total_read = 0usize;
        let mut saw_eof = false;

        while total_read < MAX_READ_BYTES_PER_TURN {
            let has_pending_blob = matches!(
                self.peers.get(&token),
                Some(PeerState {
                    close_after_flush: false,
                    phase: PeerPhase::Active(active),
                    ..
                }) if active.pending_blob.is_some()
            );
            if has_pending_blob {
                match self.try_complete_pending_blob(token) {
                    PendingBlobStatus::Waiting => break,
                    PendingBlobStatus::Completed => {
                        total_read = total_read.saturating_add(1);
                        if !self.peers.contains_key(&token) {
                            return;
                        }
                        continue;
                    }
                }
            }
            let Some(peer) = self.peers.get_mut(&token) else {
                return;
            };
            if peer.close_after_flush {
                return;
            }
            let limit = (MAX_READ_BYTES_PER_TURN - total_read)
                .min(read_buf.len())
                .min(peer.decoder_read_room());
            let n = match peer.stream.read(&mut read_buf[..limit]) {
                Ok(0) => {
                    saw_eof = true;
                    break;
                }
                Ok(n) => n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    self.disconnect_peer(token);
                    return;
                }
            };
            total_read = total_read.saturating_add(n);

            let is_handshaking = matches!(peer.phase, PeerPhase::Handshaking { .. });
            if is_handshaking {
                if !self.feed_handshake_bytes(token, &read_buf[..n]) {
                    return;
                }
                // After transitioning to Active, drain any pipelined frames immediately.
                if matches!(
                    self.peers.get(&token).map(|p| &p.phase),
                    Some(PeerPhase::Active(_))
                ) && !self.drain_peer_frames(token)
                {
                    return;
                }
            } else {
                let push_ok = self
                    .peers
                    .get_mut(&token)
                    .is_some_and(|p| p.decoder.push(&read_buf[..n]).is_ok());
                if !push_ok {
                    self.disconnect_peer(token);
                    return;
                }
                if !self.drain_peer_frames(token) {
                    return;
                }
            }
        }

        if saw_eof || (eof_hint && total_read == 0) {
            self.disconnect_peer(token);
        }
    }

    /// Feeds non-blocking bytes into a handshaking peer. Returns `false` if the peer was closed
    /// or scheduled to close after flushing a handshake `ResErr`.
    fn feed_handshake_bytes(&mut self, token: usize, chunk: &[u8]) -> bool {
        struct ReadyHandshake {
            first_frame: Vec<u8>,
            trailing: Vec<u8>,
            verified_peer: VerifiedPeer,
            seq_num: u64,
            session_id: String,
        }

        let ready_frame: Option<ReadyHandshake> = {
            let Some(peer) = self.peers.get_mut(&token) else {
                return false;
            };
            let PeerPhase::Handshaking { ref mut buf, .. } = peer.phase else {
                return true;
            };
            let hard_cap = FRAME_HEADER_LEN
                .saturating_add(MAX_FRAME_BYTES)
                .saturating_mul(2);
            if buf.len().saturating_add(chunk.len()) > hard_cap {
                self.disconnect_peer(token);
                return false;
            }
            buf.extend_from_slice(chunk);
            if buf.len() < FRAME_HEADER_LEN {
                return true;
            }
            let header_word = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
            let payload_len = match parse_wire_header(header_word, MAX_FRAME_BYTES) {
                Ok(FrameHeaderKind::Json { payload_len }) => payload_len,
                Ok(FrameHeaderKind::Inband { .. }) | Err(_) => {
                    self.disconnect_peer(token);
                    return false;
                }
            };
            let total_len = FRAME_HEADER_LEN.saturating_add(payload_len);
            if buf.len() < total_len {
                return true;
            }
            let trailing = buf.split_off(total_len);
            let first_frame = std::mem::take(buf);
            let verified_peer = match &peer.phase {
                PeerPhase::Handshaking { peer: vp, .. } => vp.clone(),
                PeerPhase::Active(_) => return true,
            };
            Some(ReadyHandshake {
                first_frame,
                trailing,
                verified_peer,
                seq_num: peer.seq_num,
                session_id: peer.session_id.clone(),
            })
        };

        let Some(ReadyHandshake {
            first_frame,
            trailing,
            verified_peer,
            seq_num,
            session_id,
        }) = ready_frame
        else {
            return true;
        };

        let (server_cfg, snapshot) = {
            let Ok(guard) = self.hub.lock() else {
                self.disconnect_peer(token);
                return false;
            };
            (guard.server_config().clone(), guard.hello_snapshot())
        };

        let hello_outcome = accept_hello_frame(
            &first_frame,
            &verified_peer,
            &server_cfg,
            session_id.clone(),
            snapshot,
        );
        let (
            hello,
            reply_bytes,
            inflight,
            max_frame_bytes,
            client_id,
            negotiated_features,
            protocol_version,
            negotiated_protocol_version,
            protocol_compat,
        ) = match hello_outcome {
            HelloHandshakeOutcome::Accepted(ok) => (
                ok.hello,
                ok.reply_bytes,
                ok.inflight,
                ok.max_frame_bytes,
                ok.client_id,
                ok.negotiated_features,
                Some(ok.peer_protocol_version),
                Some(ok.negotiated_protocol_version),
                Some(ok.protocol_compat),
            ),
            HelloHandshakeOutcome::Rejected(err) => {
                if !err.reply_bytes.is_empty() {
                    if let Some(peer) = self.peers.get_mut(&token) {
                        peer.close_after_flush = true;
                    }
                    self.enqueue_bytes(token, err.reply_bytes);
                } else {
                    self.disconnect_peer(token);
                }
                return false;
            }
        };

        // Enforce Red-Team Invariant #9 (`MAX_CONNS_PER_SERVICE`) on hello-claimed service IDs.
        if let Some(ref sid) = hello.client.service_id {
            let active_for_svc = self
                .peers
                .values()
                .filter(|p| {
                    matches!(
                        &p.phase,
                        PeerPhase::Active(a) if a.registered_service.as_deref() == Some(sid.as_str())
                    )
                })
                .count();
            if ServiceRegistry::check_connection_quota(sid, active_for_svc).is_err() {
                self.disconnect_peer(token);
                return false;
            }
        }

        // Do NOT grant `ctx.service_id` write ownership from unverified `hello` alone;
        // `ctx.service_id` is populated only after `service.register` succeeds.
        let ctx = SessionContext {
            session_id: session_id.clone(),
            client_id,
            subscriber_id: seq_num,
            role: hello.role,
            service_id: None,
            owner: OwnerIdentity::from_peer(&verified_peer),
            direct_local_socket: server_cfg.direct_local_socket,
            negotiated_features,
            peer_code_signing: verified_peer.code_signing.clone(),
            protocol_version,
            negotiated_protocol_version,
            protocol_compat,
        };

        if let Ok(mut guard) = self.hub.lock() {
            guard.attach_dispatch_session(ctx.clone());
        }

        if let Some(peer) = self.peers.get_mut(&token) {
            peer.decoder.set_max_frame_bytes(max_frame_bytes);
            peer.phase = PeerPhase::Active(Box::new(ActivePeer {
                ctx,
                max_frame_bytes,
                next_even_id: 2,
                inflight,
                pending: HashMap::new(),
                forwarded_calls: HashMap::new(),
                pending_blob: None,
                registered_service: hello.client.service_id,
            }));
        }
        self.session_to_token.insert(session_id, token);

        if !reply_bytes.is_empty() {
            self.enqueue_bytes(token, reply_bytes);
            if !self.peers.contains_key(&token) {
                return false;
            }
        }

        if !trailing.is_empty() {
            let mut offset = 0usize;
            while offset < trailing.len() {
                let end = {
                    let Some(peer) = self.peers.get_mut(&token) else {
                        return false;
                    };
                    if peer.close_after_flush {
                        return false;
                    }
                    let room = peer.decoder_read_room();
                    let end = (offset + room).min(trailing.len());
                    if peer.decoder.push(&trailing[offset..end]).is_err() {
                        self.disconnect_peer(token);
                        return false;
                    }
                    end
                };
                offset = end;
                if !self.drain_peer_frames(token) {
                    return false;
                }
            }
        }

        true
    }

    fn drain_peer_frames(&mut self, token: usize) -> bool {
        loop {
            let next_frame = {
                let Some(peer) = self.peers.get_mut(&token) else {
                    return false;
                };
                if peer.close_after_flush {
                    return false;
                }
                if matches!(&peer.phase, PeerPhase::Active(active) if active.pending_blob.is_some())
                {
                    return true;
                }
                peer.decoder.next_raw_wire_frame()
            };
            match next_frame {
                Ok(Some(RawWireFrame::Inband(inband))) => {
                    self.handle_live_inband_frame(token, inband);
                }
                Ok(Some(RawWireFrame::Control(env))) => {
                    if !self.handle_live_envelope(token, env) {
                        return false;
                    }
                }
                Ok(None) => return true,
                Err(_) => {
                    self.disconnect_peer(token);
                    return false;
                }
            }
        }
    }

    fn handle_live_envelope(&mut self, token: usize, env: RawEnvelope) -> bool {
        match env {
            RawEnvelope::Ping { ts_ms } => {
                self.enqueue_envelope(token, &Envelope::Pong { ts_ms });
                self.peers.contains_key(&token)
            }
            RawEnvelope::Pong { .. } => {
                let service_and_owner = self.peers.get(&token).and_then(|p| match &p.phase {
                    PeerPhase::Active(a) => a.ctx.service_id.clone().map(|sid| (sid, a.ctx.owner)),
                    PeerPhase::Handshaking { .. } => None,
                });
                if let Some((sid, owner)) = service_and_owner {
                    if let Ok(mut guard) = self.hub.lock() {
                        let now = guard.now_mono_ms();
                        let _ = guard.registry_mut().ack_health_probe(
                            &sid,
                            owner,
                            ServiceHealthStatus::Healthy,
                            None,
                            now,
                        );
                    }
                }
                true
            }
            RawEnvelope::ResOk { id, result } => {
                self.handle_forwarded_response(token, id, Ok(result));
                true
            }
            RawEnvelope::ResErr { id, error } => {
                self.handle_forwarded_response(token, id, Err(error));
                true
            }
            RawEnvelope::Notify {
                method,
                seq,
                ts_ms,
                params,
            } => {
                if method == METHOD_STREAM_CREDIT {
                    self.handle_live_stream_credit(token, seq, ts_ms, params.get());
                } else if method == METHOD_STREAM_CLOSE {
                    self.handle_live_stream_close(token, seq, ts_ms, params.get());
                } else if method == "rpc.cancel" {
                    if let Ok(parsed) = serde_json::from_str::<RpcCancelParams>(params.get()) {
                        let _ = self.cancel_peer_request(
                            token,
                            parsed.target_id,
                            parsed.reason.as_deref(),
                        );
                    }
                } else if let Ok(map) = serde_json::from_str::<Map<String, Value>>(params.get()) {
                    let ok = {
                        let Some(PeerPhase::Active(ref mut active)) =
                            self.peers.get_mut(&token).map(|p| &mut p.phase)
                        else {
                            return false;
                        };
                        self.hub
                            .lock()
                            .ok()
                            .and_then(|mut g| g.dispatch_notify(&mut active.ctx, &method, map).ok())
                            .is_some()
                    };
                    if ok {
                        self.flush_hub_subscriptions();
                    }
                }
                self.peers.contains_key(&token)
            }
            RawEnvelope::Req { id, method, params } => {
                let track_res = match self.peers.get_mut(&token) {
                    Some(PeerState {
                        phase: PeerPhase::Active(active),
                        ..
                    }) => active.inflight.track_incoming(id),
                    _ => return false,
                };
                if let Err(err) = track_res {
                    self.enqueue_envelope(
                        token,
                        &Envelope::ResErr {
                            id,
                            error: err.to_error_object(),
                        },
                    );
                    return self.peers.contains_key(&token);
                }
                if let Some(PeerState {
                    phase: PeerPhase::Active(active),
                    ..
                }) = self.peers.get(&token)
                {
                    if let Ok(mut guard) = self.hub.lock() {
                        let _ = guard.track_dispatch_request(&active.ctx.session_id, id);
                    }
                }

                if method == "rpc.cancel" {
                    self.handle_live_rpc_cancel(token, id, params.get());
                } else if method == "service.call" {
                    self.handle_live_service_call(token, id, params.as_ref());
                } else if method == "service.start" {
                    self.handle_live_service_start(token, id, params.get());
                } else if method == "service.stop" {
                    self.handle_live_service_stop(token, id, params.get());
                } else if method == "stream.open" {
                    self.handle_live_stream_open(token, id, params.get());
                } else if is_worker_offloaded_method(&method) {
                    self.offload_request_to_worker(token, id, &method, params.get());
                } else {
                    self.handle_fast_reactor_request(token, id, &method, params.get());
                }
                self.peers.contains_key(&token)
            }
            _ => {
                self.disconnect_peer(token);
                false
            }
        }
    }

    fn offload_request_to_worker(
        &mut self,
        token: usize,
        req_id: u64,
        method: &str,
        raw_params: &str,
    ) {
        let parsed_map: Map<String, Value> = match serde_json::from_str(raw_params) {
            Ok(m) => m,
            Err(err) => {
                self.finish_peer_request_err(
                    token,
                    req_id,
                    CtlError::InvalidParams(format!("invalid params object: {err}"))
                        .to_error_object(),
                );
                return;
            }
        };

        let (session_id, role, service_id, caller_pid, client_id) = match self.peers.get(&token) {
            Some(PeerState {
                phase: PeerPhase::Active(active),
                ..
            }) => (
                active.ctx.session_id.clone(),
                active.ctx.role,
                active.ctx.service_id.clone(),
                active.ctx.owner.pid,
                active.ctx.client_id.clone(),
            ),
            _ => return,
        };

        let job = {
            let Ok(guard) = self.hub.lock() else {
                self.finish_peer_request_err(
                    token,
                    req_id,
                    CtlError::LockPoisoned.to_error_object(),
                );
                return;
            };
            if guard.is_draining() {
                drop(guard);
                self.finish_peer_request_err(
                    token,
                    req_id,
                    crate::kernel_policy::draining_error().to_error_object(),
                );
                return;
            }
            match method {
                "service.component.rescan" => WorkerJob::ComponentRescan {
                    peer_token: token,
                    req_id,
                    roots: guard.component_scan_roots(),
                },
                "log.query" => match parse_params::<LogQueryFilter>(parsed_map, method) {
                    Ok(filter) => WorkerJob::LogQuery {
                        peer_token: token,
                        req_id,
                        log_store: guard.log_store_handle(),
                        filter,
                    },
                    Err(err) => {
                        drop(guard);
                        self.finish_peer_request_err(token, req_id, err.to_error_object());
                        return;
                    }
                },
                _ => {
                    let handles = guard.config_store_handles();
                    WorkerJob::ConfigRpc {
                        peer_token: token,
                        req_id,
                        session_id,
                        handles,
                        role,
                        service_id,
                        caller_pid,
                        client_id,
                        method: method.to_owned(),
                        params: parsed_map,
                    }
                }
            }
        };

        if let Err(err) = self.worker_pool.try_submit(job) {
            self.finish_peer_request_err(token, req_id, err.to_error_object());
        }
    }

    fn handle_fast_reactor_request(
        &mut self,
        token: usize,
        req_id: u64,
        method: &str,
        raw_params: &str,
    ) {
        let parsed_map: Result<Map<String, Value>, CtlError> = serde_json::from_str(raw_params)
            .map_err(|err| CtlError::InvalidParams(format!("invalid params object: {err}")));
        let mut newly_registered_service: Option<String> = None;
        let outcome = match parsed_map {
            Ok(map) => {
                let Some(PeerPhase::Active(ref mut active)) =
                    self.peers.get_mut(&token).map(|p| &mut p.phase)
                else {
                    return;
                };
                let res = self
                    .hub
                    .lock()
                    .map_err(|_| CtlError::LockPoisoned)
                    .and_then(|mut g| g.dispatch_request(&mut active.ctx, method, map));
                if res.is_ok() && method == "service.register" {
                    active.registered_service = active.ctx.service_id.clone();
                    newly_registered_service = active.ctx.service_id.clone();
                }
                res
            }
            Err(err) => Err(err),
        };
        match outcome {
            Ok(ok_map) => self.finish_peer_request_ok(token, req_id, ok_map),
            Err(err) => self.finish_peer_request_err(token, req_id, err.to_error_object()),
        }
        // Resume any pending cold-start waiters AFTER sending `service.register` `ResOk` so the
        // newly registered service observes its registration ack before any forwarded calls.
        if let Some(service_id) = newly_registered_service {
            if let Ok(mut guard) = self.hub.lock() {
                guard.resume_cold_starts_after_register(&service_id);
            }
            self.resume_cold_start_waiters(&service_id);
            self.flush_dispatch_io();
        }
        self.flush_hub_subscriptions();
    }

    fn live_peer_ctx(&self, token: usize) -> Option<SessionContext> {
        self.peers.get(&token).and_then(|peer| match &peer.phase {
            PeerPhase::Active(active) => Some(active.ctx.clone()),
            PeerPhase::Handshaking { .. } => None,
        })
    }

    fn live_dispatch_effects(
        &mut self,
        token: usize,
        method: &str,
        raw_params: &str,
        req_id: u64,
    ) -> Result<Vec<DispatchEffect>, CtlError> {
        let mut params: Map<String, Value> = serde_json::from_str(raw_params)
            .map_err(|err| CtlError::InvalidParams(format!("invalid {method} params: {err}")))?;
        if params.is_empty() && raw_params.trim() == "null" {
            params = Map::new();
        }
        let mut ctx = self
            .live_peer_ctx(token)
            .ok_or_else(|| CtlError::stream(ErrorCode::Unavailable, "peer disconnected"))?;
        let Ok(mut guard) = self.hub.lock() else {
            return Err(CtlError::LockPoisoned);
        };
        guard.dispatch_effects(&mut ctx, method, params, req_id)
    }

    fn drain_dispatch_io(&mut self) {
        if let Ok(mut guard) = self.hub.lock() {
            let _ = guard.take_pending_notifies();
            let _ = guard.take_pending_terminals();
        }
    }

    fn flush_dispatch_io(&mut self) {
        let (notifies, terminals) = {
            let Ok(mut guard) = self.hub.lock() else {
                return;
            };
            (
                guard.take_pending_notifies(),
                guard.take_pending_terminals(),
            )
        };
        for notify in notifies {
            if let Some(&target_token) = self.session_to_token.get(&notify.session_id) {
                self.enqueue_envelope(
                    target_token,
                    &Envelope::Notify {
                        method: notify.method,
                        seq: None,
                        ts_ms: Some(now_unix_ms()),
                        params: notify.params,
                    },
                );
            }
        }
        for terminal in terminals {
            if let Some(&caller_token) = self.session_to_token.get(&terminal.session_id) {
                match terminal.outcome {
                    Ok(result) => {
                        self.finish_peer_request_ok(caller_token, terminal.req_id, result);
                    }
                    Err(error) => {
                        self.finish_peer_request_err(caller_token, terminal.req_id, error);
                    }
                }
            }
        }
    }

    fn handle_live_rpc_cancel(&mut self, token: usize, req_id: u64, raw_params: &str) {
        match self.live_dispatch_effects(token, "rpc.cancel", raw_params, req_id) {
            Ok(effects) => {
                self.drain_dispatch_io();
                let parsed = serde_json::from_str::<RpcCancelParams>(raw_params);
                let cancel_outcome = parsed
                    .map_err(|err| {
                        CtlError::InvalidParams(format!("invalid rpc.cancel params: {err}"))
                    })
                    .and_then(|parsed| {
                        self.cancel_peer_request(token, parsed.target_id, parsed.reason.as_deref())
                    })
                    .and_then(|res| to_result_map(&res));
                match cancel_outcome {
                    Ok(res_map) => self.finish_peer_request_ok(token, req_id, res_map),
                    Err(err) => {
                        let fallback = effects.into_iter().find_map(|effect| match effect {
                            DispatchEffect::ReplyOk { result } => Some(result),
                            _ => None,
                        });
                        if let Some(res_map) = fallback {
                            self.finish_peer_request_ok(token, req_id, res_map);
                        } else {
                            self.finish_peer_request_err(token, req_id, err.to_error_object());
                        }
                    }
                }
            }
            Err(err) => self.finish_peer_request_err(token, req_id, err.to_error_object()),
        }
    }

    fn handle_forwarded_response(
        &mut self,
        target_token: usize,
        target_req_id: u64,
        body: Result<Box<RawValue>, Box<RawValue>>,
    ) {
        let waiter = match self.peers.get_mut(&target_token) {
            Some(PeerState {
                phase: PeerPhase::Active(active),
                ..
            }) => active.pending.remove(&target_req_id),
            _ => None,
        };
        let Some(waiter) = waiter else {
            return;
        };

        self.deliver_forwarded_response(waiter, body);
    }

    fn deliver_forwarded_response(
        &mut self,
        waiter: PendingForward,
        body: Result<Box<RawValue>, Box<RawValue>>,
    ) {
        let caller_max = self
            .peers
            .get(&waiter.caller_token)
            .map_or(MAX_FRAME_BYTES, PeerState::max_frame_bytes);

        let rewritten = match body {
            Ok(result) => encode_borrowed_raw_frame(
                &BorrowedRawEnvelope::ResOk {
                    id: waiter.caller_req_id,
                    result: result.as_ref(),
                },
                caller_max,
            )
            .map(|frame| (frame, None)),
            Err(error) => {
                let code = serde_json::from_str::<WireErrorCodeHeader>(error.get())
                    .map(|h| h.code)
                    .unwrap_or(ErrorCode::InternalError);
                encode_borrowed_raw_frame(
                    &BorrowedRawEnvelope::ResErr {
                        id: waiter.caller_req_id,
                        error: error.as_ref(),
                    },
                    caller_max,
                )
                .map(|frame| (frame, Some(code)))
            }
        };

        match rewritten {
            Ok((frame, err_code)) => {
                if let Ok(mut guard) = self.hub.lock() {
                    let now = guard.now_mono_ms();
                    match err_code {
                        None => guard
                            .registry_mut()
                            .record_call_success(&waiter.target_service_id, now),
                        Some(code) => guard.registry_mut().record_call_error(
                            &waiter.target_service_id,
                            code,
                            now,
                        ),
                    }
                    let outcome = match err_code {
                        None => "ok",
                        Some(code) => code.as_str(),
                    };
                    let caller_session =
                        self.peers
                            .get(&waiter.caller_token)
                            .and_then(|p| match &p.phase {
                                PeerPhase::Active(active) => Some(active.ctx.session_id.clone()),
                                PeerPhase::Handshaking { .. } => None,
                            });
                    if let Some(session_id) = caller_session.as_deref() {
                        let terminal = match err_code {
                            None => Ok(Map::new()),
                            Some(code) => Err(ErrorObject::new(code, "forwarded call failed")),
                        };
                        if !guard.complete_forwarded_call(
                            session_id,
                            waiter.caller_req_id,
                            terminal,
                        ) {
                            guard.note_live_forwarded_complete(Some(session_id), outcome);
                        }
                        let _ = guard.take_pending_terminals();
                    } else {
                        guard.note_live_forwarded_complete(None, outcome);
                    }
                }
                self.finish_peer_request_raw(waiter.caller_token, waiter.caller_req_id, frame);
            }
            Err(err) => {
                if let Ok(mut guard) = self.hub.lock() {
                    let now = guard.now_mono_ms();
                    guard.registry_mut().record_call_error(
                        &waiter.target_service_id,
                        err.error_code(),
                        now,
                    );
                }
                self.finish_peer_request_err(
                    waiter.caller_token,
                    waiter.caller_req_id,
                    err.to_error_object(),
                );
            }
        }
    }

    fn handle_live_service_call(
        &mut self,
        caller_token: usize,
        caller_req_id: u64,
        params_raw: &RawValue,
    ) {
        self.dispatch_live_service_call(caller_token, caller_req_id, params_raw, true);
    }

    fn dispatch_live_service_call(
        &mut self,
        caller_token: usize,
        caller_req_id: u64,
        params_raw: &RawValue,
        allow_cold_start: bool,
    ) {
        let (caller_ctx, caller_max) = match self.peers.get(&caller_token) {
            Some(PeerState {
                phase: PeerPhase::Active(active),
                ..
            }) => (active.ctx.clone(), active.max_frame_bytes),
            _ => return,
        };

        let mut target_token_slot: Option<usize> = None;
        let prep_result = {
            let Ok(mut guard) = self.hub.lock() else {
                self.finish_peer_request_err(
                    caller_token,
                    caller_req_id,
                    CtlError::LockPoisoned.to_error_object(),
                );
                return;
            };
            let now_mono = guard.now_mono_ms();
            let session_map = &self.session_to_token;
            let peers_map = &mut self.peers;
            guard
                .prepare_zero_parse_service_call_from_params(
                    &caller_ctx,
                    caller_req_id,
                    params_raw,
                    caller_max,
                    |routing| {
                        let Some(&target_tok) = session_map.get(&routing.target_session_id) else {
                            return Err(CtlError::stream(
                                ErrorCode::Unavailable,
                                format!(
                                    "target service '{}' peer connection is offline",
                                    routing.service_id
                                ),
                            ));
                        };
                        let Some(PeerState {
                            phase: PeerPhase::Active(target_active),
                            ..
                        }) = peers_map.get_mut(&target_tok)
                        else {
                            return Err(CtlError::stream(
                                ErrorCode::Unavailable,
                                format!(
                                    "target service '{}' peer connection is offline",
                                    routing.service_id
                                ),
                            ));
                        };
                        let even_id = target_active.alloc_even_id();
                        target_token_slot = Some(target_tok);
                        Ok(even_id)
                    },
                )
                .and_then(|fwd| {
                    target_token_slot
                        .take()
                        .map(|tok| (tok, fwd, now_mono))
                        .ok_or(CtlError::LockPoisoned)
                })
        };

        let (target_token, forwarded, now_mono) = match prep_result {
            Ok(triple) => triple,
            Err(err) => {
                if allow_cold_start {
                    if let Some(target_service_id) = extract_offline_service_id(&err) {
                        let caller_timeout =
                            serde_json::from_str::<BorrowedServiceCallHeader<'_>>(params_raw.get())
                                .ok()
                                .and_then(|h| h.timeout_ms);
                        if let Ok(effects) = self.live_dispatch_effects(
                            caller_token,
                            "service.call",
                            params_raw.get(),
                            caller_req_id,
                        ) {
                            self.drain_dispatch_io();
                            let _ = effects;
                        }
                        if let Ok(owned_params) = RawValue::from_string(params_raw.get().to_owned())
                        {
                            if self.try_enqueue_cold_start(
                                &target_service_id,
                                caller_token,
                                caller_req_id,
                                caller_timeout,
                                ColdStartWaiterKind::ServiceCall {
                                    params_raw: owned_params,
                                },
                            ) {
                                return;
                            }
                        }
                    }
                }
                self.finish_peer_request_err(caller_token, caller_req_id, err.to_error_object());
                return;
            }
        };

        if let Some(PeerState {
            phase: PeerPhase::Active(caller_active),
            ..
        }) = self.peers.get_mut(&caller_token)
        {
            caller_active.forwarded_calls.insert(
                caller_req_id,
                ForwardedCallHandle {
                    target_token,
                    target_req_id: forwarded.target_req_id,
                },
            );
        }

        let waiter = PendingForward {
            caller_token,
            caller_req_id,
            target_service_id: forwarded.routing.service_id.clone(),
            deadline_mono_ms: now_mono.saturating_add(forwarded.routing.effective_timeout_ms),
        };
        if let Some(PeerState {
            phase: PeerPhase::Active(target_active),
            ..
        }) = self.peers.get_mut(&target_token)
        {
            target_active
                .pending
                .insert(forwarded.target_req_id, waiter);
        } else {
            if let Some(PeerState {
                phase: PeerPhase::Active(caller_active),
                ..
            }) = self.peers.get_mut(&caller_token)
            {
                caller_active.forwarded_calls.remove(&caller_req_id);
            }
            self.finish_peer_request_err(
                caller_token,
                caller_req_id,
                crate::kernel_policy::target_disconnected_error(&forwarded.routing.service_id)
                    .to_error_object(),
            );
            return;
        }

        self.enqueue_bytes(target_token, forwarded.wire_frame);

        let call_policy = if let Ok(guard) = self.hub.lock() {
            crate::kernel_policy::resolve_call_policy(
                guard.registry(),
                &forwarded.routing.service_id,
                &forwarded.routing.action,
            )
        } else {
            crate::kernel_policy::ResolvedCallPolicy::default_policy()
        };

        if let Ok(mut guard) = self.hub.lock() {
            guard.track_live_forwarded_call(
                &caller_ctx.session_id,
                caller_req_id,
                &forwarded.routing.target_session_id,
                &forwarded.routing.service_id,
                forwarded.routing.effective_timeout_ms,
                call_policy.skip_journal,
            );
        }
        // Skip RPC journaling for high-frequency bulk display blits/uploads so 3–60 fps rendering
        // never floods `owo-log.db` / `logs_fts` or triggers constant `state.checkpoint` rows.
        if call_policy.skip_journal {
            return;
        }

        // Journal the dispatched `service.call` non-blockingly after enqueuing the wire frame
        // so the HFT forwarding hot path incurs zero added latency before target delivery.
        let mut call_params = Map::new();
        call_params.insert(
            "service_id".into(),
            Value::String(forwarded.routing.service_id),
        );
        call_params.insert("action".into(), Value::String(forwarded.routing.action));
        call_params.insert(
            "timeout_ms".into(),
            Value::from(forwarded.routing.effective_timeout_ms),
        );
        if params_raw.get().len() <= MAX_JOURNALED_SERVICE_CALL_BYTES {
            if let Ok(Value::Object(parsed_obj)) = serde_json::from_str::<Value>(params_raw.get()) {
                if let Some(args) = parsed_obj.get("arguments") {
                    call_params.insert("arguments".into(), args.clone());
                }
            }
        } else {
            let mut trunc = Map::new();
            trunc.insert(
                "_truncated_bytes".into(),
                Value::from(params_raw.get().len() as u64),
            );
            call_params.insert("arguments".into(), Value::Object(trunc));
        }
        // Declared redact_args (for example PTY input) journal only byte counts.
        if let Some(Value::Object(args)) = call_params.get_mut("arguments") {
            crate::kernel_policy::redact_journal_arguments(args, &call_policy.redact_args);
        }
        if let Ok(mut guard) = self.hub.lock() {
            let actor = caller_ctx
                .service_id
                .as_deref()
                .unwrap_or(&caller_ctx.client_id);
            guard.record_rpc_journal(
                Some(&caller_ctx.session_id),
                actor,
                "service.call",
                call_params,
            );
        }
    }

    fn handle_live_service_start(&mut self, caller_token: usize, req_id: u64, raw_params: &str) {
        match self.live_dispatch_effects(caller_token, "service.start", raw_params, req_id) {
            Ok(effects) => {
                self.drain_dispatch_io();
                let mut replied = false;
                for effect in effects {
                    match effect {
                        DispatchEffect::ReplyOk { result } => {
                            self.finish_peer_request_ok(caller_token, req_id, result);
                            replied = true;
                        }
                        DispatchEffect::ReplyErr { error } => {
                            self.finish_peer_request_err(caller_token, req_id, error);
                            replied = true;
                        }
                        DispatchEffect::EnqueueColdStart {
                            service_id,
                            timeout_ms,
                            ..
                        } => {
                            let requested_timeout =
                                timeout_ms.map(|ms| ms.clamp(100, DEFAULT_COLD_START_TIMEOUT_MS));
                            if !self.try_enqueue_cold_start(
                                &service_id,
                                caller_token,
                                req_id,
                                requested_timeout,
                                ColdStartWaiterKind::ServiceStart,
                            ) {
                                let err = cold_start_error(
                                    ErrorCode::Unavailable,
                                    &service_id,
                                    "cold_start_unsupported",
                                    &format!("unable to schedule cold-start for '{service_id}'"),
                                    None,
                                    "owo doctor",
                                );
                                self.finish_peer_request_err(
                                    caller_token,
                                    req_id,
                                    err.to_error_object(),
                                );
                                replied = true;
                            }
                        }
                        _ => {}
                    }
                }
                if !replied
                    && !self.peers.get(&caller_token).is_some_and(|peer| {
                        matches!(
                            &peer.phase,
                            PeerPhase::Active(active) if active.inflight.is_active(req_id)
                        )
                    })
                {
                    // Cold-start waiter owns the eventual reply.
                }
            }
            Err(err) => {
                self.finish_peer_request_err(caller_token, req_id, err.to_error_object());
            }
        }
    }

    fn handle_live_service_stop(&mut self, caller_token: usize, req_id: u64, raw_params: &str) {
        let parsed: ServiceStopWireParams = match serde_json::from_str(raw_params) {
            Ok(p) => p,
            Err(err) => {
                self.finish_peer_request_err(
                    caller_token,
                    req_id,
                    CtlError::InvalidParams(format!("invalid service.stop params: {err}"))
                        .to_error_object(),
                );
                return;
            }
        };
        let (spec, launcher, target_session) = {
            let Ok(guard) = self.hub.lock() else {
                self.finish_peer_request_err(
                    caller_token,
                    req_id,
                    CtlError::LockPoisoned.to_error_object(),
                );
                return;
            };
            let target_session = guard
                .registry()
                .get(&parsed.service_id)
                .filter(|svc| svc.online)
                .map(|svc| svc.session_id.clone());
            (
                guard.registry().launch_spec(&parsed.service_id).cloned(),
                guard.launcher(),
                target_session,
            )
        };

        let effects =
            match self.live_dispatch_effects(caller_token, "service.stop", raw_params, req_id) {
                Ok(effects) => effects,
                Err(err) => {
                    self.finish_peer_request_err(caller_token, req_id, err.to_error_object());
                    return;
                }
            };

        let mut stop = None;
        for effect in &effects {
            if let DispatchEffect::StopService {
                service_id,
                notify_quit,
                fail_waiters,
                fail_cold_starts,
                worker_stop,
                clean_self_stop,
                was_running,
                running_pid,
            } = effect
            {
                stop = Some((
                    service_id.clone(),
                    *notify_quit,
                    *fail_waiters,
                    *fail_cold_starts,
                    *worker_stop,
                    *clean_self_stop,
                    *was_running,
                    *running_pid,
                ));
            }
        }
        self.flush_dispatch_io();

        let Some((
            service_id,
            notify_quit,
            fail_waiters,
            fail_cold_starts,
            worker_stop,
            clean_self_stop,
            was_running,
            running_pid,
        )) = stop
        else {
            self.finish_peer_request_err(
                caller_token,
                req_id,
                CtlError::stream(
                    ErrorCode::InternalError,
                    "service.stop produced no StopService effect",
                )
                .to_error_object(),
            );
            return;
        };

        if let Some(session_id) = target_session {
            if let Some(&target_token) = self.session_to_token.get(&session_id) {
                if fail_waiters {
                    self.fail_all_waiters(target_token, &service_id, "stopped");
                }
                let _ = notify_quit;
            }
        }

        if fail_cold_starts {
            if let Some(inflight) = self.inflight_cold_starts.remove(&service_id) {
                let err = cold_start_error(
                    ErrorCode::Unavailable,
                    &service_id,
                    "service_stopped",
                    &format!("service '{service_id}' was stopped during cold-start"),
                    None,
                    &format!("owo component restart {service_id}"),
                );
                for waiter in inflight.waiters {
                    self.finish_peer_request_err(
                        waiter.caller_token,
                        waiter.caller_req_id,
                        err.to_error_object(),
                    );
                }
            }
        }

        if clean_self_stop || !worker_stop {
            let mut out = Map::new();
            out.insert("stopped".into(), Value::Bool(true));
            out.insert("was_running".into(), Value::Bool(was_running));
            out.insert("service_id".into(), Value::String(service_id));
            out.insert("detail".into(), Value::String("clean self-stop".to_owned()));
            self.finish_peer_request_ok(caller_token, req_id, out);
            return;
        }

        let job = WorkerJob::StopComponent {
            peer_token: caller_token,
            req_id,
            service_id,
            spec,
            running_pid,
            was_running,
            launcher,
        };
        if let Err(err) = self.worker_pool.try_submit(job) {
            self.finish_peer_request_err(caller_token, req_id, err.to_error_object());
        }
    }

    /// Coalesces a caller onto an in-flight singleflight cold-start for `service_id`, or launches
    /// one via the blocking [`WorkerPool`] without holding `hub.lock()`.
    fn try_enqueue_cold_start(
        &mut self,
        service_id: &str,
        caller_token: usize,
        caller_req_id: u64,
        explicit_timeout_ms: Option<u64>,
        kind: ColdStartWaiterKind,
    ) -> bool {
        let lookup = {
            let Ok(guard) = self.hub.lock() else {
                return false;
            };
            if guard.is_draining() {
                return false;
            }
            let now_mono = guard.now_mono_ms();
            if guard.registry().is_in_boot_reconcile(now_mono) {
                return false;
            }
            let Some(spec) = guard
                .registry()
                .launch_spec(service_id)
                .filter(|s| s.is_launchable())
                .cloned()
            else {
                return false;
            };
            (
                spec,
                guard.launcher(),
                guard.socket_path_clone(),
                now_mono,
                guard.cold_start_timeout_ms(),
            )
        };

        let (spec, launcher, socket_path, now_mono, default_budget_ms) = lookup;
        let group_budget_ms = default_budget_ms.max(50);
        let group_deadline = now_mono.saturating_add(group_budget_ms);
        let waiter_budget_ms = explicit_timeout_ms
            .map(|ms| ms.min(group_budget_ms))
            .unwrap_or(group_budget_ms)
            .max(50);
        let waiter_deadline = now_mono.saturating_add(waiter_budget_ms);
        let waiter = ColdStartWaiter {
            caller_token,
            caller_req_id,
            deadline_mono_ms: waiter_deadline,
            kind,
        };

        if let Some(existing) = self.inflight_cold_starts.get_mut(service_id) {
            existing.deadline_mono_ms = existing.deadline_mono_ms.max(waiter_deadline);
            existing.waiters.push(waiter);
            return true;
        }

        let recovery_cmd = format!("owo component restart {service_id}");
        let job = WorkerJob::ColdStartLaunch {
            service_id: service_id.to_owned(),
            spec,
            launcher,
            socket_path,
        };
        if self.worker_pool.try_submit(job).is_err() {
            return false;
        }
        self.inflight_cold_starts.insert(
            service_id.to_owned(),
            InflightColdStart {
                deadline_mono_ms: group_deadline,
                timeout_budget_ms: group_budget_ms,
                launch_detail: None,
                recovery_cmd,
                waiters: vec![waiter],
                supervisor_initiated: false,
            },
        );
        true
    }

    /// Launches a supervised component through the shared `inflight_cold_starts` singleflight
    /// table (waiter-less entry) so concurrent `service.start`/`service.call` coalesce instead of
    /// spawning a duplicate process.
    fn try_enqueue_supervisor_launch(&mut self, service_id: &str) -> bool {
        if self.inflight_cold_starts.contains_key(service_id) {
            return false;
        }
        let lookup = {
            let Ok(guard) = self.hub.lock() else {
                return false;
            };
            if guard.is_draining() {
                return false;
            }
            if guard
                .registry()
                .get(service_id)
                .is_some_and(|svc| svc.online)
            {
                return false;
            }
            let Some(spec) = guard
                .registry()
                .launch_spec(service_id)
                .filter(|s| s.is_launchable())
                .cloned()
            else {
                return false;
            };
            (
                spec,
                guard.launcher(),
                guard.socket_path_clone(),
                guard.now_mono_ms(),
                guard.cold_start_timeout_ms(),
                guard.supervisor_boot_grace_ms(),
            )
        };
        let (spec, launcher, socket_path, now_mono, cold_start_timeout_ms, supervisor_grace_ms) =
            lookup;
        let group_budget_ms = cold_start_timeout_ms.min(supervisor_grace_ms).max(50);
        let job = WorkerJob::ColdStartLaunch {
            service_id: service_id.to_owned(),
            spec,
            launcher,
            socket_path,
        };
        if self.worker_pool.try_submit(job).is_err() {
            return false;
        }
        self.inflight_cold_starts.insert(
            service_id.to_owned(),
            InflightColdStart {
                deadline_mono_ms: now_mono.saturating_add(group_budget_ms),
                timeout_budget_ms: group_budget_ms,
                launch_detail: None,
                recovery_cmd: format!("owo component restart {service_id}"),
                waiters: Vec::new(),
                supervisor_initiated: true,
            },
        );
        true
    }

    fn resume_cold_start_waiters(&mut self, service_id: &str) {
        let Some(inflight) = self.inflight_cold_starts.remove(service_id) else {
            return;
        };
        let pid = self.hub.lock().ok().and_then(|g| {
            g.registry()
                .get(service_id)
                .filter(|s| s.online)
                .and_then(|s| u32::try_from(s.owner.pid).ok())
        });
        for waiter in inflight.waiters {
            if !self.peers.contains_key(&waiter.caller_token) {
                continue;
            }
            match waiter.kind {
                ColdStartWaiterKind::ServiceStart => {
                    let mut out = Map::new();
                    out.insert("started".into(), Value::Bool(true));
                    out.insert("already_running".into(), Value::Bool(false));
                    out.insert("service_id".into(), Value::String(service_id.to_owned()));
                    if let Some(p) = pid {
                        out.insert("pid".into(), Value::from(p));
                    }
                    self.finish_peer_request_ok(waiter.caller_token, waiter.caller_req_id, out);
                }
                ColdStartWaiterKind::ServiceCall { params_raw } => {
                    // Retry exactly once (`allow_cold_start = false`) so forwarding can never loop.
                    self.dispatch_live_service_call(
                        waiter.caller_token,
                        waiter.caller_req_id,
                        params_raw.as_ref(),
                        false,
                    );
                }
                ColdStartWaiterKind::StreamOpen { raw_params } => {
                    // Retry exactly once (`allow_cold_start = false`) so stream.open cannot loop.
                    self.dispatch_live_stream_open(
                        waiter.caller_token,
                        waiter.caller_req_id,
                        &raw_params,
                        false,
                    );
                }
            }
        }
    }

    fn handle_live_inband_frame(&mut self, sender_token: usize, inband: InbandFrame) {
        let sender_session = match self.peers.get(&sender_token) {
            Some(PeerState {
                phase: PeerPhase::Active(active),
                ..
            }) => active.ctx.session_id.clone(),
            _ => return,
        };
        let target_sid = self.hub.lock().ok().and_then(|guard| {
            guard
                .stream_broker
                .resolve_inband_peer(inband.stream_id, &sender_session)
                .ok()
                .map(str::to_owned)
        });
        let Some(target_sid) = target_sid else {
            return;
        };
        let Some(&target_token) = self.session_to_token.get(&target_sid) else {
            return;
        };
        let target_max = self
            .peers
            .get(&target_token)
            .map_or(MAX_FRAME_BYTES, PeerState::max_frame_bytes);
        if let Ok(encoded) = encode_inband_frame(inband.stream_id, &inband.payload, target_max) {
            self.enqueue_bytes(target_token, encoded);
        }
    }

    fn handle_live_stream_credit(
        &mut self,
        sender_token: usize,
        seq: Option<u64>,
        ts_ms: Option<u64>,
        raw_params: &str,
    ) {
        let Ok(parsed) = serde_json::from_str::<StreamCreditParams>(raw_params) else {
            return;
        };
        let sender_ctx = match self.peers.get(&sender_token) {
            Some(PeerState {
                phase: PeerPhase::Active(active),
                ..
            }) => active.ctx.clone(),
            _ => return,
        };
        let target_sid = self
            .hub
            .lock()
            .ok()
            .and_then(|guard| guard.route_stream_credit(&sender_ctx, &parsed).ok());
        let Some(target_sid) = target_sid else {
            return;
        };
        let Some(&target_token) = self.session_to_token.get(&target_sid) else {
            return;
        };
        if let Ok(params) = parsed.to_json_map() {
            self.enqueue_envelope(
                target_token,
                &Envelope::Notify {
                    method: METHOD_STREAM_CREDIT.to_owned(),
                    seq,
                    ts_ms,
                    params,
                },
            );
        }
    }

    fn handle_live_stream_close(
        &mut self,
        sender_token: usize,
        seq: Option<u64>,
        ts_ms: Option<u64>,
        raw_params: &str,
    ) {
        let Ok(parsed) = serde_json::from_str::<StreamCloseParams>(raw_params) else {
            return;
        };
        let sender_ctx = match self.peers.get(&sender_token) {
            Some(PeerState {
                phase: PeerPhase::Active(active),
                ..
            }) => active.ctx.clone(),
            _ => return,
        };
        let target_sid = self
            .hub
            .lock()
            .ok()
            .and_then(|mut guard| guard.route_stream_close(&sender_ctx, &parsed).ok())
            .flatten();
        let Some(target_sid) = target_sid else {
            return;
        };
        let Some(&target_token) = self.session_to_token.get(&target_sid) else {
            return;
        };
        if let Ok(params) = parsed.to_json_map() {
            self.enqueue_envelope(
                target_token,
                &Envelope::Notify {
                    method: METHOD_STREAM_CLOSE.to_owned(),
                    seq,
                    ts_ms,
                    params,
                },
            );
        }
    }

    fn handle_live_stream_open(&mut self, caller_token: usize, req_id: u64, raw_params: &str) {
        self.dispatch_live_stream_open(caller_token, req_id, raw_params, true);
    }

    fn dispatch_live_stream_open(
        &mut self,
        caller_token: usize,
        req_id: u64,
        raw_params: &str,
        allow_cold_start: bool,
    ) {
        let params: StreamOpenParams = match serde_json::from_str(raw_params) {
            Ok(p) => p,
            Err(err) => {
                self.finish_peer_request_err(
                    caller_token,
                    req_id,
                    CtlError::InvalidParams(format!("invalid stream.open params: {err}"))
                        .to_error_object(),
                );
                return;
            }
        };

        let caller_ctx = match self.peers.get(&caller_token) {
            Some(PeerState {
                phase: PeerPhase::Active(active),
                ..
            }) => active.ctx.clone(),
            _ => return,
        };

        if allow_cold_start {
            match self.live_dispatch_effects(caller_token, "stream.open", raw_params, req_id) {
                Ok(effects) => {
                    self.drain_dispatch_io();
                    if effects
                        .iter()
                        .any(|effect| matches!(effect, DispatchEffect::EnqueueColdStart { .. }))
                    {
                        if self.try_enqueue_cold_start(
                            &params.service_id,
                            caller_token,
                            req_id,
                            None,
                            ColdStartWaiterKind::StreamOpen {
                                raw_params: raw_params.to_owned(),
                            },
                        ) {
                            return;
                        }
                        self.finish_peer_request_err(
                            caller_token,
                            req_id,
                            ErrorObject::new(
                                ErrorCode::Unavailable,
                                format!("target service '{}' is offline", params.service_id),
                            )
                            .with_retryable(true),
                        );
                        return;
                    }
                }
                Err(err) => {
                    self.finish_peer_request_err(caller_token, req_id, err.to_error_object());
                    return;
                }
            }
        }

        let (brokered, target_token) = {
            let Ok(mut guard) = self.hub.lock() else {
                self.finish_peer_request_err(
                    caller_token,
                    req_id,
                    CtlError::LockPoisoned.to_error_object(),
                );
                return;
            };
            let target_session = guard
                .registry()
                .get(&params.service_id)
                .filter(|svc| svc.online)
                .map(|svc| svc.session_id.clone());
            let target_tok = target_session
                .as_deref()
                .and_then(|sid| self.session_to_token.get(sid).copied())
                .filter(|tok| self.peers.contains_key(tok));
            let Some(tp) = target_tok else {
                drop(guard);
                if is_valid_service_id(&params.service_id) {
                    if let Err(err) = params.validate() {
                        self.finish_peer_request_err(caller_token, req_id, err.to_error_object());
                        return;
                    }
                    if allow_cold_start
                        && self.try_enqueue_cold_start(
                            &params.service_id,
                            caller_token,
                            req_id,
                            None,
                            ColdStartWaiterKind::StreamOpen {
                                raw_params: raw_params.to_owned(),
                            },
                        )
                    {
                        return;
                    }
                }
                self.finish_peer_request_err(
                    caller_token,
                    req_id,
                    ErrorObject::new(
                        ErrorCode::Unavailable,
                        format!("target service '{}' is offline", params.service_id),
                    )
                    .with_retryable(true),
                );
                return;
            };
            match guard.open_stream(&caller_ctx, &params) {
                Ok(b) => (b, tp),
                Err(err) => {
                    drop(guard);
                    self.finish_peer_request_err(caller_token, req_id, err.to_error_object());
                    return;
                }
            }
        };

        let stream_id = brokered.result.stream_id;
        let res_map = match to_result_map(&brokered.result) {
            Ok(m) => m,
            Err(err) => {
                if let Ok(mut guard) = self.hub.lock() {
                    let _ = guard.stream_broker.close_stream(stream_id);
                }
                self.finish_peer_request_err(caller_token, req_id, err.to_error_object());
                return;
            }
        };

        let stream_tag = stream_id.to_be_bytes();
        let handoff_result: Result<(), CtlError> = match &brokered.result.transport {
            StreamTransport::Inband => {
                let notify = StreamOpenNotify {
                    stream_id,
                    purpose: params.purpose,
                    transport: Some(StreamTransport::Inband),
                    fd_kind: None,
                    extra: params.extra,
                };
                self.enqueue_service_stream_open(target_token, &notify, None)
                    .map(|()| {
                        self.finish_peer_request_ok(caller_token, req_id, res_map);
                    })
            }
            StreamTransport::Fd | StreamTransport::Shm => {
                if let Some((caller_fd, service_fd)) = brokered.socketpair {
                    let notify = StreamOpenNotify {
                        stream_id,
                        purpose: params.purpose,
                        transport: None,
                        fd_kind: Some(StreamFdKind::Socket),
                        extra: params.extra,
                    };
                    self.enqueue_service_stream_open(target_token, &notify, Some(service_fd))
                        .map(|()| {
                            self.finish_peer_request_ok_with_fd(
                                caller_token,
                                req_id,
                                res_map,
                                stream_tag,
                                caller_fd,
                            );
                        })
                } else if let Some((_region, shm_fd)) = brokered.shm_handoff {
                    let notify = StreamOpenNotify {
                        stream_id,
                        purpose: params.purpose,
                        transport: None,
                        fd_kind: Some(StreamFdKind::Shm),
                        extra: params.extra,
                    };
                    dup_fd_cloexec(shm_fd.as_raw_fd()).and_then(|service_shm_fd| {
                        self.enqueue_service_stream_open(
                            target_token,
                            &notify,
                            Some(service_shm_fd),
                        )?;
                        self.finish_peer_request_ok_with_fd(
                            caller_token,
                            req_id,
                            res_map,
                            stream_tag,
                            shm_fd,
                        );
                        Ok(())
                    })
                } else if brokered.result.fd_kind == Some(StreamFdKind::Blob) {
                    let (already_pending, has_trailing_plain_bytes) =
                        match self.peers.get(&caller_token) {
                            Some(PeerState {
                                decoder,
                                phase: PeerPhase::Active(active),
                                ..
                            }) => (active.pending_blob.is_some(), decoder.buffered_len() > 0),
                            _ => (false, false),
                        };
                    if already_pending {
                        Err(CtlError::stream(
                            ErrorCode::TooManyInflight,
                            "a blob FD handoff is already pending on this connection",
                        ))
                    } else if has_trailing_plain_bytes {
                        // A valid `SCM_RIGHTS` sendmsg stops `read(2)` at the control-message
                        // boundary; trailing plain bytes in `decoder` mean 0 FDs were attached.
                        if let Some(peer) = self.peers.get_mut(&caller_token) {
                            peer.close_after_flush = true;
                        }
                        Err(CtlError::InvalidFrame(
                            "expected 1 FD via SCM_RIGHTS for blob stream.open, received 0 (plain trailing bytes)".into(),
                        ))
                    } else {
                        let deadline_mono_ms = self
                            .now_mono_ms()
                            .saturating_add(SLOW_CONSUMER_WRITE_DEADLINE_MS);
                        if let Some(PeerState {
                            phase: PeerPhase::Active(active),
                            ..
                        }) = self.peers.get_mut(&caller_token)
                        {
                            active.pending_blob = Some(PendingBlobHandoff {
                                req_id,
                                stream_id,
                                target_token,
                                purpose: params.purpose,
                                extra: params.extra,
                                res_map,
                                deadline_mono_ms,
                            });
                            let _ = self.try_complete_pending_blob(caller_token);
                            Ok(())
                        } else {
                            Err(CtlError::stream(
                                ErrorCode::Unavailable,
                                "caller disconnected before blob FD handoff",
                            ))
                        }
                    }
                } else {
                    self.finish_peer_request_ok(caller_token, req_id, res_map);
                    Ok(())
                }
            }
            other => Err(CtlError::stream(
                ErrorCode::UnsupportedTransport,
                format!(
                    "unsupported negotiated stream transport '{}'",
                    other.as_str()
                ),
            )),
        };

        if let Err(err) = handoff_result {
            if let Ok(mut guard) = self.hub.lock() {
                let _ = guard.stream_broker.close_stream(stream_id);
            }
            self.finish_peer_request_err(caller_token, req_id, err.to_error_object());
        }
    }

    fn try_complete_pending_blob(&mut self, caller_token: usize) -> PendingBlobStatus {
        let Some(raw_fd) = self.peers.get(&caller_token).map(|p| p.stream.as_raw_fd()) else {
            return PendingBlobStatus::Completed;
        };
        let mut marker = [0u8; 4];
        match recv_stream_fd(raw_fd, &mut marker, StreamFdKind::Blob) {
            Ok((_n, blob_fd)) => {
                let pending = match self.peers.get_mut(&caller_token) {
                    Some(PeerState {
                        phase: PeerPhase::Active(active),
                        ..
                    }) => active.pending_blob.take(),
                    _ => None,
                };
                let Some(pending) = pending else {
                    drop(blob_fd);
                    return PendingBlobStatus::Completed;
                };
                if !self.peers.contains_key(&pending.target_token) {
                    drop(blob_fd);
                    if let Ok(mut guard) = self.hub.lock() {
                        let _ = guard.stream_broker.close_stream(pending.stream_id);
                    }
                    self.finish_peer_request_err(
                        caller_token,
                        pending.req_id,
                        ErrorObject::new(
                            ErrorCode::Unavailable,
                            "target service disconnected during blob stream.open",
                        )
                        .with_retryable(true),
                    );
                    return PendingBlobStatus::Completed;
                }
                let notify = StreamOpenNotify {
                    stream_id: pending.stream_id,
                    purpose: pending.purpose,
                    transport: None,
                    fd_kind: Some(StreamFdKind::Blob),
                    extra: pending.extra,
                };
                match self.enqueue_service_stream_open(pending.target_token, &notify, Some(blob_fd))
                {
                    Ok(()) => {
                        self.finish_peer_request_ok(caller_token, pending.req_id, pending.res_map);
                    }
                    Err(err) => {
                        if let Ok(mut guard) = self.hub.lock() {
                            let _ = guard.stream_broker.close_stream(pending.stream_id);
                        }
                        self.finish_peer_request_err(
                            caller_token,
                            pending.req_id,
                            err.to_error_object(),
                        );
                    }
                }
                PendingBlobStatus::Completed
            }
            Err(CtlError::Timeout(_)) => PendingBlobStatus::Waiting,
            Err(err) => {
                let pending = match self.peers.get_mut(&caller_token) {
                    Some(PeerState {
                        phase: PeerPhase::Active(active),
                        ..
                    }) => active.pending_blob.take(),
                    _ => None,
                };
                if let Some(pending) = pending {
                    if let Ok(mut guard) = self.hub.lock() {
                        let _ = guard.stream_broker.close_stream(pending.stream_id);
                    }
                    self.finish_peer_request_err(
                        caller_token,
                        pending.req_id,
                        err.to_error_object(),
                    );
                }
                PendingBlobStatus::Completed
            }
        }
    }

    fn enqueue_service_stream_open(
        &mut self,
        target_token: usize,
        notify: &StreamOpenNotify,
        fd: Option<OwnedFd>,
    ) -> Result<(), CtlError> {
        let notify_params = notify.to_json_map()?;
        let target_max = self
            .peers
            .get(&target_token)
            .map_or(MAX_FRAME_BYTES, PeerState::max_frame_bytes);
        let bytes = encode_frame(
            &Envelope::Notify {
                method: "stream.open".into(),
                seq: None,
                ts_ms: Some(now_unix_ms()),
                params: notify_params,
            },
            target_max,
        )?;
        match fd {
            Some(fd) => {
                self.enqueue_bytes_and_fd(target_token, bytes, notify.stream_id.to_be_bytes(), fd);
            }
            None => self.enqueue_bytes(target_token, bytes),
        }
        if !self.peers.contains_key(&target_token) {
            return Err(CtlError::stream(
                ErrorCode::Unavailable,
                "target service disconnected during stream.open handoff",
            ));
        }
        Ok(())
    }

    fn cancel_peer_request(
        &mut self,
        token: usize,
        target_id: u64,
        reason: Option<&str>,
    ) -> Result<RpcCancelResult, CtlError> {
        let (res, should_emit, fwd_handle, cancelled_blob_stream) = {
            let Some(PeerState {
                phase: PeerPhase::Active(active),
                ..
            }) = self.peers.get_mut(&token)
            else {
                return Err(CtlError::stream(
                    ErrorCode::Unavailable,
                    "peer disconnected",
                ));
            };
            let (res, should_emit) = active.inflight.cancel(target_id, reason)?;
            let fwd = if should_emit {
                active.forwarded_calls.remove(&target_id)
            } else {
                None
            };
            let blob_sid = if should_emit
                && active
                    .pending_blob
                    .as_ref()
                    .is_some_and(|b| b.req_id == target_id)
            {
                active.pending_blob.take().map(|b| b.stream_id)
            } else {
                None
            };
            (res, should_emit, fwd, blob_sid)
        };

        if let Some(stream_id) = cancelled_blob_stream {
            if let Ok(mut guard) = self.hub.lock() {
                let _ = guard.stream_broker.close_stream(stream_id);
            }
        }

        if should_emit {
            for inflight in self.inflight_cold_starts.values_mut() {
                inflight
                    .waiters
                    .retain(|w| !(w.caller_token == token && w.caller_req_id == target_id));
            }
            let msg = match reason {
                Some(r) => format!("request {target_id} cancelled: {r}"),
                None => format!("request {target_id} cancelled"),
            };
            self.enqueue_envelope(
                token,
                &Envelope::ResErr {
                    id: target_id,
                    error: ErrorObject::new(ErrorCode::Cancelled, msg),
                },
            );
            if let Some(handle) = fwd_handle {
                if let Some(PeerState {
                    phase: PeerPhase::Active(target_active),
                    ..
                }) = self.peers.get_mut(&handle.target_token)
                {
                    target_active.pending.remove(&handle.target_req_id);
                }
                let mut cancel_params = Map::new();
                cancel_params.insert("target_id".into(), Value::from(handle.target_req_id));
                if let Some(r) = reason {
                    cancel_params.insert("reason".into(), Value::String(r.to_owned()));
                }
                self.enqueue_envelope(
                    handle.target_token,
                    &Envelope::Notify {
                        method: "rpc.cancel".to_owned(),
                        seq: None,
                        ts_ms: Some(now_unix_ms()),
                        params: cancel_params,
                    },
                );
            }
        }
        Ok(res)
    }

    fn complete_peer_inflight(&mut self, token: usize, id: u64) -> bool {
        let Some(PeerState {
            phase: PeerPhase::Active(active),
            ..
        }) = self.peers.get_mut(&token)
        else {
            return false;
        };
        active.forwarded_calls.remove(&id);
        active.inflight.complete(id)
    }

    fn finish_peer_request_ok(&mut self, token: usize, id: u64, result: Map<String, Value>) {
        if !self.complete_peer_inflight(token, id) {
            return;
        }
        self.enqueue_envelope(token, &Envelope::ResOk { id, result });
    }

    fn finish_peer_request_err(&mut self, token: usize, id: u64, error: ErrorObject) {
        if !self.complete_peer_inflight(token, id) {
            return;
        }
        self.enqueue_envelope(token, &Envelope::ResErr { id, error });
    }

    fn finish_peer_request_raw(&mut self, token: usize, id: u64, raw_frame: Vec<u8>) {
        if !self.complete_peer_inflight(token, id) {
            return;
        }
        self.enqueue_bytes(token, raw_frame);
    }

    fn finish_peer_request_ok_with_fd(
        &mut self,
        token: usize,
        id: u64,
        result: Map<String, Value>,
        stream_tag: [u8; 4],
        fd: OwnedFd,
    ) {
        if !self.complete_peer_inflight(token, id) {
            return;
        }
        let max_bytes = self
            .peers
            .get(&token)
            .map_or(MAX_FRAME_BYTES, PeerState::max_frame_bytes);
        if let Ok(bytes) = encode_frame(&Envelope::ResOk { id, result }, max_bytes) {
            self.enqueue_bytes_and_fd(token, bytes, stream_tag, fd);
        }
    }

    fn fail_all_waiters(&mut self, target_token: usize, service_id: &str, reason: &str) {
        let drained: Vec<PendingForward> = match self.peers.get_mut(&target_token) {
            Some(PeerState {
                phase: PeerPhase::Active(active),
                ..
            }) => active.pending.drain().map(|(_, w)| w).collect(),
            _ => return,
        };
        for waiter in drained {
            let err = ErrorObject::new(
                ErrorCode::Unavailable,
                format!("service '{service_id}' became unavailable ({reason})"),
            )
            .with_retryable(true);
            self.finish_peer_request_err(waiter.caller_token, waiter.caller_req_id, err);
        }
    }

    // A failed write (e.g. state.delta to an exiting service) can precede
    // the read of its final reply. Drain only complete, already available
    // responses for outstanding calls. Never dispatch more work on teardown.
    #[inline(never)]
    fn drain_final_replies(&mut self, peer: &mut PeerState) {
        let drained = {
            let PeerPhase::Active(active) = &mut peer.phase else {
                return;
            };
            if active.pending_blob.is_some() || active.pending.is_empty() {
                return;
            }
            let hard_cap = FRAME_HEADER_LEN
                .saturating_add(active.max_frame_bytes)
                .saturating_mul(2);
            let mut remaining = MAX_READ_BYTES_PER_TURN;
            let mut buf: Option<Vec<u8>> = None;
            let mut replies = Vec::new();
            while !active.pending.is_empty() {
                let (id, body) = match peer.decoder.next_raw_wire_frame() {
                    Ok(Some(RawWireFrame::Control(RawEnvelope::ResOk { id, result }))) => {
                        (id, Ok(result))
                    }
                    Ok(Some(RawWireFrame::Control(RawEnvelope::ResErr { id, error }))) => {
                        (id, Err(error))
                    }
                    Ok(Some(_)) => continue,
                    Ok(None) if remaining > 0 => {
                        let decoder_room =
                            hard_cap.saturating_sub(peer.decoder.buffered_len()).max(1);
                        let scratch = buf.get_or_insert_with(|| vec![0u8; READ_CHUNK_BYTES]);
                        let limit = remaining.min(scratch.len()).min(decoder_room);
                        // A closed, stalled or malformed stream takes the usual
                        // unavailable path below for every unresolved request.
                        let Ok(n) = peer.stream.read(&mut scratch[..limit]) else {
                            break;
                        };
                        if n == 0 || peer.decoder.push(&scratch[..n]).is_err() {
                            break;
                        }
                        remaining -= n;
                        continue;
                    }
                    Ok(None) | Err(_) => break,
                };
                if let Some(waiter) = active.pending.remove(&id) {
                    replies.push((waiter, body));
                }
            }
            replies
        };
        for (waiter, body) in drained {
            self.deliver_forwarded_response(waiter, body);
        }
    }

    fn disconnect_peer(&mut self, token: usize) {
        self.close_peer(token, false);
    }

    fn close_peer(&mut self, token: usize, write_failed: bool) {
        for inflight in self.inflight_cold_starts.values_mut() {
            inflight.waiters.retain(|w| w.caller_token != token);
        }
        let Some(mut peer) = self.peers.remove(&token) else {
            return;
        };
        self.reactor
            .deregister_peer(peer.stream.as_raw_fd(), peer.write_armed);
        self.session_to_token.remove(&peer.session_id);
        if write_failed {
            self.drain_final_replies(&mut peer);
        }

        if let PeerPhase::Active(active) = peer.phase {
            for (_, handle) in active.forwarded_calls {
                if let Some(PeerState {
                    phase: PeerPhase::Active(target_active),
                    ..
                }) = self.peers.get_mut(&handle.target_token)
                {
                    target_active.pending.remove(&handle.target_req_id);
                }
            }
            let svc_label = active.ctx.service_id.as_deref().unwrap_or("peer");
            for (_, waiter) in active.pending {
                let err = ErrorObject::new(
                    ErrorCode::Unavailable,
                    format!("service '{svc_label}' became unavailable (disconnected)"),
                )
                .with_retryable(true);
                self.finish_peer_request_err(waiter.caller_token, waiter.caller_req_id, err);
            }
            if let Ok(mut guard) = self.hub.lock() {
                let _ = guard.cleanup_session(&active.ctx);
            }
            self.flush_hub_subscriptions();
        }
    }

    fn enqueue_envelope(&mut self, token: usize, env: &Envelope) {
        let max_bytes = self
            .peers
            .get(&token)
            .map_or(MAX_FRAME_BYTES, PeerState::max_frame_bytes);
        if let Ok(bytes) = encode_frame(env, max_bytes) {
            self.enqueue_bytes(token, bytes);
        }
    }

    fn enqueue_bytes(&mut self, token: usize, data: Vec<u8>) {
        let overflowed = match self.peers.get_mut(&token) {
            Some(peer) => {
                if peer.outbound_bytes.saturating_add(data.len()) > MAX_OUTBOUND_QUEUE_BYTES {
                    true
                } else {
                    peer.outbound_bytes = peer.outbound_bytes.saturating_add(data.len());
                    peer.outbound
                        .push_back(OutboundItem::Bytes { data, offset: 0 });
                    false
                }
            }
            None => return,
        };
        if overflowed {
            self.disconnect_peer(token);
            return;
        }
        self.flush_peer_outbound(token);
    }

    fn enqueue_bytes_and_fd(&mut self, token: usize, data: Vec<u8>, tag: [u8; 4], fd: OwnedFd) {
        let overflowed = match self.peers.get_mut(&token) {
            Some(peer) => {
                if peer.outbound_bytes.saturating_add(data.len()) > MAX_OUTBOUND_QUEUE_BYTES {
                    true
                } else {
                    peer.outbound_bytes = peer.outbound_bytes.saturating_add(data.len());
                    peer.outbound
                        .push_back(OutboundItem::Bytes { data, offset: 0 });
                    peer.outbound.push_back(OutboundItem::FdHandoff { tag, fd });
                    false
                }
            }
            None => return,
        };
        if overflowed {
            self.disconnect_peer(token);
            return;
        }
        self.flush_peer_outbound(token);
    }

    fn flush_peer_outbound(&mut self, token: usize) {
        let now_mono_ms = self.now_mono_ms();
        let (should_disconnect, write_failed, fd_and_arm) = {
            let Some(peer) = self.peers.get_mut(&token) else {
                return;
            };
            let mut failed = false;
            while let Some(front) = peer.outbound.front_mut() {
                match front {
                    OutboundItem::Bytes { data, offset } => {
                        match peer.stream.write(&data[*offset..]) {
                            Ok(0) => {
                                failed = true;
                                break;
                            }
                            Ok(n) => {
                                *offset = offset.saturating_add(n);
                                peer.outbound_bytes = peer.outbound_bytes.saturating_sub(n);
                                peer.write_blocked_since_ms = None;
                                if *offset >= data.len() {
                                    let _ = peer.outbound.pop_front();
                                }
                            }
                            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                                peer.write_blocked_since_ms.get_or_insert(now_mono_ms);
                                break;
                            }
                            Err(_) => {
                                failed = true;
                                break;
                            }
                        }
                    }
                    OutboundItem::FdHandoff { tag, fd } => {
                        match send_stream_fd(peer.stream.as_raw_fd(), tag, fd.as_fd()) {
                            Ok(_) => {
                                peer.write_blocked_since_ms = None;
                                let _ = peer.outbound.pop_front();
                            }
                            Err(CtlError::Timeout(_)) => {
                                peer.write_blocked_since_ms.get_or_insert(now_mono_ms);
                                break;
                            }
                            Err(_) => {
                                failed = true;
                                break;
                            }
                        }
                    }
                }
            }
            let want_write = !peer.outbound.is_empty();
            if !want_write {
                peer.write_blocked_since_ms = None;
            }
            let should_close = failed || (peer.close_after_flush && !want_write);
            let arm_change = if !should_close && want_write != peer.write_armed {
                peer.write_armed = want_write;
                Some((peer.stream.as_raw_fd(), want_write))
            } else {
                None
            };
            (should_close, failed, arm_change)
        };

        if should_disconnect {
            self.close_peer(token, write_failed);
            return;
        }
        if let Some((fd, want_write)) = fd_and_arm {
            if self
                .reactor
                .set_peer_writable(fd, token, want_write)
                .is_err()
            {
                self.disconnect_peer(token);
            }
        }
    }

    /// Drains queued `state.delta`, `event.emit`, and `log.record` items per subscriber and
    /// enqueues them onto non-blocking peer outbound buffers with `hub.lock()` dropped before I/O.
    fn flush_hub_subscriptions(&mut self) {
        let subscribers: Vec<(usize, u64, usize)> = self
            .peers
            .iter()
            .filter_map(|(&tok, p)| match &p.phase {
                PeerPhase::Active(a) => Some((tok, a.ctx.subscriber_id, a.max_frame_bytes)),
                PeerPhase::Handshaking { .. } => None,
            })
            .collect();
        if subscribers.is_empty() {
            return;
        }
        let _metric = owo_ctl::metrics::span("owod", "hub.flush_subscriptions");

        let mut encoded_batches: Vec<(usize, Vec<Vec<u8>>)> = Vec::new();
        if let Ok(mut guard) = self.hub.lock() {
            let hub_epoch = guard.hub_epoch();
            for (token, sub_id, max_frame_bytes) in subscribers {
                let mut batch = Vec::new();
                for item in guard.drain_state_watcher(sub_id) {
                    match item {
                        StateDelivery::Delta(d) => {
                            push_notify_delivery(&mut batch, "state.delta", d.seq, &d);
                        }
                        StateDelivery::Lagged(l) => {
                            push_notify_delivery(&mut batch, "state.lagged", l.seq, &l);
                        }
                    }
                }
                for item in guard.drain_event_subscriber(sub_id) {
                    match item {
                        EventDelivery::Event(e) => {
                            push_notify_delivery(&mut batch, "event.emit", e.seq, &e);
                        }
                        EventDelivery::Lagged(l) => {
                            push_notify_delivery(&mut batch, "event.lagged", l.seq, &l);
                        }
                    }
                }
                for item in guard.drain_log_subscriber(sub_id) {
                    match item {
                        LogSubscriptionItem::Record(r) => {
                            push_notify_delivery(&mut batch, "log.record", Some(r.seq), &r);
                        }
                        LogSubscriptionItem::Lagged(l) => {
                            let mut lagged = l.to_wire_event_lagged();
                            lagged.hub_epoch = Some(hub_epoch);
                            lagged.seq = Some(l.last_missed_seq);
                            push_notify_delivery(&mut batch, "log.lagged", lagged.seq, &lagged);
                        }
                    }
                }
                if !batch.is_empty() {
                    let frames: Vec<Vec<u8>> = batch
                        .iter()
                        .filter_map(|env| encode_frame(env, max_frame_bytes).ok())
                        .collect();
                    if !frames.is_empty() {
                        encoded_batches.push((token, frames));
                    }
                }
            }
        }

        for (token, frames) in encoded_batches {
            for frame in frames {
                self.enqueue_bytes(token, frame);
                if !self.peers.contains_key(&token) {
                    break;
                }
            }
        }
    }
}

fn resolve_launchable_spec(
    registry: &ServiceRegistry,
    service_id: &str,
) -> Result<ComponentLaunchSpec, CtlError> {
    if let Some(spec) = registry.launch_spec(service_id) {
        if spec.is_launchable() {
            return Ok(spec.clone());
        }
        return Err(cold_start_error(
            ErrorCode::Unavailable,
            service_id,
            "cold_start_unsupported",
            &format!("component '{service_id}' does not declare a launchable target"),
            None,
            "owo doctor",
        ));
    }
    if registry.component_info(service_id).is_some() {
        return Err(cold_start_error(
            ErrorCode::Unavailable,
            service_id,
            "cold_start_unsupported",
            &format!("component '{service_id}' does not declare a launch spec"),
            None,
            "owo doctor",
        ));
    }
    Err(cold_start_error(
        ErrorCode::Unavailable,
        service_id,
        "unknown_component",
        &format!("component '{service_id}' is not discovered in any component manifest root"),
        None,
        "owo component list",
    ))
}

fn extract_offline_service_id(err: &CtlError) -> Option<String> {
    let CtlError::Remote(obj) = err else {
        return None;
    };
    if obj.code != ErrorCode::Unavailable {
        return None;
    }
    let data = obj.data.as_ref()?;
    if data.get("reason").and_then(Value::as_str) != Some("offline") {
        return None;
    }
    data.get("service_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn cold_start_error(
    code: ErrorCode,
    service_id: &str,
    reason: &str,
    message: &str,
    stderr_tail: Option<&str>,
    recovery_cmd: &str,
) -> CtlError {
    let mut data = Map::new();
    data.insert("service_id".into(), Value::String(service_id.to_owned()));
    data.insert("reason".into(), Value::String(reason.to_owned()));
    data.insert(
        "recovery_cmd".into(),
        Value::String(recovery_cmd.to_owned()),
    );
    if let Some(tail) = stderr_tail.filter(|s| !s.is_empty()) {
        data.insert("stderr_tail".into(), Value::String(tail.to_owned()));
    }
    let obj = ErrorObject::new(code, message)
        .with_retryable(matches!(code, ErrorCode::Timeout | ErrorCode::Unavailable))
        .with_data(data);
    CtlError::Remote(obj)
}

fn is_worker_offloaded_method(method: &str) -> bool {
    matches!(
        method,
        "service.component.rescan"
            | "log.query"
            | "config.get"
            | "config.set"
            | "config.reload"
            | "config.export"
            | "config.import_batch"
            | "config.history"
            | "config.tag"
            | "config.undo"
            | "config.rollback"
            | "config.workspace_set"
            | "config.workspace_list"
            | "config.workspace_resolve"
    )
}

fn push_notify_delivery<T: Serialize>(
    out: &mut Vec<Envelope>,
    method: &str,
    seq: Option<u64>,
    payload: &T,
) {
    if let Ok(params) = to_result_map(payload) {
        out.push(Envelope::Notify {
            method: method.to_owned(),
            seq,
            ts_ms: Some(now_unix_ms()),
            params,
        });
    }
}

fn forbid_product_global_config(role: PeerRole, method: &str) -> Result<(), CtlError> {
    if role == PeerRole::Product {
        return Err(CtlError::stream(
            ErrorCode::Forbidden,
            format!("product role cannot invoke global '{method}'"),
        ));
    }
    Ok(())
}

fn config_outcome_to_map(outcome: &ConfigWriteOutcome) -> Result<Map<String, Value>, CtlError> {
    let mut out = Map::new();
    out.insert("config_rev".into(), Value::from(outcome.config_rev));
    out.insert("batch_id".into(), Value::String(outcome.batch_id.clone()));
    out.insert(
        "changed_keys".into(),
        Value::Array(
            outcome
                .changed_keys
                .iter()
                .cloned()
                .map(Value::String)
                .collect(),
        ),
    );
    out.insert("no_op".into(), Value::Bool(outcome.no_op));
    out.insert("dry_run".into(), Value::Bool(outcome.dry_run));
    if let Some(ref origin) = outcome.origin_client_id {
        out.insert("origin_client_id".into(), Value::String(origin.clone()));
    }
    Ok(out)
}

fn parse_params<T: for<'de> Deserialize<'de>>(
    params: Map<String, Value>,
    method: &str,
) -> Result<T, CtlError> {
    serde_json::from_value(Value::Object(params))
        .map_err(|err| CtlError::InvalidParams(format!("invalid {method} params: {err}")))
}

fn to_result_map<T: Serialize>(value: &T) -> Result<Map<String, Value>, CtlError> {
    match serde_json::to_value(value) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(CtlError::InvalidFrame(
            "expected RPC result to serialize as JSON object".into(),
        )),
        Err(err) => Err(CtlError::InvalidFrame(format!(
            "failed to serialize RPC result: {err}"
        ))),
    }
}

fn config_err_to_ctl(err: ConfigStoreError) -> CtlError {
    if let ConfigStoreError::Conflict {
        current_rev,
        ref conflicting_keys,
        ..
    } = err
    {
        let mut data = Map::new();
        data.insert("current_rev".into(), Value::from(current_rev));
        data.insert(
            "conflicting_keys".into(),
            Value::Array(
                conflicting_keys
                    .iter()
                    .map(|k| Value::String(k.clone()))
                    .collect(),
            ),
        );
        return CtlError::Remote(
            ErrorObject::new(ErrorCode::Conflict, err.to_string()).with_data(data),
        );
    }
    CtlError::stream(err.error_code(), err.to_string())
}

fn log_err_to_ctl(err: LogStoreError) -> CtlError {
    CtlError::stream(err.error_code(), err.to_string())
}

fn generate_hub_epoch() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |d| u64::try_from(d.as_nanos()).unwrap_or(1));
    let pid = u64::from(std::process::id());
    (nanos ^ (pid.wrapping_mul(0x9E37_79B9_7F4A_7C15))).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use owo_ctl::{
        read_frame, AbilityManifest, ClientIdentity, CtlClient, HelloParams, FEATURE_RPC_CANCEL,
        FEATURE_SCM_RIGHTS, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
        PROTOCOL_VERSION_STR,
    };
    use std::fs;

    fn test_tmp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/owohub-{}-{tag}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn hub_server_flushes_live_state_event_and_log_subscriptions(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = test_tmp_dir("live-fanout")?;
        let sock = dir.join("owod.sock");
        let hub = MicrokernelHub::open(HubConfig::in_dir(&dir))?;
        let mut server = HubServer::bind(&sock, hub)?;

        let mut subscriber = CtlClient::connect_with_policy(
            &sock,
            Duration::from_secs(2),
            &PeerAuthPolicy::default(),
        )?;
        let _ = subscriber.handshake(&HelloParams {
            protocol: PROTOCOL_NAME.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Client,
            client: ClientIdentity {
                service_id: None,
                version: "2.0.0".to_owned(),
                pid: std::process::id().max(1),
                instance_id: "sub-test".to_owned(),
            },
            capabilities: vec!["state".into(), "events".into()],
            features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
            required_features: Vec::new(),
        })?;
        let _ = subscriber.call(
            "state.watch",
            to_result_map(&StateWatchParams {
                service_id: None,
                key: None,
                host_id: None,
                hub_epoch: None,
                since_seq: None,
            })?,
        )?;
        let _ = subscriber.call(
            "events.subscribe",
            to_result_map(&EventSubscribeParams {
                topics: vec!["hw.input.key".to_owned()],
                hub_epoch: None,
                since_seq: None,
                extra: Map::new(),
            })?,
        )?;
        let _ = subscriber.call("log.subscribe", Map::new())?;
        let mut sub_stream = subscriber.into_inner();
        sub_stream.set_read_timeout(Some(Duration::from_secs(2)))?;

        let mut producer = CtlClient::connect_with_policy(
            &sock,
            Duration::from_secs(2),
            &PeerAuthPolicy::default(),
        )?;
        let _ = producer.handshake(&HelloParams {
            protocol: PROTOCOL_NAME.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Product,
            client: ClientIdentity {
                service_id: Some("hw".to_owned()),
                version: "2.0.0".to_owned(),
                pid: std::process::id().max(1),
                instance_id: "prod-test".to_owned(),
            },
            capabilities: vec!["state.publish".into(), "events.emit".into()],
            features: vec![FEATURE_RPC_CANCEL.into()],
            required_features: Vec::new(),
        })?;
        let mut abilities = AbilityManifest::default();
        abilities.events.push(owo_ctl::EventSpec {
            topic: "hw.input.key".to_owned(),
            description: "Hardware pad key".to_owned(),
            payload_schema: None,
            extra: Map::new(),
        });
        let reg = RegisterParams {
            service_id: "hw".to_owned(),
            version: "2.0.0".to_owned(),
            pid: std::process::id().max(1),
            host_id: None,
            capabilities: vec!["state.publish".into(), "events.emit".into()],
            abilities,
            extra: Map::new(),
        };
        let _ = producer.call("service.register", to_result_map(&reg)?)?;

        let mut state_payload = Map::new();
        state_payload.insert("active".into(), Value::Bool(true));
        let _ = producer.call(
            "state.publish",
            to_result_map(&StatePublishParams {
                service_id: "hw".to_owned(),
                key: "hw.display_active".to_owned(),
                summary_state: Some(owo_ctl::SummaryState::Idle),
                payload: state_payload,
                host_id: None,
            })?,
        )?;

        let mut key_payload = Map::new();
        key_payload.insert("key_id".into(), Value::String("k1".into()));
        key_payload.insert("pressed".into(), Value::Bool(true));
        let _ = producer.call(
            "events.emit",
            to_result_map(&EventEmitParams {
                topic: "hw.input.key".to_owned(),
                source_service: "hw".to_owned(),
                payload: key_payload,
                hub_epoch: None,
                seq: None,
                origin_host: None,
                hop_count: None,
            })?,
        )?;

        let mut log_params = Map::new();
        log_params.insert("service".into(), Value::String("macros".into()));
        log_params.insert("kind".into(), Value::String("event".into()));
        log_params.insert("message".into(), Value::String("macro.fired".into()));
        let mut log_payload = Map::new();
        log_payload.insert("event".into(), Value::String("macro.fired".into()));
        log_params.insert("payload".into(), Value::Object(log_payload));
        let _ = producer.call("log.emit", log_params)?;

        let mut got_methods = Vec::new();
        for _ in 0..3 {
            let env = read_frame(&mut sub_stream, MAX_FRAME_BYTES)?;
            if let Envelope::Notify { method, .. } = env {
                got_methods.push(method);
            }
        }
        assert!(
            got_methods.contains(&"state.delta".to_owned()),
            "got: {got_methods:?}"
        );
        assert!(
            got_methods.contains(&"event.emit".to_owned()),
            "got: {got_methods:?}"
        );
        assert!(
            got_methods.contains(&"log.record".to_owned()),
            "got: {got_methods:?}"
        );

        drop(producer);
        drop(sub_stream);
        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn debug_metric_sample_persists_into_owo_log_db_and_queries_via_fts5(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = test_tmp_dir("debug-metric-log")?;
        let mut hub = MicrokernelHub::open(HubConfig::in_dir(&dir))?;
        let mut cli_ctx = SessionContext {
            session_id: "sess-metric".into(),
            client_id: "cli-metric".into(),
            subscriber_id: 1,
            role: PeerRole::Client,
            service_id: None,
            owner: OwnerIdentity::new(std::process::id() as i32, 1),
            direct_local_socket: true,
            negotiated_features: Vec::new(),
            peer_code_signing: None,
            protocol_version: None,
            negotiated_protocol_version: None,
            protocol_compat: None,
        };
        let sample = owo_ctl::MetricSample {
            service: "owod".into(),
            name: "rpc.dispatch".into(),
            value: owo_ctl::MetricValue::TimingUs { duration_us: 137 },
            ts_mono_ns: 99_000,
            fields: owo_ctl::metrics::field("method", "service.list"),
        };
        let _seq = hub.record_metric_to_log_store(&sample)?;

        let mut query = Map::new();
        query.insert("fts_query".into(), Value::String("rpc".into()));
        let res = hub.dispatch_request(&mut cli_ctx, "log.query", query)?;
        let records = res
            .get("records")
            .and_then(Value::as_array)
            .ok_or("missing log.query records")?;
        assert!(
            records.iter().any(|r| {
                r.get("message").and_then(Value::as_str) == Some("metric.rpc.dispatch")
                    && r.get("payload")
                        .and_then(|p| p.get("duration_us"))
                        .and_then(Value::as_u64)
                        == Some(137)
            }),
            "expected metric.rpc.dispatch with duration_us=137 in owo-log.db, got: {records:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn health_snapshot_includes_hub_pid_and_log_unsubscribe_clears_subscription(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = test_tmp_dir("health-pid-log-unsub")?;
        let mut hub = MicrokernelHub::open(HubConfig::in_dir(&dir))?;
        let mut cli_ctx = SessionContext {
            session_id: "sess-health".into(),
            client_id: "cli-health".into(),
            subscriber_id: 77,
            role: PeerRole::Client,
            service_id: None,
            owner: OwnerIdentity::new(std::process::id() as i32, 1),
            direct_local_socket: true,
            negotiated_features: Vec::new(),
            peer_code_signing: None,
            protocol_version: None,
            negotiated_protocol_version: None,
            protocol_compat: None,
        };

        // 1. HubHealthSnapshot & `service.health` RPC both expose live `hub_pid`.
        let snap = hub.health_snapshot()?;
        assert_eq!(snap.hub_pid, std::process::id());
        let health_map = hub.dispatch_request(&mut cli_ctx, "service.health", Map::new())?;
        assert_eq!(
            health_map.get("hub_pid").and_then(Value::as_u64),
            Some(u64::from(std::process::id()))
        );

        // 2. `log.subscribe` -> `has_log_subscribers() == true`; `log.unsubscribe` -> `false`.
        assert!(!hub.has_log_subscribers());
        let sub_res = hub.dispatch_request(&mut cli_ctx, "log.subscribe", Map::new())?;
        assert_eq!(sub_res.get("subscribed"), Some(&Value::Bool(true)));
        assert!(hub.has_log_subscribers());

        let unsub_res = hub.dispatch_request(&mut cli_ctx, "log.unsubscribe", Map::new())?;
        assert_eq!(unsub_res.get("unsubscribed"), Some(&Value::Bool(true)));
        assert!(!hub.has_log_subscribers());

        // Idempotent second `log.unsubscribe` returns `unsubscribed: false` cleanly.
        let unsub_again = hub.dispatch_request(&mut cli_ctx, "log.unsubscribe", Map::new())?;
        assert_eq!(unsub_again.get("unsubscribed"), Some(&Value::Bool(false)));

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn check_launchctl_env_and_system_launcher_forbid_launchctl() {
        assert!(check_launchctl_env(None).is_ok());
        assert!(check_launchctl_env(Some(OsStr::new(""))).is_ok());
        let forbid_err = check_launchctl_env(Some(OsStr::new("forbid")));
        assert!(forbid_err.is_err());
        assert!(forbid_err
            .err()
            .map(|f| f.message)
            .unwrap_or_default()
            .contains("OWO_LAUNCHCTL=forbid"));
        assert!(check_launchctl_env(Some(OsStr::new("bogus"))).is_err());

        let launcher = SystemComponentLauncher::new();
        let spec = ComponentLaunchSpec {
            label: Some("dev.owo.buddyd".to_owned()),
            bin_rel: None,
            executable_rel: None,
            bundle_name: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            keep_alive: crate::registry::KeepAlivePolicy::Bool(true),
            run_at_load: false,
            on_demand: true,
            process_type: crate::registry::ProcessType::default(),
            associated_bundle_identifiers: Vec::new(),
            owning_root: PathBuf::from("/tmp"),
            app_bundle_path: None,
        };
        let start_res = launcher.start_component_with_launchctl_env(
            "buddy",
            &spec,
            None,
            Some(OsStr::new("forbid")),
        );
        assert!(
            matches!(&start_res, Err(f) if f.message.contains("OWO_LAUNCHCTL=forbid")),
            "expected OWO_LAUNCHCTL=forbid to block start_component, got {start_res:?}"
        );
        let stop_res = launcher.stop_component_with_launchctl_env(
            "buddy",
            Some(&spec),
            None,
            Some(OsStr::new("forbid")),
        );
        assert!(
            matches!(&stop_res, Err(f) if f.message.contains("OWO_LAUNCHCTL=forbid")),
            "expected OWO_LAUNCHCTL=forbid to block stop_component, got {stop_res:?}"
        );
        let bogus_res = launcher.start_component_with_launchctl_env(
            "buddy",
            &spec,
            None,
            Some(OsStr::new("bogus")),
        );
        assert!(
            matches!(&bogus_res, Err(f) if f.message.contains("unsupported OWO_LAUNCHCTL")),
            "expected unrecognized OWO_LAUNCHCTL value to fail closed, got {bogus_res:?}"
        );
    }

    #[test]
    fn system_launcher_forbids_app_bundle_launch_under_forbid_env() {
        let launcher = SystemComponentLauncher::new();
        let fake_root =
            PathBuf::from("/tmp").join(format!("owo-forbid-bundle-test-{}", std::process::id()));
        let fake_bundle = fake_root.join("OwO Fake.app");
        let _ = fs::remove_dir_all(&fake_root);
        let created = fs::create_dir_all(&fake_bundle);
        assert!(created.is_ok(), "create temp fake .app dir: {created:?}");

        let explicit_bundle_spec = ComponentLaunchSpec {
            label: None,
            bin_rel: None,
            executable_rel: None,
            bundle_name: Some("OwO Fake.app".to_owned()),
            args: Vec::new(),
            env: BTreeMap::new(),
            keep_alive: crate::registry::KeepAlivePolicy::Bool(false),
            run_at_load: false,
            on_demand: true,
            process_type: crate::registry::ProcessType::default(),
            associated_bundle_identifiers: Vec::new(),
            owning_root: fake_bundle.clone(),
            app_bundle_path: Some(fake_bundle.clone()),
        };

        let forbid_res = launcher.start_component_with_launchctl_env(
            "buddy",
            &explicit_bundle_spec,
            None,
            Some(OsStr::new("forbid")),
        );
        assert!(
            matches!(&forbid_res, Err(f) if f.message.contains("OWO_LAUNCHCTL=forbid")),
            "expected OWO_LAUNCHCTL=forbid to block .app LaunchServices launch, got {forbid_res:?}"
        );

        let bogus_res = launcher.start_component_with_launchctl_env(
            "buddy",
            &explicit_bundle_spec,
            None,
            Some(OsStr::new("bogus")),
        );
        assert!(
            matches!(&bogus_res, Err(f) if f.message.contains("unsupported OWO_LAUNCHCTL")),
            "expected unrecognized OWO_LAUNCHCTL value to fail closed on .app launch, got {bogus_res:?}"
        );

        // Also fail closed on `bundle_name`-only specs before touching host `/Applications`.
        let named_bundle_spec = ComponentLaunchSpec {
            label: None,
            bin_rel: None,
            executable_rel: None,
            bundle_name: Some("OwO Buddy.app".to_owned()),
            args: Vec::new(),
            env: BTreeMap::new(),
            keep_alive: crate::registry::KeepAlivePolicy::Bool(false),
            run_at_load: false,
            on_demand: true,
            process_type: crate::registry::ProcessType::default(),
            associated_bundle_identifiers: Vec::new(),
            owning_root: PathBuf::from("/tmp"),
            app_bundle_path: None,
        };
        let named_forbid = launcher.start_component_with_launchctl_env(
            "buddy",
            &named_bundle_spec,
            None,
            Some(OsStr::new("forbid")),
        );
        assert!(
            matches!(&named_forbid, Err(f) if f.message.contains("OWO_LAUNCHCTL=forbid")),
            "expected OWO_LAUNCHCTL=forbid to block bundle_name launch, got {named_forbid:?}"
        );

        let _ = fs::remove_dir_all(&fake_root);
    }

    #[test]
    fn launch_helpers_enforce_kickstart_k_bundle_trust_and_open_env_forwarding() {
        // 1. launchctl kickstart must pass `-k` so hung LaunchAgents are killed and restarted.
        assert_eq!(
            launchctl_kickstart_args("gui/501/dev.owo.ptyd"),
            ["kickstart", "-k", "gui/501/dev.owo.ptyd"]
        );

        // 2. verify_launch_bundle owner/mode policy aligns with owo_ctl::manifest for `/Applications/OwO *.app`.
        let sys_owo = Path::new("/Applications/OwO Buddy.app");
        let sys_other = Path::new("/Applications/Other.app");
        let tmp_owo = Path::new("/tmp/OwO Buddy.app");
        assert!(check_launch_bundle_owner_and_mode(sys_owo, 0, 0o755, 501).is_ok());
        assert!(check_launch_bundle_owner_and_mode(sys_owo, 501, 0o755, 501).is_ok());
        assert!(check_launch_bundle_owner_and_mode(sys_owo, 0, 0o775, 501).is_err());
        assert!(check_launch_bundle_owner_and_mode(sys_other, 0, 0o755, 501).is_err());
        assert!(check_launch_bundle_owner_and_mode(tmp_owo, 0, 0o755, 501).is_err());
        assert!(check_launch_bundle_owner_and_mode(tmp_owo, 501, 0o755, 501).is_ok());

        // 3. `/usr/bin/open` forwards non-default `OWO_HOME` and `OWO_CTL_SOCK` via `--env`.
        let args = build_open_bundle_args(
            sys_owo,
            Some(OsStr::new("/tmp/custom-owo")),
            Some(Path::new("/tmp/custom-owo/global/run/owod.sock")),
        );
        let expected: Vec<OsString> = vec![
            OsString::from("-g"),
            OsString::from("--env"),
            OsString::from("OWO_HOME=/tmp/custom-owo"),
            OsString::from("--env"),
            OsString::from("OWO_CTL_SOCK=/tmp/custom-owo/global/run/owod.sock"),
            OsString::from("-a"),
            OsString::from("/Applications/OwO Buddy.app"),
        ];
        assert_eq!(args, expected);

        let minimal = build_open_bundle_args(sys_owo, None, None);
        assert_eq!(
            minimal,
            vec![
                OsString::from("-g"),
                OsString::from("-a"),
                OsString::from("/Applications/OwO Buddy.app"),
            ]
        );
    }

    #[test]
    fn inband_stream_open_encode_error_closes_stream_and_returns_err(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use owo_ctl::read_frame;

        let dir = std::env::temp_dir().join(format!("owod-530-inband-err-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let sock_path = dir.join("owod.sock");

        let mut hub_inner = MicrokernelHub::open(HubConfig::in_dir(&dir))?;
        let pid_i32 = i32::try_from(std::process::id())?;
        let mut target_ctx = SessionContext {
            session_id: "sess-target".into(),
            client_id: "print-target".into(),
            subscriber_id: 1,
            role: PeerRole::Product,
            service_id: Some("print".into()),
            owner: OwnerIdentity::new(pid_i32, 1),
            direct_local_socket: true,
            negotiated_features: Vec::new(),
            peer_code_signing: None,
            protocol_version: None,
            negotiated_protocol_version: None,
            protocol_compat: None,
        };
        let reg = RegisterParams {
            service_id: "print".into(),
            version: "2.0.0".into(),
            pid: std::process::id(),
            host_id: None,
            capabilities: vec!["streams".into()],
            abilities: owo_ctl::AbilityManifest::default(),
            extra: Map::new(),
        };
        let Value::Object(reg_map) = serde_json::to_value(&reg)? else {
            return Err("register params did not serialize to object".into());
        };
        let _ = hub_inner.dispatch_request(&mut target_ctx, "service.register", reg_map)?;

        let caller_ctx = SessionContext {
            session_id: "sess-caller".into(),
            client_id: "mux-caller".into(),
            subscriber_id: 2,
            role: PeerRole::Client,
            service_id: None,
            owner: OwnerIdentity::new(pid_i32, 2),
            direct_local_socket: true,
            negotiated_features: Vec::new(),
            peer_code_signing: None,
            protocol_version: None,
            negotiated_protocol_version: None,
            protocol_compat: None,
        };

        let listener = CtlUnixListener::bind(&sock_path)?;
        let (reactor, waker) = Reactor::new(listener.as_raw_fd(), None)?;
        let hub = Arc::new(Mutex::new(hub_inner));
        let worker_completed = Arc::new(AtomicU64::new(0));
        let worker_pool = WorkerPool::start(waker.clone())?;
        let control = Arc::new(ReactorControl {
            shutdown: AtomicBool::new(false),
            commands: Mutex::new(VecDeque::new()),
            waker,
            wakeup_count: AtomicU64::new(0),
            worker_completed,
        });

        let (caller_hub_sock, mut caller_client_sock) = UnixStream::pair()?;
        let (target_hub_sock, mut target_client_sock) = UnixStream::pair()?;
        caller_hub_sock.set_nonblocking(true)?;
        target_hub_sock.set_nonblocking(true)?;
        caller_client_sock.set_read_timeout(Some(Duration::from_secs(2)))?;
        target_client_sock.set_nonblocking(true)?;

        let mut caller_inflight = InflightTracker::new();
        caller_inflight.track_incoming(41)?;
        let caller_token = TOKEN_PEER_BASE;
        let target_token = TOKEN_PEER_BASE + 1;
        let mut peers = HashMap::new();
        peers.insert(
            caller_token,
            PeerState {
                seq_num: 1,
                session_id: "sess-caller".into(),
                stream: caller_hub_sock,
                decoder: FrameDecoder::new(MAX_FRAME_BYTES),
                outbound: VecDeque::new(),
                outbound_bytes: 0,
                write_armed: false,
                write_blocked_since_ms: None,
                close_after_flush: false,
                phase: PeerPhase::Active(Box::new(ActivePeer {
                    ctx: caller_ctx,
                    max_frame_bytes: MAX_FRAME_BYTES,
                    next_even_id: 2,
                    inflight: caller_inflight,
                    pending: HashMap::new(),
                    forwarded_calls: HashMap::new(),
                    pending_blob: None,
                    registered_service: None,
                })),
            },
        );
        peers.insert(
            target_token,
            PeerState {
                seq_num: 2,
                session_id: "sess-target".into(),
                stream: target_hub_sock,
                decoder: FrameDecoder::new(64),
                outbound: VecDeque::new(),
                outbound_bytes: 0,
                write_armed: false,
                write_blocked_since_ms: None,
                close_after_flush: false,
                phase: PeerPhase::Active(Box::new(ActivePeer {
                    ctx: target_ctx,
                    max_frame_bytes: 64,
                    next_even_id: 2,
                    inflight: InflightTracker::new(),
                    pending: HashMap::new(),
                    forwarded_calls: HashMap::new(),
                    pending_blob: None,
                    registered_service: Some("print".into()),
                })),
            },
        );

        let mut session_to_token = HashMap::new();
        session_to_token.insert("sess-caller".into(), caller_token);
        session_to_token.insert("sess-target".into(), target_token);

        let mut runtime = ReactorRuntime {
            listener,
            reactor,
            hub: Arc::clone(&hub),
            control,
            worker_pool,
            peers,
            session_to_token,
            inflight_cold_starts: HashMap::new(),
            next_seq: 3,
            next_token: TOKEN_PEER_BASE + 2,
        };

        let raw_params = serde_json::json!({
            "service_id": "print",
            "purpose": "print_camera",
            "transports": ["inband"],
            "device_id": "x1c-too-large-for-64b-target"
        })
        .to_string();
        runtime.dispatch_live_stream_open(caller_token, 41, &raw_params, false);

        // Caller MUST receive explicit ResErr(FrameTooLarge) rather than silent drop + ResOk.
        let reply = read_frame(&mut caller_client_sock, MAX_FRAME_BYTES)?;
        match reply {
            Envelope::ResErr { id: 41, error } => {
                assert_eq!(error.code, ErrorCode::FrameTooLarge);
            }
            other => {
                return Err(format!("expected ResErr(FrameTooLarge), got {other:?}").into());
            }
        }

        // Stream broker slot MUST have been closed on error (0 active streams remain).
        let active_count = hub
            .lock()
            .map_err(|_| "hub lock poisoned")?
            .stream_broker
            .active_count_for_session("sess-caller");
        assert_eq!(
            active_count, 0,
            "failed inband stream.open encode must close allocated stream_id"
        );

        // Target MUST NOT receive any notification frame.
        assert!(
            runtime
                .peers
                .get(&target_token)
                .is_some_and(|p| p.outbound.is_empty()),
            "target outbound queue must remain empty on encode failure"
        );
        let mut target_probe = [0u8; 16];
        let read_res = target_client_sock.read(&mut target_probe);
        assert!(
            matches!(read_res, Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
            "target must receive no frame on encode failure, got {read_res:?}"
        );

        runtime.shutdown();
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
