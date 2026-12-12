use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use owo_ctl::resolve_socket_path;
use owo_ptyd::{LinkState, PtydConfig, PtydDaemon, PtydService, SERVICE_ID, TransportKind};
use serde::{Deserialize, Serialize};

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatus {
    pub service: String,
    pub service_id: String,
    pub version: String,
    pub link_state: LinkState,
    pub transport: TransportKind,
}

#[derive(Debug, PartialEq, Eq)]
enum CliCommand {
    Health,
    Serve {
        socket_path: Option<PathBuf>,
        data_dir: Option<PathBuf>,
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
    // SAFETY: `handle_termination_signal` only stores to a lock-free `AtomicBool` (async-signal-safe),
    // and ignoring `SIGHUP` prevents `owod` or terminal-parent restarts from killing live PTYs
    // (child PTYs restore `SIGHUP` to `SIG_DFL` inside `pre_exec`).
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
    let cfg = match data_dir {
        Some(dir) => PtydConfig::in_dir(&dir),
        None => PtydConfig::default_production().map_err(|err| format!("resolve config: {err}"))?,
    };
    let service = PtydService::open(cfg).map_err(|err| format!("open ptyd service: {err}"))?;
    let mut daemon =
        PtydDaemon::start(sock, service).map_err(|err| format!("start ptyd daemon: {err}"))?;

    while !STOP_REQUESTED.load(Ordering::Acquire) {
        if daemon.is_halted() {
            daemon.stop();
            return Err("owod peer security check failed; daemon halted fail-closed".to_owned());
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    daemon.stop();
    Ok(())
}

fn main() {
    match parse_args(std::env::args()) {
        Ok(CliCommand::Health) => {
            let status = SessionStatus {
                service: "owo-ptyd".to_owned(),
                service_id: SERVICE_ID.to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                link_state: LinkState::Connected,
                transport: TransportKind::Local,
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
        };
        let encoded = serde_json::to_string(&status)?;
        let decoded: SessionStatus = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, status);
        Ok(())
    }

    #[test]
    fn parse_args_validates_flags() {
        assert_eq!(parse_args(["owo-ptyd".into()]), Ok(CliCommand::Health));
        assert_eq!(
            parse_args(["owo-ptyd".into(), "--health".into()]),
            Ok(CliCommand::Health)
        );
        assert!(parse_args(["owo-ptyd".into(), "--bogus".into()]).is_err());
        assert!(parse_args(["owo-ptyd".into(), "serve".into(), "--socket".into()]).is_err());
    }
}
