use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use owo_ctl::{UptimeClock, resolve_socket_path};
use owo_hw_broker::{
    DEFAULT_PSRAM_BUDGET_BYTES, HwBroker, HwBrokerConfig, SimWindowBridge, USB_SETTLE_DELAY_MS,
    USB_VID_OWO_PAD, USB_VID_OWO_TERMINAL, run_headless_self_capture, run_owod_service_loop,
    run_sim_window,
};

#[derive(Debug, Default)]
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
            "--sim-window" => {
                opts.sim_window = true;
                opts.virtual_pad = true;
                opts.virtual_terminal = true;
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
                let next_val = args
                    .get(idx + 1)
                    .filter(|s| !s.starts_with("--"))
                    .cloned();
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
  --sim-window                  Launch Adapter 3 live 600x450 + k1..k3 simulator window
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
        return match run_headless_self_capture(out_path, opts.owo_home)
            .and_then(|res| {
                serde_json::to_string_pretty(&res)
                    .map_err(|e| owo_hw_broker::HwError::InvalidParams(e.to_string()))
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

    let cfg = HwBrokerConfig {
        virtual_pad: opts.virtual_pad,
        virtual_terminal: opts.virtual_terminal,
        sim_window: opts.sim_window,
        owo_home: opts.owo_home,
        socket_path: Some(socket_path.clone()),
        psram_budget_bytes: DEFAULT_PSRAM_BUDGET_BYTES,
        live_os_proc_watch: true,
    };

    let mut broker = match HwBroker::new(cfg, Arc::new(UptimeClock::new())) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("owo-hw-broker initialization error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let shutdown = Arc::new(AtomicBool::new(false));
    if opts.sim_window {
        let bridge = Arc::new(SimWindowBridge::new());
        broker.attach_sim_bridge(Arc::clone(&bridge));
        let broker_arc = Arc::new(Mutex::new(broker));
        let worker_broker = Arc::clone(&broker_arc);
        let worker_shutdown = Arc::clone(&shutdown);
        let worker_bridge = Arc::clone(&bridge);
        let worker_sock = socket_path.clone();

        let worker = thread::Builder::new()
            .name("owo-hw-owod".to_owned())
            .spawn(move || {
                if let Err(err) = run_owod_service_loop(&worker_sock, worker_broker, worker_shutdown)
                {
                    eprintln!("owo-hw-broker owod loop exited: {err}");
                }
                worker_bridge.request_shutdown();
            });

        let ui_res = run_sim_window(Arc::clone(&bridge));
        shutdown.store(true, Ordering::Release);
        if let Ok(handle) = worker {
            let _ = handle.join();
        }
        return match ui_res {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("owo-hw-broker sim window error: {err}");
                ExitCode::FAILURE
            }
        };
    }

    let broker_arc = Arc::new(Mutex::new(broker));
    match run_owod_service_loop(&socket_path, broker_arc, shutdown) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("owo-hw-broker error: {err}");
            ExitCode::FAILURE
        }
    }
}
