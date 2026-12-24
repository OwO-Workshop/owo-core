//! CLI entrypoint for `libexec/owo-buddyd` (`service_id = "buddy"`, Zone B1 zero-network).

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use owo_buddyd::{
    BUDDY_SERVICE_ID, BrainKind, BuddyError, BuddyService, BuddyServiceConfig,
    resolve_default_buddy_root, run_owod_service_loop_with_wake, should_self_exit,
    validate_single_file_buddy_dir,
};
use owo_ctl::{ServiceInstanceLock, UptimeClock, WakePipe, resolve_socket_path, wake_raw_fd};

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

struct CliArgs {
    socket_path: Option<PathBuf>,
    buddy_root: Option<PathBuf>,
    display_mode: String,
    brain: BrainKind,
    self_check: bool,
    app_mode: bool,
    open_window: bool,
    validate_buddy_dir: Option<PathBuf>,
    show_version: bool,
    show_help: bool,
}

fn parse_args() -> Result<CliArgs, BuddyError> {
    let mut args = std::env::args().skip(1);
    let mut out = CliArgs {
        socket_path: None,
        buddy_root: None,
        display_mode: "fun".to_owned(),
        brain: BrainKind::Code,
        self_check: false,
        app_mode: false,
        open_window: false,
        validate_buddy_dir: None,
        show_version: false,
        show_help: false,
    };

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                let val = args
                    .next()
                    .ok_or_else(|| BuddyError::InvalidParams("--socket requires a path".into()))?;
                out.socket_path = Some(PathBuf::from(val));
            }
            "--buddy-root" => {
                let val = args.next().ok_or_else(|| {
                    BuddyError::InvalidParams("--buddy-root requires a path".into())
                })?;
                out.buddy_root = Some(PathBuf::from(val));
            }
            "--display-mode" => {
                let val = args.next().ok_or_else(|| {
                    BuddyError::InvalidParams("--display-mode requires fun|boring".into())
                })?;
                if !matches!(val.as_str(), "fun" | "boring") {
                    return Err(BuddyError::InvalidParams(format!(
                        "invalid --display-mode '{val}' (expected fun | boring)"
                    )));
                }
                out.display_mode = val;
            }
            "--brain" => {
                let val = args.next().ok_or_else(|| {
                    BuddyError::InvalidParams("--brain requires code|local_llm|off".into())
                })?;
                out.brain = BrainKind::parse(&val)?;
            }
            "--self-check" => out.self_check = true,
            "--app" => out.app_mode = true,
            "--window" | "--open-window" => {
                out.app_mode = true;
                out.open_window = true;
            }
            "--validate-buddy" => {
                let val = args.next().ok_or_else(|| {
                    BuddyError::InvalidParams("--validate-buddy requires a directory path".into())
                })?;
                out.validate_buddy_dir = Some(PathBuf::from(val));
            }
            "--version" | "-V" => out.show_version = true,
            "--help" | "-h" => out.show_help = true,
            other => {
                return Err(BuddyError::InvalidParams(format!(
                    "unknown argument '{other}' (run with --help)"
                )));
            }
        }
    }
    Ok(out)
}

fn print_help() {
    println!(
        "owo-buddyd {} (service_id=buddy, protocol={})\n\
         Usage: owo-buddyd [OPTIONS]\n\
           --socket <path>           Path to owod.sock\n\
           --buddy-root <path>       Buddy data root (default: $OWO_HOME/buddy)\n\
           --display-mode <mode>     Initial display.mode: fun | boring\n\
           --brain <kind>            Initial brain: code | local_llm | off\n\
           --self-check              Initialize buddy.db + pack scan, print JSON status, and exit\n\
           --app                     Launch macOS menu-bar OwO Buddy.app Studio UI\n\
           --window                  Launch menu-bar UI and open the Studio window immediately\n\
           --validate-buddy <dir>    Validate a single-file buddy directory fail-closed\n\
           --version                 Print version\n\
           --help                    Print this help",
        env!("CARGO_PKG_VERSION"),
        owo_ctl::PROTOCOL_VERSION
    );
}

