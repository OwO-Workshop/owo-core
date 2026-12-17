use owo_updater::{Result, Updater};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{env, path::{Path, PathBuf}};

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    // SAFETY: `handle_termination_signal` only stores to a lock-free `AtomicBool` (async-signal-safe).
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
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    install_signal_handlers();

    let executable = env::current_exe()?.canonicalize()?;
    let worker = resolve_worker_path(&executable);
    let mut updater = Updater::new(worker);
    if let Some(home) = resolve_owo_home_from_env() {
        updater.with_home(home)?;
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
    updater.serve_reconnecting(&socket, &STOP_REQUESTED)
}
