use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;

use owo_ctl::{
    resolve_current_build_peer_auth, resolve_socket_path, set_fd_cloexec, CtlUnixListener,
    HubDrainingReason, LogLevel, LoggerConfig, MetricSample, OwoLogger, DEBUG_METRICS_ENABLED,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde::{Deserialize, Serialize};

/// Frozen 5-primitive microkernel verb families for `owod` v2.
pub const KERNEL_PRIMITIVES: [&str; 5] = owod::hub::KERNEL_PRIMITIVES;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    let fd = SIGNAL_WAKE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte = *b"S";
        // SAFETY: `write(2)` on a non-blocking self-pipe is POSIX async-signal-safe.
        let _ = unsafe { libc::write(fd, byte.as_ptr().cast::<libc::c_void>(), 1) };
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthReport {
    pub service: String,
    pub version: String,
    pub protocol_version: String,
    pub status: String,
    pub primitives: Vec<String>,
}

pub fn health_report() -> HealthReport {
    HealthReport {
        service: "owod".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: owo_ctl::PROTOCOL_VERSION.to_string(),
        status: "ok".to_owned(),
        primitives: KERNEL_PRIMITIVES.iter().map(|p| (*p).to_owned()).collect(),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CliCommand {
    Health,
    Serve {
        socket_path: Option<PathBuf>,
        data_dir: Option<PathBuf>,
        launchd_fd: Option<RawFd>,
    },
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<CliCommand, String> {
    let mut iter = args.into_iter();
    let _bin = iter.next();
    let Some(first) = iter.next() else {
        return Ok(CliCommand::Health);
    };
    match first.as_str() {
        "--health" | "health" => {
            if let Some(extra) = iter.next() {
                return Err(format!("unexpected argument '{extra}' for health mode"));
            }
            Ok(CliCommand::Health)
        }
        "serve" => {
            let mut socket_path = None;
            let mut data_dir = None;
            let mut launchd_fd = None;
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "--socket" => {
                        let val = iter
                            .next()
                            .ok_or_else(|| "--socket requires a path value".to_owned())?;
                        socket_path = Some(PathBuf::from(val));
                    }
                    "--data-dir" => {
                        let val = iter
                            .next()
                            .ok_or_else(|| "--data-dir requires a directory value".to_owned())?;
                        data_dir = Some(PathBuf::from(val));
                    }
                    "--launchd-fd" => {
                        let val = iter
                            .next()
                            .ok_or_else(|| "--launchd-fd requires an integer fd".to_owned())?;
                        let fd: RawFd = val
                            .parse()
                            .map_err(|_| format!("invalid --launchd-fd value '{val}'"))?;
                        if fd < 3 {
                            return Err(format!(
                                "--launchd-fd must be >= 3 (refusing stdio fd {fd})"
                            ));
                        }
                        launchd_fd = Some(fd);
                    }
                    other => return Err(format!("unknown serve option '{other}'")),
                }
            }
            Ok(CliCommand::Serve {
                socket_path,
                data_dir,
                launchd_fd,
            })
        }
        other => Err(format!(
            "unknown argument '{other}' (expected --health or serve)"
        )),
    }
}

fn create_wake_pipe() -> Result<(OwnedFd, Arc<OwnedFd>), String> {
    let mut fds = [-1 as RawFd; 2];
    // SAFETY: `fds` is a writable 2-element array for `pipe(2)`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(format!(
            "create signal wakeup pipe: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: Both descriptors are freshly opened by `pipe(2)`.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: Distinct second descriptor opened by `pipe(2)`.
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    for fd in [read_fd.as_raw_fd(), write_fd.as_raw_fd()] {
        set_fd_cloexec(fd).map_err(|err| format!("set FD_CLOEXEC on wakeup pipe: {err}"))?;
        // SAFETY: `F_GETFL` / `F_SETFL` sets `O_NONBLOCK` on the newly opened pipe FD.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(format!(
                "set O_NONBLOCK on wakeup pipe: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok((read_fd, Arc::new(write_fd)))
}

fn wake_pipe_notify(write_fd: RawFd, tag: u8) {
    let byte = [tag];
    // SAFETY: `write_fd` is a valid non-blocking pipe write descriptor.
    let _ = unsafe { libc::write(write_fd, byte.as_ptr().cast::<libc::c_void>(), 1) };
}

fn drain_wake_pipe(read_fd: RawFd) {
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: `buf` is a 64-byte stack buffer; `read_fd` is non-blocking.
        let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

fn install_signal_handlers(wake_write_fd: RawFd) {
    SIGNAL_WAKE_FD.store(wake_write_fd, Ordering::Release);
    // SAFETY: `handle_termination_signal` performs only an `AtomicBool::store`, `AtomicI32::load`,
    // and a single non-blocking `write(2)`, all of which are async-signal-safe.
    unsafe {
        let _ = libc::signal(
            libc::SIGTERM,
            handle_termination_signal as *const () as libc::sighandler_t,
        );
        let _ = libc::signal(
            libc::SIGINT,
            handle_termination_signal as *const () as libc::sighandler_t,
        );
    }
}

fn clear_signal_wake_fd() {
    SIGNAL_WAKE_FD.store(-1, Ordering::Release);
    // SAFETY: Restoring default signal handlers before closing the self-pipe is safe.
    unsafe {
        let _ = libc::signal(libc::SIGTERM, libc::SIG_DFL);
        let _ = libc::signal(libc::SIGINT, libc::SIG_DFL);
    }
}

#[cfg(target_os = "macos")]
extern "C" {
    fn launch_activate_socket(
        name: *const libc::c_char,
        fds: *mut *mut libc::c_int,
        cnt: *mut libc::size_t,
    ) -> libc::c_int;
}

/// Attempts to adopt a `launchd` `Sockets.owod` pre-bound listening FD on macOS.
///
/// Returns `Ok(Some(fd))` when launched by `launchd` with `Sockets.owod`, `Ok(None)` when
/// launched directly outside `launchd` (`ESRCH`/`ENOENT`/`EALREADY`), or `Err` on fatal error.
fn try_adopt_launchd_socket(socket_name: &str) -> Result<Option<OwnedFd>, String> {
    #[cfg(target_os = "macos")]
    {
        let c_name = std::ffi::CString::new(socket_name)
            .map_err(|_| format!("invalid launchd socket name '{socket_name}'"))?;
        let mut fds: *mut libc::c_int = std::ptr::null_mut();
        let mut cnt: libc::size_t = 0;
        // SAFETY: `launch_activate_socket` populates `fds` (malloc'd) and `cnt` when returning 0.
        let rc = unsafe { launch_activate_socket(c_name.as_ptr(), &mut fds, &mut cnt) };
        if rc != 0 {
            if matches!(rc, libc::ESRCH | libc::ENOENT | libc::EALREADY) {
                return Ok(None);
            }
            return Err(format!(
                "launch_activate_socket('{socket_name}') failed with errno {rc}"
            ));
        }
        if fds.is_null() || cnt == 0 {
            if !fds.is_null() {
                // SAFETY: `fds` was allocated by `launch_activate_socket`.
                unsafe { libc::free(fds.cast::<libc::c_void>()) };
            }
            return Ok(None);
        }
        // SAFETY: `fds` points to `cnt >= 1` valid listening descriptors returned by launchd.
        let adopted = unsafe {
            let slice = std::slice::from_raw_parts(fds, cnt);
            let first = slice[0];
            for &extra in &slice[1..] {
                let _ = libc::close(extra);
            }
            libc::free(fds.cast::<libc::c_void>());
            OwnedFd::from_raw_fd(first)
        };
        Ok(Some(adopted))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = socket_name;
        Ok(None)
    }
}

fn should_enable_default_supervisor(data_dir: Option<&std::path::Path>) -> bool {
    data_dir.is_none()
}

fn run_serve(
    socket_path: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    launchd_fd: Option<RawFd>,
) -> Result<(), String> {
    // Raise soft `RLIMIT_NOFILE` to >= 4096 (bounded by kernel hard limit) before adopting/binding
    // sockets or opening SQLite/kqueue descriptors. Non-fatal if capped by the kernel hard limit.
    match owod::raise_rlimit_nofile(owod::TARGET_RLIMIT_NOFILE) {
        Ok(report) if report.capped_by_hard_limit => {
            eprintln!(
                "owod: warning: RLIMIT_NOFILE soft limit capped at {} (hard={}, target={})",
                report.effective_soft, report.hard_limit, report.target
            );
        }
        Ok(_) => {}
        Err(err) => {
            eprintln!(
                "owod: warning: failed to raise RLIMIT_NOFILE to {}: {err}",
                owod::TARGET_RLIMIT_NOFILE
            );
        }
    }

    let sock = match socket_path {
        Some(p) => p,
        None => resolve_socket_path().map_err(|err| format!("resolve socket path: {err}"))?,
    };

    // Resolve build-mode Security.framework / Team-ID enforcement policy FIRST (`PROG-075`),
    // failing closed before binding/adopting any socket if a Developer ID release build lacks
    // a valid Team ID or disagrees with `OWO_TEAM_ID`.
    let resolved_auth = resolve_current_build_peer_auth()
        .map_err(|err| format!("resolve peer auth policy: {err}"))?;

    // Adopt and verify any inherited `--launchd-fd` or macOS `launch_activate_socket("owod")` FD
    // BEFORE opening SQLite/kqueue descriptors so FD numbers can never alias.
    let listener = match launchd_fd {
        Some(raw_fd) => {
            // SAFETY: Caller explicitly passed an inherited launchd listening descriptor (`>= 3`),
            // validated fail-closed by `CtlUnixListener::from_launchd_fd_with_policy` before any
            // other descriptors are opened by this process.
            let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            CtlUnixListener::from_launchd_fd_with_policy(
                owned,
                &sock,
                resolved_auth.peer_policy.clone(),
            )
            .map_err(|err| format!("adopt launchd fd {raw_fd}: {err}"))?
        }
        None => match try_adopt_launchd_socket("owod")? {
            Some(owned) => CtlUnixListener::from_launchd_fd_with_policy(
                owned,
                &sock,
                resolved_auth.peer_policy.clone(),
            )
            .map_err(|err| format!("adopt launchd socket 'owod' at {}: {err}", sock.display()))?,
            None => CtlUnixListener::bind_with_policy(&sock, resolved_auth.peer_policy.clone())
                .map_err(|err| format!("bind owod socket {}: {err}", sock.display()))?,
        },
    };

    let enable_default_supervisor = should_enable_default_supervisor(data_dir.as_deref());
    let mut cfg = match data_dir {
        Some(dir) => HubConfig::in_dir(&dir),
        None => {
            let db_path = owod::db_migrations::default_owo_db_path()
                .map_err(|err| format!("resolve default owo.db path: {err}"))?;
            // `default_owo_db_path()` resolves to `$OWO_HOME/global/db/owo.db`; walk up to `global/`
            // so `components/` and `run/shm/` match `CHARTER.md` §4.
            let global_root = db_path
                .parent()
                .and_then(|db_dir| db_dir.parent())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            HubConfig::in_global_root(&global_root)
        }
    };
    cfg.apply_signing_policy(&resolved_auth);
    if enable_default_supervisor {
        cfg.supervisor = Some(owod::supervisor::SupervisorConfig::default());
    }

    let log_level = if DEBUG_METRICS_ENABLED {
        LogLevel::Debug
    } else {
        LogLevel::Info
    };
    let mut log_cfg = LoggerConfig::for_service("owod");
    log_cfg.level = log_level;
    let _ = OwoLogger::init_global(log_cfg);

    let hub = MicrokernelHub::open(cfg).map_err(|err| format!("open microkernel hub: {err}"))?;
    let mut server = HubServer::start_with_listener(listener, hub)
        .map_err(|err| format!("start owod server: {err}"))?;

    let (wake_read, wake_write) = create_wake_pipe()?;

    // On debug builds (or `--features owo-ctl/debug-metrics`), mirror debug timings into
    // `owo-log.db` via a bounded non-blocking channel so `log.query` and `log.subscribe` can
    // inspect timings live without ever re-entering `hub.lock()` or polling while idle.
    let metrics_rx = if DEBUG_METRICS_ENABLED {
        let (tx, rx) = std::sync::mpsc::sync_channel::<MetricSample>(256);
        let metrics_wake = Arc::clone(&wake_write);
        owo_ctl::metrics::install_sink_fn(move |sample| {
            if tx.try_send(sample.clone()).is_ok() {
                wake_pipe_notify(metrics_wake.as_raw_fd(), b'M');
            }
        });
        Some(rx)
    } else {
        None
    };

    STOP_REQUESTED.store(false, Ordering::SeqCst);
    install_signal_handlers(wake_write.as_raw_fd());

    let hub_handle = server.hub_handle();
    while !STOP_REQUESTED.load(Ordering::Acquire) {
        if let Some(ref rx) = metrics_rx {
            let mut batch = Vec::new();
            while batch.len() < 64 {
                match rx.try_recv() {
                    Ok(sample) => batch.push(sample),
                    Err(_) => break,
                }
            }
            if !batch.is_empty() {
                let mut has_log_subs = false;
                if let Ok(mut guard) = hub_handle.lock() {
                    for sample in &batch {
                        let _ = guard.record_metric_to_log_store(sample);
                    }
                    has_log_subs = guard.has_log_subscribers();
                }
                // Avoid recursive wakeups from the flush span itself while still waking live
                // `log.subscribe` clients promptly for real metrics.
                if has_log_subs && batch.iter().any(|s| s.name != "hub.flush_subscriptions") {
                    server.wake();
                }
                continue;
            }
        }

        // Sleep indefinitely (`timeout = -1`) until SIGTERM/SIGINT or debug metrics arrive.
        let mut pfd = libc::pollfd {
            fd: wake_read.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to 1 valid `pollfd` struct; blocks with zero idle CPU.
        let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
        if rc > 0 {
            drain_wake_pipe(wake_read.as_raw_fd());
        }
    }

    if metrics_rx.is_some() {
        owo_ctl::metrics::clear_sink();
    }
    clear_signal_wake_fd();
    drop(wake_write);
    drop(wake_read);

    let _ = server.drain_and_stop(
        env!("CARGO_PKG_VERSION").to_owned(),
        HubDrainingReason::Shutdown,
        2_000,
        250,
    );
    Ok(())
}

fn main() {
    match parse_args(std::env::args()) {
        Ok(CliCommand::Health) => {
            let report = health_report();
            match serde_json::to_string(&report) {
                Ok(json) => println!("{json}"),
                Err(err) => {
                    eprintln!("owod: failed to serialize health report: {err}");
                    std::process::exit(1);
                }
            }
        }
        Ok(CliCommand::Serve {
            socket_path,
            data_dir,
            launchd_fd,
        }) => {
            if let Err(err) = run_serve(socket_path, data_dir, launchd_fd) {
                eprintln!("owod: {err}");
                std::process::exit(1);
            }
        }
        Err(err) => {
            eprintln!("owod: {err}");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_report_exposes_five_frozen_primitives_and_version() -> Result<(), serde_json::Error> {
        let report = health_report();
        assert_eq!(report.service, "owod");
        assert_eq!(report.version, "2.0.0");
        assert_eq!(report.status, "ok");
        assert_eq!(report.primitives.len(), 5);
        assert_eq!(report.primitives[0], "service.*");
        assert_eq!(report.primitives[4], "stream.open");

        let encoded = serde_json::to_string(&report)?;
        let decoded: HealthReport = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, report);
        Ok(())
    }

    #[test]
    fn parse_args_rejects_unknown_flags_and_stdio_launchd_fd() {
        assert_eq!(parse_args(["owod".into()]), Ok(CliCommand::Health));
        assert_eq!(
            parse_args(["owod".into(), "--health".into()]),
            Ok(CliCommand::Health)
        );
        assert!(parse_args(["owod".into(), "--bogus".into()]).is_err());
        assert!(parse_args([
            "owod".into(),
            "serve".into(),
            "--launchd-fd".into(),
            "1".into()
        ])
        .is_err());
    }

    #[test]
    fn sandbox_data_dir_disables_default_supervisor() {
        assert!(should_enable_default_supervisor(None));
        assert!(!should_enable_default_supervisor(Some(
            std::path::Path::new("/tmp/owod-sandbox")
        )));
    }
}
