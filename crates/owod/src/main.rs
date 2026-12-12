use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::time::Duration;

use owo_ctl::resolve_socket_path;
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde::{Deserialize, Serialize};

/// Frozen 5-primitive microkernel verb families for `owod` v2.
pub const KERNEL_PRIMITIVES: [&str; 5] = owod::hub::KERNEL_PRIMITIVES;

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

fn run_serve(
    socket_path: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    launchd_fd: Option<RawFd>,
) -> Result<(), String> {
    let sock = match socket_path {
        Some(p) => p,
        None => resolve_socket_path().map_err(|err| format!("resolve socket path: {err}"))?,
    };
    let cfg = match data_dir {
        Some(dir) => HubConfig::in_dir(&dir),
        None => {
            let db_path = owod::db_migrations::default_owo_db_path()
                .map_err(|err| format!("resolve default owo.db path: {err}"))?;
            let root = db_path
                .parent()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            HubConfig::in_dir(&root)
        }
    };

    let hub = MicrokernelHub::open(cfg).map_err(|err| format!("open microkernel hub: {err}"))?;
    let _server = match launchd_fd {
        Some(raw_fd) => {
            // SAFETY: Caller explicitly passed an inherited launchd listening descriptor (`>= 3`),
            // and `HubServer::from_launchd_fd` validates `S_IFSOCK` + listening state fail-closed.
            let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            HubServer::from_launchd_fd(owned, &sock, hub)
                .map_err(|err| format!("adopt launchd fd {raw_fd}: {err}"))?
        }
        None => HubServer::bind(&sock, hub)
            .map_err(|err| format!("bind owod socket {}: {err}", sock.display()))?,
    };

    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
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
