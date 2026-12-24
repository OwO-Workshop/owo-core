use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

use owo_ctl::{
    resolve_socket_path, wake_raw_fd, ClientIdentity, CtlClient, EventReactor, HelloParams,
    PeerRole, PollEvent, ServiceInstanceLock, WakePipe, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION,
    PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owo_ptyd::{
    detect_tcc_attribution, LinkState, PtydConfig, PtydDaemon, PtydService, PtydTccAttribution,
    TccAttributionMode, TransportKind, SERVICE_ID,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    wake_raw_fd(SIGNAL_WAKE_FD.load(Ordering::SeqCst));
}

struct SignalWakeResetGuard;

impl Drop for SignalWakeResetGuard {
    fn drop(&mut self) {
        SIGNAL_WAKE_FD.store(-1, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatus {
    pub service: String,
    pub service_id: String,
    pub version: String,
    pub link_state: LinkState,
    pub transport: TransportKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcc_attribution: Option<PtydTccAttribution>,
}

#[derive(Debug, PartialEq, Eq)]
enum CliCommand {
    Health {
        socket_path: Option<PathBuf>,
    },
    Serve {
        socket_path: Option<PathBuf>,
        data_dir: Option<PathBuf>,
    },
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<CliCommand, String> {
    let mut iter = args.into_iter();
    let _bin = iter.next();
    let Some(first) = iter.next() else {
        return Ok(CliCommand::Health { socket_path: None });
    };
    match first.as_str() {
        "--health" | "health" => {
            let mut socket_path = None;
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "--socket" => {
                        let val = iter
                            .next()
                            .ok_or_else(|| "--socket requires a path value".to_owned())?;
                        socket_path = Some(PathBuf::from(val));
                    }
                    extra => {
                        return Err(format!("unexpected argument '{extra}' for health mode"));
                    }
                }
            }
            Ok(CliCommand::Health { socket_path })
        }
        "serve" => {
            let mut socket_path = None;
            let mut data_dir = None;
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
                    other => return Err(format!("unknown serve option '{other}'")),
                }
            }
            Ok(CliCommand::Serve {
                socket_path,
                data_dir,
            })
        }
        other => Err(format!(
            "unknown argument '{other}' (expected --health or serve)"
        )),
    }
}

fn install_signal_handlers() {
    // SAFETY: `handle_termination_signal` only performs lock-free `SeqCst` atomic ops and an
    // async-signal-safe 1-byte `write(2)` via `wake_raw_fd` (preserving `errno`), while
    // `SignalWakeResetGuard` clears `SIGNAL_WAKE_FD` before the wake pipe closes; ignoring
    // `SIGHUP` prevents `owod` or terminal-parent restarts from killing live PTYs (child PTYs
    // restore `SIGHUP` to `SIG_DFL` inside `pre_exec`).
    unsafe {
        let _ = libc::signal(libc::SIGHUP, libc::SIG_IGN);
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

fn run_serve(socket_path: Option<PathBuf>, data_dir: Option<PathBuf>) -> Result<(), String> {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    install_signal_handlers();

    let sock = match socket_path {
        Some(p) => p,
        None => resolve_socket_path().map_err(|err| format!("resolve socket path: {err}"))?,
    };
    let Some(_instance_lock) = ServiceInstanceLock::try_acquire_for_socket(&sock, SERVICE_ID)
        .map_err(|err| format!("acquire singleton lock: {err}"))?
    else {
        eprintln!("owo-ptyd: another live instance already holds the singleton lock; exiting cleanly");
        return Ok(());
    };
    let cfg = match data_dir {
        Some(dir) => PtydConfig::in_dir(&dir),
        None => PtydConfig::default_production().map_err(|err| format!("resolve config: {err}"))?,
    };
    if let Ok(exe_path) = std::env::current_exe() {
        let attribution = detect_tcc_attribution(&exe_path);
        if attribution.mode == TccAttributionMode::BareExecutable || !attribution.stable_path {
            eprintln!(
                "owo-ptyd: running outside a stable .app bundle; run `owo daemon install` with OwO Mux.app installed for update-proof macOS TCC attribution"
            );
        }
    }

    let wake_pipe = WakePipe::new().map_err(|err| format!("create wake pipe: {err}"))?;
    let mut reactor = EventReactor::new().map_err(|err| format!("create event reactor: {err}"))?;
    const TOK_WAKE: usize = 1;
    reactor
        .register_read(wake_pipe.read_fd(), TOK_WAKE)
        .map_err(|err| format!("register wake pipe: {err}"))?;
    SIGNAL_WAKE_FD.store(wake_pipe.raw_write_fd(), Ordering::SeqCst);
    let _wake_reset = SignalWakeResetGuard;
    if STOP_REQUESTED.load(Ordering::SeqCst) {
        let _ = wake_pipe.wake();
    }

    let service = PtydService::open(cfg).map_err(|err| format!("open ptyd service: {err}"))?;
    let mut daemon = PtydDaemon::start_with_exit_waker(sock, service, Some(wake_pipe.waker()))
        .map_err(|err| format!("start ptyd daemon: {err}"))?;

    let mut events: Vec<PollEvent> = Vec::with_capacity(4);
    let result = loop {
        if STOP_REQUESTED.load(Ordering::Acquire) {
            break Ok(());
        }
        if daemon.is_halted() {
            let detail = daemon
                .last_error()
                .unwrap_or_else(|| "owod peer security check failed".to_owned());
            break Err(format!("{detail}; daemon halted fail-closed"));
        }
        if daemon.is_finished() {
            if daemon.is_shutdown_requested() {
                break Ok(());
            }
            if daemon
                .last_error()
                .is_some_and(|err| err.contains("CONFLICT"))
            {
                break Ok(());
            }
            break Err("owod reconnect worker exited unexpectedly".to_owned());
        }
        if let Err(err) = reactor.wait_indefinite(&mut events) {
            break Err(format!("wait on daemon wake reactor: {err}"));
        }
        let _ = wake_pipe.drain();
    };

    let _ = reactor.deregister(wake_pipe.read_fd());
    daemon.stop();
    result
}

/// Probes `owod` over `owod.sock` to determine whether `ptyd` is currently registered and online.
fn probe_hub_link_state(socket_path: Option<&std::path::Path>) -> LinkState {
    let sock = match socket_path {
        Some(p) => p.to_path_buf(),
        None => match resolve_socket_path() {
            Ok(p) => p,
            Err(_) => return LinkState::Disconnected,
        },
    };
    let Ok(mut client) = CtlClient::connect(&sock, Duration::from_secs(2)) else {
        return LinkState::Disconnected;
    };
    let pid = std::process::id().max(1);
    let hello = HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            instance_id: format!("owo-ptyd-health-{pid}"),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid,
            service_id: None,
        },
        capabilities: vec!["commands".to_owned()],
        features: Vec::new(),
        required_features: Vec::new(),
    };
    if client.handshake(&hello).is_err() {
        return LinkState::Disconnected;
    }
    let mut params = Map::new();
    params.insert("service_id".to_owned(), Value::String(SERVICE_ID.to_owned()));
    params.insert("include_offline".to_owned(), Value::Bool(true));
    let Ok(resp) = client.call("service.discover", params) else {
        return LinkState::Disconnected;
    };
    let online = resp
        .get("products")
        .and_then(Value::as_array)
        .is_some_and(|products| {
            products.iter().any(|p| {
                p.get("service_id").and_then(Value::as_str) == Some(SERVICE_ID)
                    && p.get("online").and_then(Value::as_bool) == Some(true)
            })
        });
    if online {
        LinkState::Connected
    } else {
        LinkState::Disconnected
    }
}

fn main() {
    match parse_args(std::env::args()) {
        Ok(CliCommand::Health { socket_path }) => {
            let tcc_attribution = std::env::current_exe()
                .ok()
                .map(|exe| detect_tcc_attribution(&exe));
            let status = SessionStatus {
                service: "owo-ptyd".to_owned(),
                service_id: SERVICE_ID.to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                link_state: probe_hub_link_state(socket_path.as_deref()),
                transport: TransportKind::Local,
                tcc_attribution,
            };
            match serde_json::to_string(&status) {
                Ok(json) => println!("{json}"),
                Err(err) => {
                    eprintln!("owo-ptyd: failed to serialize status: {err}");
                    std::process::exit(1);
                }
            }
        }
        Ok(CliCommand::Serve {
            socket_path,
            data_dir,
        }) => {
            if let Err(err) = run_serve(socket_path, data_dir) {
                eprintln!("owo-ptyd: {err}");
                std::process::exit(1);
            }
        }
        Err(err) => {
            eprintln!("owo-ptyd: {err}");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_state_roundtrips_cleanly() -> Result<(), serde_json::Error> {
        let status = SessionStatus {
            service: "owo-ptyd".to_owned(),
            service_id: SERVICE_ID.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            link_state: LinkState::Disconnected,
            transport: TransportKind::Ssh,
            tcc_attribution: Some(PtydTccAttribution {
                mode: TccAttributionMode::Bundle,
                bundle_id: Some("dev.owo.ptyd".to_owned()),
                bundle_path: Some("/Applications/OwO Mux.app/Contents/Helpers/OwO Pty.app".to_owned()),
                stable_path: true,
            }),
        };
        let encoded = serde_json::to_string(&status)?;
        let decoded: SessionStatus = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, status);
        Ok(())
    }

    #[test]
    fn parse_args_validates_flags() {
        assert_eq!(
            parse_args(["owo-ptyd".into()]),
            Ok(CliCommand::Health { socket_path: None })
        );
        assert_eq!(
            parse_args(["owo-ptyd".into(), "--health".into()]),
            Ok(CliCommand::Health { socket_path: None })
        );
        assert_eq!(
            parse_args([
                "owo-ptyd".into(),
                "--health".into(),
                "--socket".into(),
                "/tmp/owod.sock".into(),
            ]),
            Ok(CliCommand::Health {
                socket_path: Some(PathBuf::from("/tmp/owod.sock")),
            })
        );
        assert!(parse_args(["owo-ptyd".into(), "--bogus".into()]).is_err());
        assert!(parse_args(["owo-ptyd".into(), "serve".into(), "--socket".into()]).is_err());
    }
}
