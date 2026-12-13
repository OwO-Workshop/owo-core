use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use owo_authd::{
    default_authd_db_path, reject_raw_credentials, validate_component_manifest,
    validate_concrete_host_id, AuthConfig, AuthDaemon, AuthService, AuthStore,
    MacOsKeychainBackend, SystemSwitchExecutor, COMPONENT_MANIFEST_JSON,
};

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

            let (store, _outcome) = AuthStore::open(&db).map_err(|e| e.to_string())?;
            let mut service =
                AuthService::new(store, MacOsKeychainBackend::new(), AuthConfig::default());
            service.set_switch_executor(Box::new(SystemSwitchExecutor));
            let mut daemon = AuthDaemon::connect(&sock, Duration::from_secs(2), service)
                .map_err(|e| e.to_string())?;
            let shutdown = Arc::new(AtomicBool::new(false));
            daemon.run_until(&shutdown).map_err(|e| e.to_string())
        }
        other => Err(format!("unknown argument '{other}'")),
    }
}
