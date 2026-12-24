use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use owo_authd::{
    default_authd_db_path, reject_raw_credentials, validate_component_manifest,
    validate_concrete_host_id, AuthConfig, AuthDaemon, AuthService, AuthStore, HelperProbeRunner,
    MacOsKeychainBackend, ProbeSchedule, SystemSwitchExecutor, COMPONENT_MANIFEST_JSON,
    DEFAULT_PROBE_HELPER_TIMEOUT, DEFAULT_PROBE_INTERVAL,
};
use owo_ctl::{wake_raw_fd, WakePipe};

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

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("owo-authd error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.first().map(String::as_str) == Some("--version") {
        println!(
            "owo-authd {} (protocol {})",
            env!("CARGO_PKG_VERSION"),
            owo_ctl::PROTOCOL_VERSION
        );
        return Ok(());
    }

    match args[0].as_str() {
        "--validate-manifest" => {
            let manifest =
                validate_component_manifest(COMPONENT_MANIFEST_JSON).map_err(|e| e.to_string())?;
            println!(
                "manifest ok (service_id={}, schema_version={})",
                manifest
                    .get("service_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown"),
                manifest
                    .get("schema_version")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
            );
            Ok(())
        }
        "--check-host-id" => {
            let candidate = args
                .get(1)
                .ok_or_else(|| "--check-host-id requires a <host_id> argument".to_owned())?;
            let valid = validate_concrete_host_id(Some(candidate)).map_err(|e| e.to_string())?;
            println!("host_id ok: {valid}");
            Ok(())
        }
        "--check-metadata" => {
            let text = args
                .get(1)
                .ok_or_else(|| "--check-metadata requires a <text> argument".to_owned())?;
            reject_raw_credentials("metadata", text).map_err(|e| e.to_string())?;
            println!("metadata ok");
            Ok(())
        }
        "--serve" => {
            let mut socket_path: Option<PathBuf> = None;
            let mut db_path: Option<PathBuf> = None;
            let mut probe_interval_secs: Option<u64> = None;
            let mut idx = 1usize;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--socket" => {
                        idx = idx.saturating_add(1);
                        let p = args
                            .get(idx)
                            .ok_or_else(|| "--socket requires a path".to_owned())?;
                        socket_path = Some(PathBuf::from(p));
                    }
                    "--db" => {
                        idx = idx.saturating_add(1);
                        let p = args
                            .get(idx)
                            .ok_or_else(|| "--db requires a path".to_owned())?;
                        db_path = Some(PathBuf::from(p));
                    }
                    "--probe-interval-secs" => {
                        idx = idx.saturating_add(1);
                        let raw = args
                            .get(idx)
                            .ok_or_else(|| "--probe-interval-secs requires seconds".to_owned())?;
                        let secs: u64 = raw.parse().map_err(|_| {
                            format!("invalid --probe-interval-secs '{raw}': expected positive integer")
                        })?;
                        if secs == 0 {
                            return Err(
                                "--probe-interval-secs must be greater than 0".to_owned(),
                            );
                        }
                        probe_interval_secs = Some(secs);
                    }
                    other => return Err(format!("unknown flag '{other}'")),
                }
                idx = idx.saturating_add(1);
            }

            let sock = match socket_path {
                Some(p) => p,
                None => owo_ctl::resolve_socket_path().map_err(|e| e.to_string())?,
            };
            let db = match db_path {
                Some(p) => p,
                None => default_authd_db_path().map_err(|e| e.to_string())?,
            };
            let probe_interval = resolve_probe_interval(probe_interval_secs)?;
            let probe_helper = std::env::var_os("OWO_AUTH_PROBE_HELPER")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);

            let (store, _outcome) = AuthStore::open(&db).map_err(|e| e.to_string())?;
            let mut service =
                AuthService::new(store, MacOsKeychainBackend::new(), AuthConfig::default());
            service.set_switch_executor(Box::new(SystemSwitchExecutor));
            let schedule = configure_probe_helper(&mut service, probe_helper, probe_interval);
            STOP_REQUESTED.store(false, Ordering::SeqCst);
            let wake_pipe = match PROCESS_WAKE_PIPE.get() {
                Some(pipe) => pipe,
                None => {
                    let created = WakePipe::new().map_err(|e| e.to_string())?;
                    let _ = PROCESS_WAKE_PIPE.set(created);
                    PROCESS_WAKE_PIPE
                        .get()
                        .ok_or_else(|| "process wake pipe unavailable".to_owned())?
                }
            };
            let _ = wake_pipe.drain();
            STOP_WAKE_FD.store(wake_pipe.raw_write_fd(), Ordering::Release);
            install_signal_handlers();
            AuthDaemon::run_reconnecting_with_wake(
                &sock,
                service,
                Some(schedule),
                &STOP_REQUESTED,
                Some(wake_pipe.read_fd()),
            )
            .map_err(|e| e.to_string())
        }
        other => Err(format!("unknown argument '{other}'")),
    }
}

