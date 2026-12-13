use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use owo_ctl::{
    CtlUnixListener, DEBUG_METRICS_ENABLED, HubDrainingReason, LogLevel, LoggerConfig,
    MetricSample, OwoLogger, PeerAuthPolicy, resolve_socket_path,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde::{Deserialize, Serialize};

/// Frozen 5-primitive microkernel verb families for `owod` v2.
pub const KERNEL_PRIMITIVES: [&str; 5] = owod::hub::KERNEL_PRIMITIVES;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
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
        primitives: KERNEL_PRIMITIVES
            .iter()
            .map(|p| (*p).to_owned())
            .collect(),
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

fn install_signal_handlers() {
    // SAFETY: `handle_termination_signal` only performs a single lock-free `AtomicBool::store`,
    // which is async-signal-safe.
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

fn run_serve(
    socket_path: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    launchd_fd: Option<RawFd>,
) -> Result<(), String> {
    let sock = match socket_path {
        Some(p) => p,
        None => resolve_socket_path().map_err(|err| format!("resolve socket path: {err}"))?,
    };

    // Adopt and verify any inherited `--launchd-fd` BEFORE opening SQLite/kqueue descriptors
    // so an invalid CLI fd can never alias and close a newly opened hub descriptor.
    let listener = match launchd_fd {
        Some(raw_fd) => {
            // SAFETY: Caller explicitly passed an inherited launchd listening descriptor (`>= 3`),
            // validated fail-closed by `CtlUnixListener::from_launchd_fd_with_policy` before any
            // other descriptors are opened by this process.
            let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            CtlUnixListener::from_launchd_fd_with_policy(owned, &sock, PeerAuthPolicy::default())
                .map_err(|err| format!("adopt launchd fd {raw_fd}: {err}"))?
        }
        None => CtlUnixListener::bind_with_policy(&sock, PeerAuthPolicy::default())
            .map_err(|err| format!("bind owod socket {}: {err}", sock.display()))?,
    };

    let cfg = match data_dir {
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

    // On debug builds (or `--features owo-ctl/debug-metrics`), mirror debug timings into
    // `owo-log.db` via a bounded non-blocking channel so `log.query` and `log.subscribe` can
    // inspect timings live without ever re-entering `hub.lock()`.
    let metrics_rx = if DEBUG_METRICS_ENABLED {
        let (tx, rx) = std::sync::mpsc::sync_channel::<MetricSample>(256);
        owo_ctl::metrics::install_sink_fn(move |sample| {
            let _ = tx.try_send(sample.clone());
        });
        Some(rx)
    } else {
        None
    };

    STOP_REQUESTED.store(false, Ordering::SeqCst);
    install_signal_handlers();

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
                if let Ok(mut guard) = hub_handle.lock() {
                    for sample in &batch {
                        let _ = guard.record_metric_to_log_store(sample);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    if metrics_rx.is_some() {
        owo_ctl::metrics::clear_sink();
    }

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
        assert!(
            parse_args([
                "owod".into(),
                "serve".into(),
                "--launchd-fd".into(),
                "1".into()
            ])
            .is_err()
        );
    }
}