fn run() -> Result<(), BuddyError> {
    let cli = parse_args()?;
    if cli.show_help {
        print_help();
        return Ok(());
    }
    if cli.show_version {
        println!(
            "owo-buddyd {} (protocol={})",
            env!("CARGO_PKG_VERSION"),
            owo_ctl::PROTOCOL_VERSION
        );
        return Ok(());
    }
    if let Some(dir) = cli.validate_buddy_dir {
        let buddy = validate_single_file_buddy_dir(&dir)?;
        let out = serde_json::json!({
            "valid": true,
            "id": buddy.id,
            "label": buddy.label,
            "voice_prompt_chars": buddy.voice_prompt.as_ref().map_or(0, |v| v.chars().count()),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&out)
                .map_err(|err| BuddyError::json("serialize validate output", err))?
        );
        return Ok(());
    }

    let buddy_root = match cli.buddy_root {
        Some(path) => path,
        None => resolve_default_buddy_root()?,
    };
    let mut cfg = BuddyServiceConfig::new(buddy_root);
    cfg.display_mode = cli.display_mode.clone();
    cfg.initial_brain = cli.brain;

    if cli.self_check {
        let clock = Arc::new(UptimeClock::new());
        let (mut svc, _) = BuddyService::new_manual(cfg, clock)?;
        if !should_self_exit(&cli.display_mode) && cli.brain == BrainKind::LocalLlm {
            svc.reload_llm_models_sync();
        }
        let status = svc.status();
        let serialized = serde_json::to_string_pretty(&status)
            .map_err(|err| BuddyError::json("serialize self-check status", err))?;
        if should_self_exit(&cli.display_mode) {
            let _ = svc.shutdown_for_boring_mode()?;
        }
        println!("{serialized}");
        return Ok(());
    }

    if should_self_exit(&cli.display_mode) {
        // Keep clean Boring installs at zero disk footprint: only open & checkpoint `buddy.db`
        // if an existing database is already present on disk.
        let db_path = cfg.buddy_root.join(owo_buddyd::BUDDY_DB_FILENAME);
        if db_path.exists() {
            let db = owo_buddyd::BuddyDb::open(&db_path)?;
            let _ = db.checkpoint_and_close()?;
        }
        return Ok(());
    }

    let socket_path = match cli.socket_path {
        Some(p) => p,
        None => resolve_socket_path()?,
    };

    if cli.app_mode {
        #[cfg(target_os = "macos")]
        {
            return owo_buddyd::macos_ui::run_buddy_app(owo_buddyd::macos_ui::BuddyAppLaunchConfig {
                socket_path,
                buddy_root: cfg.buddy_root,
                display_mode: cfg.display_mode,
                initial_brain: cfg.initial_brain,
                open_window_on_launch: cli.open_window,
            });
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (socket_path, cli.open_window);
            return Err(BuddyError::InvalidParams(
                "--app / --window Studio UI requires macOS".into(),
            ));
        }
    }

    let Some(_instance_lock) =
        ServiceInstanceLock::try_acquire_for_socket(&socket_path, BUDDY_SERVICE_ID)?
    else {
        eprintln!(
            "owo-buddyd: another live instance already holds the singleton lock; exiting cleanly"
        );
        return Ok(());
    };

    #[cfg(target_os = "macos")]
    let svc = BuddyService::new_live(cfg)?;
    #[cfg(not(target_os = "macos"))]
    let (svc, _) = BuddyService::new_manual(cfg, Arc::new(UptimeClock::new()))?;

    STOP_REQUESTED.store(false, Ordering::SeqCst);
    let wake_pipe = match PROCESS_WAKE_PIPE.get() {
        Some(pipe) => pipe,
        None => {
            let created = WakePipe::new()?;
            let _ = PROCESS_WAKE_PIPE.set(created);
            PROCESS_WAKE_PIPE.get().ok_or_else(|| {
                BuddyError::InvalidParams("process wake pipe unavailable".into())
            })?
        }
    };
    let _ = wake_pipe.drain();
    STOP_WAKE_FD.store(wake_pipe.raw_write_fd(), Ordering::Release);
    install_signal_handlers();
    let shared = Arc::new(Mutex::new(svc));
    let _exit_reason = run_owod_service_loop_with_wake(
        &socket_path,
        shared,
        &STOP_REQUESTED,
        Some(wake_pipe.read_fd()),
    )?;
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("owo-buddyd error: {err}");
            ExitCode::FAILURE
        }
    }
}
