use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use owo_ctl::{
    resolve_socket_path, wake_raw_fd, BackoffConfig, ProductDaemonRunner, SessionExit, UptimeClock,
    WakePipe,
};
use owo_hw_broker::{
    run_headless_self_capture, run_owod_service_loop_with_wake, run_sim_attach_client_loop,
    run_sim_window, HwBroker, HwBrokerConfig, HwError, SimWindowBridge, DEFAULT_PSRAM_BUDGET_BYTES,
    USB_SETTLE_DELAY_MS, USB_VID_OWO_PAD, USB_VID_OWO_TERMINAL,
};

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static STOP_WAKE_FD: AtomicI32 = AtomicI32::new(-1);
static PROCESS_WAKE_PIPE: OnceLock<WakePipe> = OnceLock::new();

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    wake_raw_fd(STOP_WAKE_FD.load(Ordering::Acquire));
}

fn install_signal_handlers() {
    // SAFETY: `handle_termination_signal` touches only lock-free atomics (`STOP_REQUESTED`,
    // `STOP_WAKE_FD`) and `errno`-preserving `wake_raw_fd` on the process-lifetime `WakePipe`.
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

#[derive(Debug, Default, PartialEq, Eq)]
struct CliOpts {
    socket: Option<PathBuf>,
    owo_home: Option<PathBuf>,
    virtual_pad: bool,
    virtual_terminal: bool,
    sim_window: bool,
    headless_capture: Option<Option<String>>,
    show_version: bool,
    show_help: bool,
}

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
            "--virtual-pad" => {
                opts.virtual_pad = true;
                idx += 1;
            }
            "--virtual-terminal" => {
                opts.virtual_terminal = true;
                idx += 1;
            }
            "--sim-window" | "--sim-attach" => {
                opts.sim_window = true;
                idx += 1;
            }
            "--socket" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--socket requires a path argument".to_owned());
                };
                opts.socket = Some(PathBuf::from(val));
                idx += 2;
            }
            "--owo-home" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--owo-home requires a path argument".to_owned());
                };
                opts.owo_home = Some(PathBuf::from(val));
                idx += 2;
            }
            "--headless-capture" => {
                let next_val = args.get(idx + 1).filter(|s| !s.starts_with('-')).cloned();
                idx += if next_val.is_some() { 2 } else { 1 };
                opts.headless_capture = Some(next_val);
            }
            other => {
                return Err(format!("unknown argument '{other}' (try --help)"));
            }
        }
    }
    Ok(opts)
}

const USAGE: &str = "\
owo-hw-broker — Zone B1 hardware broker (service_id = \"hw\")

Usage:
  owo-hw-broker [OPTIONS]

