use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use owo_ctl::{Clock, UptimeClock, resolve_socket_path};
use owo_stats::{
    DEFAULT_CADENCE_MS, MAX_CADENCE_MS, MIN_CADENCE_MS, MacosMetricsSampler, MetricsSampler,
    SERVICE_ID, SessionsSummary, StatsConfig, StatsDaemon, StatsSnapshot, UsageMetrics,
    current_memory_footprint, validate_cadence_ms,
};

/// Async-signal-safe self-pipe write descriptor for `SIGINT`/`SIGTERM` zero-timer wakeup.
static SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    let fd = SIGNAL_WAKE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte: [u8; 1] = [1];
        // SAFETY: `write(2)` is POSIX async-signal-safe and `byte` is stack-allocated.
        let _ = unsafe { libc::write(fd, byte.as_ptr().cast(), 1) };
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct CliOpts {
    socket: Option<PathBuf>,
    cadence_ms: Option<u64>,
    once_snapshot: bool,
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
            "--once-snapshot" => {
                opts.once_snapshot = true;
                idx += 1;
            }
            "--socket" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--socket requires a path argument".to_owned());
                };
                opts.socket = Some(PathBuf::from(val));
                idx += 2;
            }
            "--cadence-ms" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--cadence-ms requires an integer (500..=1000)".to_owned());
                };
                let parsed = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --cadence-ms '{val}' (expected integer 500..=1000)"))?;
                validate_cadence_ms(parsed).map_err(|err| err.to_string())?;
                opts.cadence_ms = Some(parsed);
                idx += 2;
            }
            other => {
                return Err(format!("unknown argument '{other}' (try --help)"));
            }
        }
    }
    Ok(opts)
}

const USAGE: &str = "\
owo-stats — Zone B1 Tier 0 fallback Boring stats card daemon (service_id = \"stats\")

Usage:
  owo-stats [OPTIONS]

Options:
  --socket <path>       Path to owod.sock (defaults to resolved owo-ctl socket)
  --cadence-ms <ms>     Update cadence in ms when hw.display_active == true (500..=1000, default 1000)
  --once-snapshot       Sample host metrics once, print JSON + process memory footprint, and exit
  -V, --version         Print version and cadence limits
  -h, --help            Print this help message";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_args(&args) {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("owo-stats: {msg}");
            return ExitCode::FAILURE;
        }
    };

    if opts.show_help {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if opts.show_version {
        println!(
            "owo-stats {} (service_id={SERVICE_ID}, cadence={MIN_CADENCE_MS}..={MAX_CADENCE_MS}ms, default={DEFAULT_CADENCE_MS}ms)",
            env!("CARGO_PKG_VERSION")
        );
        return ExitCode::SUCCESS;
    }

    if opts.once_snapshot {
        let mut sampler = MacosMetricsSampler::new();
        let host = match sampler.sample() {
            Ok(h) => h,
            Err(err) => {
                eprintln!("owo-stats sample error: {err}");
                return ExitCode::FAILURE;
            }
        };
        let clock = UptimeClock::new();
        let snap = StatsSnapshot::compose(
            clock.now_ms(),
            host,
            UsageMetrics::default(),
            &SessionsSummary::default(),
        );
        let mem = current_memory_footprint();
        let payload = serde_json::json!({
            "service_id": SERVICE_ID,
            "version": env!("CARGO_PKG_VERSION"),
            "snapshot": snap,
            "memory": mem,
        });
        match serde_json::to_string_pretty(&payload) {
            Ok(s) => {
                println!("{s}");
                return ExitCode::SUCCESS;
            }
            Err(err) => {
                eprintln!("owo-stats serialize error: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    let config = match StatsConfig::new(opts.cadence_ms.unwrap_or(DEFAULT_CADENCE_MS)) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("owo-stats config error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let socket_path = match opts.socket {
        Some(p) => p,
        None => match resolve_socket_path() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("owo-stats socket resolution error: {err}");
                return ExitCode::FAILURE;
            }
        },
    };

    let clock = Arc::new(UptimeClock::new());
    let (mut daemon, wake_handle) = match StatsDaemon::connect_with_cadence_sync(
        &socket_path,
        Duration::from_secs(5),
        config,
        opts.cadence_ms.is_none(),
        MacosMetricsSampler::new(),
        clock,
    ) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("owo-stats connect error: {err}");
            return ExitCode::FAILURE;
        }
    };

    SIGNAL_WAKE_FD.store(wake_handle.raw_write_fd(), Ordering::Release);
    // SAFETY: `handle_shutdown_signal` only performs an atomic load and async-signal-safe `write(2)`.
    unsafe {
        libc::signal(
            libc::SIGINT,
            handle_shutdown_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            handle_shutdown_signal as *const () as libc::sighandler_t,
        );
    }

    let res = daemon.run();
    SIGNAL_WAKE_FD.store(-1, Ordering::Release);
    drop(wake_handle);

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("owo-stats runtime error: {err}");
            ExitCode::FAILURE
        }
    }
}