fn configure_probe_helper<K: owo_authd::KeychainBackend>(
    service: &mut AuthService<K>,
    probe_helper: Option<PathBuf>,
    probe_interval: Duration,
) -> ProbeSchedule {
    match probe_helper {
        Some(helper) => {
            service.set_workspace_helper(helper.clone(), DEFAULT_PROBE_HELPER_TIMEOUT);
            service.set_probe_runner(Box::new(HelperProbeRunner::with_helper(
                helper.clone(),
                DEFAULT_PROBE_HELPER_TIMEOUT,
            )));
            ProbeSchedule::with_helper(probe_interval, helper, DEFAULT_PROBE_HELPER_TIMEOUT)
        }
        None => {
            service.set_probe_runner(Box::new(HelperProbeRunner::new()));
            ProbeSchedule::new(probe_interval)
        }
    }
}

fn resolve_probe_interval(flag_secs: Option<u64>) -> Result<Duration, String> {
    if let Some(secs) = flag_secs {
        return Ok(Duration::from_secs(secs));
    }
    if let Some(raw) = std::env::var_os("OWO_AUTH_PROBE_INTERVAL_MS").filter(|v| !v.is_empty()) {
        let text = raw.to_string_lossy();
        let ms: u64 = text.parse().map_err(|_| {
            format!("invalid OWO_AUTH_PROBE_INTERVAL_MS '{text}': expected positive integer")
        })?;
        if ms == 0 {
            return Err("OWO_AUTH_PROBE_INTERVAL_MS must be greater than 0".to_owned());
        }
        return Ok(Duration::from_millis(ms));
    }
    Ok(DEFAULT_PROBE_INTERVAL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use owo_authd::MemoryKeychainBackend;
    use serde_json::{json, Value};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::thread;

    #[test]
    fn configure_probe_helper_wires_workspace_helper() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "owo-authd-main-helper-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;
        let helper = root.join("probe-helper");
        fs::write(
            &helper,
            "#!/bin/sh\necho '{\"issues\":[{\"number\":99,\"title\":\"Wired helper\"}],\"profiles\":[],\"quota\":null}'\n",
        )?;
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;

        let (store, _) = AuthStore::open(&root.join("auth.db"))?;
        let mut service =
            AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
        let _schedule = configure_probe_helper(
            &mut service,
            Some(helper),
            Duration::from_secs(30),
        );

        let args = serde_json::from_value(json!({ "cwd": root }))?;
        let (started, _) = service.dispatch_action("workspace_refresh", args)?;
        assert_eq!(started.get("refreshing"), Some(&Value::Bool(true)));

        let mut loaded = false;
        for _ in 0..80 {
            let (status, _) = service.dispatch_action(
                "workspace_status",
                serde_json::from_value(json!({ "cwd": root }))?,
            )?;
            if status.get("refreshing") == Some(&Value::Bool(false))
                && status
                    .get("tickets")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.first()
                            .and_then(|t| t.get("title"))
                            .and_then(Value::as_str)
                            == Some("Wired helper")
                    })
            {
                loaded = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = fs::remove_dir_all(&root);
        assert!(loaded, "workspace_refresh should use configured OWO_AUTH_PROBE_HELPER");
        Ok(())
    }
}
