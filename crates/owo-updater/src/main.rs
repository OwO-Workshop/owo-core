use owo_ctl::SignalWake;
use owo_updater::{Result, Updater};
use std::{
    env,
    path::{Path, PathBuf},
};

fn resolve_worker_path(executable: &Path) -> PathBuf {
    let sibling = executable.with_file_name("cutting-edge-worker.sh");
    if sibling.is_file() {
        return sibling;
    }
    if let Some(parent) = executable.parent() {
        let in_libexec = parent.join("libexec").join("cutting-edge-worker.sh");
        if in_libexec.is_file() {
            return in_libexec;
        }
        if let Some(grandparent) = parent.parent() {
            let parent_libexec = grandparent.join("libexec").join("cutting-edge-worker.sh");
            if parent_libexec.is_file() {
                return parent_libexec;
            }
        }
    }
    sibling
}

fn resolve_owo_home_from_env() -> Option<PathBuf> {
    if let Some(raw) = env::var_os("OWO_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(raw));
    }
    env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".owo"))
}

fn main() -> Result<()> {
    let signal_wake = SignalWake::install()?;

    let executable = env::current_exe()?.canonicalize()?;
    let worker = resolve_worker_path(&executable);
    let mut updater = Updater::new(worker);
    if let Some(home) = resolve_owo_home_from_env() {
        updater.with_home(home);
    }
    if let Some(current) = env::var_os("OWO_UPDATER_EXEC") {
        updater.follow_release(executable, PathBuf::from(current))?;
    }
    let socket = owo_ctl::resolve_socket_path()?;
    let Some(_instance_lock) =
        owo_ctl::ServiceInstanceLock::try_acquire_for_socket(&socket, "updater")?
    else {
        eprintln!(
            "owo-updater: another live instance already holds the singleton lock; exiting cleanly"
        );
        return Ok(());
    };
    updater.serve_reconnecting_with_wake(
        &socket,
        signal_wake.stop_flag(),
        Some(signal_wake.read_fd()),
    )
}
