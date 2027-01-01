#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! `owo-calcd` Zone B1 control-plane daemon entrypoint (`service_id = "calc"`).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use owo_ctl::manifest::{ManifestParseMode, parse_component_manifest_bytes};
use owo_ctl::{ServiceInstanceLock, SignalWake, resolve_socket_path};
use owo_calcd::COMPONENT_MANIFEST_JSON;
use owo_calcd::doctor::{format_doctor_text, run_doctor};
use owo_calcd::service::{CALC_SERVICE_ID, CalcDaemon, CalcService, calc_ability_manifest};
use owo_calcd::store::{HardenedWorkbookStore, WorkbookStore, default_calc_data_dir};

#[derive(Debug, Default, PartialEq, Eq)]
struct CliOpts {
    socket: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    doctor: bool,
    fix: bool,
    json: bool,
    show_version: bool,
    show_help: bool,
    validate_manifest: bool,
}

const USAGE: &str = "\
owo-calcd — Zone B1 offline exact-decimal notebook calculator daemon (service_id = \"calc\")

Usage:
  owo-calcd [OPTIONS]
  owo-calcd --doctor [--fix] [--json] [--data-dir <path>]

Options:
  --socket <path>        Path to owod.sock (expands ${OWO_HOME}; defaults to resolved owo-ctl socket)
  --data-dir <path>      Calc storage directory (defaults to $OWO_HOME/products/calc)
  --doctor               Run offline Calc storage diagnostics (perms, symlinks, integrity, mirrors, revisions)
  --fix                  With --doctor: repair safe perms, remove orphan .tmp files, rehydrate missing mirrors
  --json                 With --doctor: emit machine-readable JSON diagnostics
  --validate-manifest    Validate embedded owo-component.json and AbilityManifest, then exit
  -V, --version          Print version and protocol info
  -h, --help             Print this help message";

fn parse_args(args: &[String]) -> Result<CliOpts, String> {
    let mut opts = CliOpts::default();
    let mut idx = 0usize;
    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "--version" | "-V" => {
                opts.show_version = true;
                idx += 1;
            }
            "--help" | "-h" => {
                opts.show_help = true;
                idx += 1;
            }
            "--validate-manifest" => {
                opts.validate_manifest = true;
                idx += 1;
            }
            "--doctor" => {
                opts.doctor = true;
                idx += 1;
            }
            "--fix" => {
                opts.fix = true;
                idx += 1;
            }
            "--json" => {
                opts.json = true;
                idx += 1;
            }
            "--socket" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--socket requires a path argument".to_owned());
                };
                opts.socket = Some(expand_owo_home(val)?);
                idx += 2;
            }
            "--data-dir" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--data-dir requires a path argument".to_owned());
                };
                opts.data_dir = Some(expand_owo_home(val)?);
                idx += 2;
            }
            other => return Err(format!("unknown argument '{other}' (try --help)")),
        }
    }
    if opts.fix && !opts.doctor {
        return Err("--fix requires --doctor".to_owned());
    }
    if opts.json && !opts.doctor {
        return Err("--json requires --doctor".to_owned());
    }
    Ok(opts)
}

fn expand_owo_home(raw: &str) -> Result<PathBuf, String> {
    if let Some(rest) = raw
        .strip_prefix("${OWO_HOME}/")
        .or_else(|| raw.strip_prefix("$OWO_HOME/"))
    {
        let base = if let Some(owo_home) = std::env::var_os("OWO_HOME").filter(|v| !v.is_empty()) {
            PathBuf::from(owo_home)
        } else {
            let home = std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .ok_or_else(|| "HOME is unset while expanding ${OWO_HOME}".to_owned())?;
            PathBuf::from(home).join(".owo")
        };
        return Ok(base.join(rest));
    }
    Ok(PathBuf::from(raw))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_args(&args) {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("owo-calcd: {msg}");
            return ExitCode::FAILURE;
        }
    };

    if opts.show_help {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if opts.show_version {
        println!(
            "owo-calcd {} (service_id={CALC_SERVICE_ID}, protocol={})",
            env!("CARGO_PKG_VERSION"),
            owo_ctl::PROTOCOL_VERSION
        );
        return ExitCode::SUCCESS;
    }
    if opts.validate_manifest {
        let component = match parse_component_manifest_bytes(
            COMPONENT_MANIFEST_JSON.as_bytes(),
            Path::new("apps/owo-calc/owo-component.json"),
            Path::new("."),
            None,
            ManifestParseMode::StrictV2,
        ) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("owo-calcd: invalid embedded owo-component.json: {err}");
                return ExitCode::FAILURE;
            }
        };
        let manifest = calc_ability_manifest();
        if let Err(err) = manifest.validate() {
            eprintln!("owo-calcd: invalid AbilityManifest: {err}");
            return ExitCode::FAILURE;
        }
        println!(
            "manifest ok (service_id={}, commands={})",
            component.service_id,
            manifest.commands.len()
        );
        return ExitCode::SUCCESS;
    }

    let data_dir = match opts.data_dir {
        Some(p) => p,
        None => match default_calc_data_dir() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("owo-calcd: data dir resolution error: {err}");
                return ExitCode::FAILURE;
            }
        },
    };

    if opts.doctor {
        let report = match run_doctor(&data_dir, opts.fix) {
            Ok(r) => r,
            Err(err) => {
                eprintln!("owo-calcd: doctor failed: {err}");
                return ExitCode::FAILURE;
            }
        };
        if opts.json {
            match serde_json::to_string_pretty(&report) {
                Ok(text) => println!("{text}"),
                Err(err) => {
                    eprintln!("owo-calcd: failed to serialize doctor report: {err}");
                    return ExitCode::FAILURE;
                }
            }
        } else {
            print!("{}", format_doctor_text(&report));
        }
        return if report.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    let socket_path = match opts.socket {
        Some(p) => p,
        None => match resolve_socket_path() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("owo-calcd: socket resolution error: {err}");
                return ExitCode::FAILURE;
            }
        },
    };

    let _instance_lock = match ServiceInstanceLock::try_acquire_for_socket(&socket_path, CALC_SERVICE_ID) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            eprintln!("owo-calcd: another live instance already holds the singleton lock; exiting cleanly");
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("owo-calcd: singleton lock error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut store = match HardenedWorkbookStore::open(&data_dir) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("owo-calcd: failed to open calc store: {err}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(err) = store.reconcile_mirrors() {
        eprintln!("owo-calcd: boot mirror reconciliation failed: {err}");
        return ExitCode::FAILURE;
    }
    let service = CalcService::new(store);

    let signal_wake = match SignalWake::install() {
        Ok(sw) => sw,
        Err(err) => {
            eprintln!("owo-calcd: signal wake setup error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let res = CalcDaemon::run_reconnecting_with_wake(
        &socket_path,
        service,
        signal_wake.stop_flag(),
        Some(signal_wake.read_fd()),
    );
    drop(signal_wake);

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("owo-calcd: runtime error: {err}");
            ExitCode::FAILURE
        }
    }
}
