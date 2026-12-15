//! Standalone native macOS `OwO Buddy.app` menu-bar & Studio UI entrypoint (Zone B1 zero-network).
//!
//! Double-clicking `OwO Buddy.app` executes this binary with zero flags and opens the native
//! macOS menu-bar `NSStatusItem` + pinnable floating Studio window routed 100% through `owod.sock`.

use std::path::PathBuf;
use std::process::ExitCode;

use owo_buddyd::{
    resolve_default_buddy_root, should_self_exit, BrainKind, BuddyDb, BuddyError,
    BUDDY_DB_FILENAME,
};
use owo_ctl::resolve_socket_path;

struct AppCliArgs {
    socket_path: Option<PathBuf>,
    buddy_root: Option<PathBuf>,
    display_mode: String,
    brain: BrainKind,
    open_window: bool,
    show_version: bool,
    show_help: bool,
}

fn parse_args() -> Result<AppCliArgs, BuddyError> {
    let mut args = std::env::args().skip(1);
    let mut out = AppCliArgs {
        socket_path: None,
        buddy_root: None,
        display_mode: "fun".to_owned(),
        brain: BrainKind::Code,
        open_window: false,
        show_version: false,
        show_help: false,
    };

    while let Some(arg) = args.next() {
        // macOS Finder/LaunchServices may pass `-psn_0_...` to `.app` executables.
        if arg.starts_with("-psn_") {
            continue;
        }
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
            "--window" | "--open-window" => out.open_window = true,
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
        "owo-buddy-app {} (OwO Buddy.app, service_id=buddy, protocol={})\n\
         Usage: owo-buddy-app [OPTIONS]\n\
           --socket <path>           Path to owod.sock\n\
           --buddy-root <path>       Buddy data root (default: $OWO_HOME/buddy)\n\
           --display-mode <mode>     Initial display.mode: fun | boring\n\
           --brain <kind>            Initial brain: code | local_llm | off\n\
           --window                  Open the floating Studio window immediately on launch\n\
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
            "owo-buddy-app {} (protocol={})",
            env!("CARGO_PKG_VERSION"),
            owo_ctl::PROTOCOL_VERSION
        );
        return Ok(());
    }

    let buddy_root = match cli.buddy_root {
        Some(path) => path,
        None => resolve_default_buddy_root()?,
    };

    if should_self_exit(&cli.display_mode) {
        let db_path = buddy_root.join(BUDDY_DB_FILENAME);
        if db_path.exists() {
            let db = BuddyDb::open(&db_path)?;
            let _ = db.checkpoint_and_close()?;
        }
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        let socket_path = match cli.socket_path {
            Some(p) => p,
            None => resolve_socket_path()?,
        };
        owo_buddyd::macos_ui::run_buddy_app(owo_buddyd::macos_ui::BuddyAppLaunchConfig {
            socket_path,
            buddy_root,
            display_mode: cli.display_mode,
            initial_brain: cli.brain,
            open_window_on_launch: cli.open_window,
        })
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (cli.socket_path, buddy_root, cli.brain, cli.open_window);
        Err(BuddyError::InvalidParams(
            "OwO Buddy.app native Studio UI requires macOS".into(),
        ))
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("owo-buddy-app error: {err}");
            ExitCode::FAILURE
        }
    }
}
