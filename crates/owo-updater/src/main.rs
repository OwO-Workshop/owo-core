use owo_updater::{Result, Updater};
use std::{env, path::PathBuf, thread, time::Duration};

fn main() -> Result<()> {
    let executable = env::current_exe()?.canonicalize()?;
    let worker = executable.with_file_name("cutting-edge-worker.sh");
    let mut updater = Updater::new(worker);
    if let Some(current) = env::var_os("OWO_UPDATER_EXEC") {
        updater.follow_release(executable, PathBuf::from(current))?;
    }
    let socket = owo_ctl::resolve_socket_path()?;
    loop {
        if let Err(error) = updater.serve(&socket) {
            eprintln!(
                "OwO Updater lost Control. Cause: {error}. Check owod. Retrying in 5 seconds."
            );
        }
        thread::sleep(Duration::from_secs(5));
    }
}