Options:
  --socket <path>               Path to owod.sock (defaults to resolved owo-ctl socket)
  --owo-home <path>             Override $OWO_HOME root for ~/.owo/global/captures/
  --virtual-pad                 Enable Adapter 2 virtual OwO Pad (VID 0x1209)
  --virtual-terminal            Enable Adapter 2 virtual OwO Terminal (VID 0x303A)
  --sim-window                  Attach simulator to the hw service through owod
  --sim-attach                  Alias for --sim-window
  --headless-capture [out.png]  Render a one-shot 600x450 RGB565 capture PNG and print JSON
  -V, --version                 Print version and hardware USB IDs
  -h, --help                    Print this help message";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_args(&args) {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("owo-hw-broker: {msg}");
            return ExitCode::FAILURE;
        }
    };

    if opts.show_help {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if opts.show_version {
        println!(
            "owo-hw-broker {} (pad_vid=0x{USB_VID_OWO_PAD:04X}, terminal_vid=0x{USB_VID_OWO_TERMINAL:04X}, settle={USB_SETTLE_DELAY_MS}ms)",
            env!("CARGO_PKG_VERSION")
        );
        return ExitCode::SUCCESS;
    }

    if let Some(out_path) = opts.headless_capture {
        return match run_headless_self_capture(out_path, opts.owo_home).and_then(|res| {
            serde_json::to_string_pretty(&res).map_err(|e| HwError::InvalidParams(e.to_string()))
        }) {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("owo-hw-broker headless capture error: {err}");
                ExitCode::FAILURE
            }
        };
    }

    let socket_path = match opts.socket {
        Some(p) => p,
        None => match resolve_socket_path() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("owo-hw-broker socket resolution error: {err}");
                return ExitCode::FAILURE;
            }
        },
    };

    STOP_REQUESTED.store(false, Ordering::SeqCst);
    install_signal_handlers();

    if opts.sim_window {
        let shutdown = Arc::new(AtomicBool::new(false));
        let bridge = Arc::new(SimWindowBridge::new_client());
        let worker_shutdown = Arc::clone(&shutdown);
        let worker_bridge = Arc::clone(&bridge);
        let worker_sock = socket_path.clone();

        let worker = match thread::Builder::new()
            .name("owo-hw-owod".to_owned())
            .spawn(move || {
                let mut runner = ProductDaemonRunner::new_uptime(
                    BackoffConfig::default(),
                    0x4857_5349_u64 ^ u64::from(std::process::id()),
                )
                .with_socket_path(&worker_sock);
                let _ = runner.run(
                    &worker_shutdown,
                    || Ok(()),
                    |()| {
                        if worker_bridge.is_shutdown() || STOP_REQUESTED.load(Ordering::Acquire) {
                            return SessionExit::Shutdown;
                        }
                        match run_sim_attach_client_loop(
                            &worker_sock,
                            Arc::clone(&worker_bridge),
                            Arc::clone(&worker_shutdown),
                        ) {
                            Ok(()) => {
                                if worker_bridge.is_shutdown()
                                    || worker_shutdown.load(Ordering::Acquire)
                                    || STOP_REQUESTED.load(Ordering::Acquire)
                                {
                                    SessionExit::Shutdown
                                } else {
                                    SessionExit::Disconnected
                                }
                            }
                            Err(HwError::Ctl(err)) => {
                                eprintln!(
                                    "owo-hw-broker sim-attach reconnecting after error: {err}"
                                );
                                SessionExit::Error(err)
                            }
                            Err(err) => {
                                eprintln!(
                                    "owo-hw-broker sim-attach reconnecting after error: {err}"
                                );
                                SessionExit::Disconnected
                            }
                        }
                    },
                );
            }) {
            Ok(h) => h,
            Err(err) => {
                eprintln!("owo-hw-broker failed to spawn owod worker thread: {err}");
                return ExitCode::FAILURE;
            }
        };

        let ui_res = run_sim_window(Arc::clone(&bridge));
        shutdown.store(true, Ordering::Release);
        bridge.request_shutdown();
        let _ = worker.join();
        return match ui_res {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("owo-hw-broker sim window error: {err}");
                ExitCode::FAILURE
            }
        };
    }

    let cfg = HwBrokerConfig {
        virtual_pad: opts.virtual_pad,
        virtual_terminal: opts.virtual_terminal,
        sim_window: false,
        owo_home: opts.owo_home,
        socket_path: Some(socket_path.clone()),
        psram_budget_bytes: DEFAULT_PSRAM_BUDGET_BYTES,
        live_os_proc_watch: true,
    };
    let broker = match HwBroker::new(cfg, Arc::new(UptimeClock::new())) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("owo-hw-broker initialization error: {err}");
            return ExitCode::FAILURE;
        }
    };
    let wake_pipe = match PROCESS_WAKE_PIPE.get() {
        Some(pipe) => pipe,
        None => {
            let created = match WakePipe::new() {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("owo-hw-broker wake pipe initialization error: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let _ = PROCESS_WAKE_PIPE.set(created);
            match PROCESS_WAKE_PIPE.get() {
                Some(p) => p,
                None => return ExitCode::FAILURE,
            }
        }
    };
    let _ = wake_pipe.drain();
    STOP_WAKE_FD.store(wake_pipe.raw_write_fd(), Ordering::Release);

    let broker_arc = Arc::new(Mutex::new(broker));
    match run_owod_service_loop_with_wake(
        &socket_path,
        broker_arc,
        &STOP_REQUESTED,
        Some(wake_pipe.read_fd()),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("owo-hw-broker error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_handles_flags_and_rejects_missing_values() {
        assert!(parse_args(&["--socket".to_owned()]).is_err());
        assert!(parse_args(&["--owo-home".to_owned()]).is_err());
        assert!(parse_args(&["--unknown".to_owned()]).is_err());

        let parsed = parse_args(&["--headless-capture".to_owned(), "-V".to_owned()]);
        assert_eq!(
            parsed,
            Ok(CliOpts {
                headless_capture: Some(None),
                show_version: true,
                ..CliOpts::default()
            })
        );
    }

    #[test]
    fn all_window_flags_select_the_same_client() -> Result<(), String> {
        let expected = CliOpts {
            sim_window: true,
            ..CliOpts::default()
        };
        for flags in [
            vec!["--sim-window"],
            vec!["--sim-attach"],
            vec!["--sim-window", "--sim-attach"],
        ] {
            let args = flags.into_iter().map(String::from).collect::<Vec<_>>();
            assert_eq!(parse_args(&args)?, expected);
        }
        Ok(())
    }
}
