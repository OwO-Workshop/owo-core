//! Opt-in development updates. Only the external worker uses GitHub.
mod hub;

use hub::Hub;
use owo_ctl::{
    AbilityManifest, BackoffConfig, Clock, CtlError, ErrorCode, ErrorObject, FdPollerWaker,
    ForwardedServiceCall, HostEvent, HostStep, IdempotencyTable, ProductDaemonRunner, RunnerExit,
    SessionExit, StepAction, SyncCursor, SyncStep, UptimeClock,
};
use serde_json::{json, Map, Value};
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::fd::RawFd,
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const KEY: &str = "updater.cutting-edge";
const TAIL: usize = 4096;

/// Default worker watchdog timeout (25 minutes).
pub const DEFAULT_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(25 * 60);

/// Maximum number of persistent worker build logs retained under `$OWO_HOME/global/logs/updater/`.
pub const MAX_PERSISTED_BUILD_LOGS: usize = 5;

/// Durable updater status state filename under `$OWO_HOME/global/`.
pub const UPDATER_STATE_FILENAME: &str = "updater-state.json";

/// Persisted updater environment filename under `$OWO_HOME/global/`.
pub const UPDATER_ENV_FILENAME: &str = "updater-env.json";

const MAX_STATE_FILE_BYTES: u64 = 1024 * 1024;
const MAX_ENV_FILE_BYTES: u64 = 64 * 1024;
const MAX_RELEASE_META_BYTES: u64 = 128 * 1024;

static LOG_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn manifest() -> Result<AbilityManifest> {
    let schema = json!({
        "type": "object",
        "properties": {
            "cutting-edge": {"type": "boolean"},
            "config_rev": {"type": "integer"},
            "running": {"type": "boolean"},
            "last": {"type": ["object", "null"]},
            "installed_commits": {"type": "object"}
        }
    });
    let commands = [
        (
            "status",
            "Read the cutting-edge setting and latest update result.",
        ),
        (
            "enable",
            "Enable hourly cutting-edge updates for installed development products.",
        ),
        (
            "disable",
            "Disable new cutting-edge checks. Active work finishes.",
        ),
        (
            "check",
            "Check and apply changed development products now if enabled.",
        ),
    ]
    .map(|(verb, description)| {
        json!({
            "name": format!("updater.{verb}"),
            "description": description,
            "input_schema": {"type": "object", "properties": {}, "additionalProperties": false},
            "output_schema": schema,
            "requires_approval": false,
            "idempotent": verb != "check",
            "risk_tier": if verb == "status" { "read_only" } else { "write" }
        })
    });
    Ok(serde_json::from_value(
        json!({"commands": commands, "state_schemas": {"status": schema}}),
    )?)
}

fn now() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

fn now_saturating_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok(file)
}

fn ensure_dir_0700(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("'{}' is a symlink or not a directory", dir.display()),
                ));
            }
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        }
        Err(err) => Err(err),
    }
}

fn write_atomic_0600(dest: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dest) {
        if meta.file_type().is_symlink() || meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing to overwrite non-regular '{}'", dest.display()),
            ));
        }
    }
    let parent = dest
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "destination has no parent"))?;
    ensure_dir_0700(parent)?;
    let seq = LOG_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{}.{}.{seq}.tmp",
        dest.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("updater"),
        std::process::id()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Loads optional persisted environment variables from `$OWO_HOME/global/updater-env.json`.
pub fn load_updater_env(home: &Path) -> BTreeMap<String, String> {
    let path = home.join("global").join(UPDATER_ENV_FILENAME);
    let Ok(file) = open_regular_nofollow(&path) else {
        return BTreeMap::new();
    };
    let mut buf = Vec::new();
    if file
        .take(MAX_ENV_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .is_err()
    {
        return BTreeMap::new();
    }
    if buf.len() as u64 > MAX_ENV_FILE_BYTES {
        return BTreeMap::new();
    }
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&buf) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (k, v) in map {
        if k.is_empty() || k == "OWO_UPDATE_MANAGED" || k.bytes().any(|b| b == 0 || b == b'=') {
            continue;
        }
        if let Some(s) = v.as_str() {
            if !s.bytes().any(|b| b == 0) {
                out.insert(k, s.to_owned());
            }
        }
    }
    out
}

/// Reads installed product commits from `$OWO_HOME/global/releases/current/release.json`
/// and legacy `.cutting-edge-<product>` receipts.
#[must_use]
pub fn read_installed_commits(home: Option<&Path>) -> Value {
    let Some(home) = home else {
        return Value::Object(Map::new());
    };
    let current = home.join("global").join("releases").join("current");
    let Ok(resolved) = current.canonicalize() else {
        return Value::Object(Map::new());
    };
    let mut commits: BTreeMap<String, String> = BTreeMap::new();

    // 1. Read `release.json` commits map when present.
    let meta_path = resolved.join("release.json");
    if let Ok(file) = open_regular_nofollow(&meta_path) {
        let mut buf = Vec::new();
        if file
            .take(MAX_RELEASE_META_BYTES + 1)
            .read_to_end(&mut buf)
            .is_ok()
            && (buf.len() as u64) <= MAX_RELEASE_META_BYTES
        {
            if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&buf) {
                if let Some(Value::Object(cmap)) = obj.get("commits") {
                    for (prod, sha) in cmap {
                        if let Some(s) = sha.as_str() {
                            if !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit()) {
                                commits.insert(prod.clone(), s.to_ascii_lowercase());
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Merge legacy `.cutting-edge-<product>` receipts when not already populated.
    for product in ["core", "speak", "macros", "frame"] {
        if commits.contains_key(product) {
            continue;
        }
        let receipt = resolved.join(format!(".cutting-edge-{product}"));
        if let Ok(mut file) = open_regular_nofollow(&receipt) {
            let mut raw = String::new();
            if file.read_to_string(&mut raw).is_ok() {
                let trimmed = raw.trim();
                if trimmed.len() == 40 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
                    commits.insert(product.to_owned(), trimmed.to_ascii_lowercase());
                }
            }
        }
    }

    let map: Map<String, Value> = commits
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    Value::Object(map)
}

fn prepare_build_log(home: &Path) -> io::Result<(PathBuf, File)> {
    let logs_dir = home.join("global").join("logs").join("updater");
    ensure_dir_0700(&logs_dir)?;
    let seq = LOG_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = now_saturating_ms();
    let log_path = logs_dir.join(format!("build-{ts:015}-{seq:04}.log"));
    let file = OpenOptions::new()
        .create_new(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&log_path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    prune_build_logs(&logs_dir, MAX_PERSISTED_BUILD_LOGS);
    Ok((log_path, file))
}

fn prune_build_logs(logs_dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(logs_dir) else {
        return;
    };
    let mut logs: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            if name.starts_with("build-") && name.ends_with(".log") {
                let path = entry.path();
                if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
                    return Some(path);
                }
            }
            None
        })
        .collect();
    logs.sort();
    let remove_count = logs.len().saturating_sub(keep);
    for stale in logs.into_iter().take(remove_count) {
        let _ = fs::remove_file(stale);
    }
}

fn terminate_process_group(child: &mut std::process::Child, grace: Duration) {
    let Ok(pgid) = i32::try_from(child.id()) else {
        return;
    };
    if pgid <= 0 {
        return;
    }
    // SAFETY: `pgid` is a valid positive child process group ID created via `process_group(0)`.
    unsafe {
        let _ = libc::kill(-pgid, libc::SIGTERM);
    }
    let deadline = Instant::now() + grace;
    let mut reaped = false;
    while Instant::now() < deadline {
        if !reaped && matches!(child.try_wait(), Ok(Some(_))) {
            reaped = true;
        }
        // SAFETY: signal 0 probes whether any process remains in the group without delivering a signal.
        let alive = unsafe { libc::kill(-pgid, 0) };
        if reaped && alive != 0 {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    // SAFETY: escalate to SIGKILL on the isolated worker process group after grace expiry.
    unsafe {
        let _ = libc::kill(-pgid, libc::SIGKILL);
    }
}

/// Runs the external update worker under a process-group watchdog timeout, persisting build logs
/// (last 5 kept) and loading `$OWO_HOME/global/updater-env.json` when `home` is configured.
pub fn run_worker(worker: &Path, home: Option<&Path>, timeout: Duration) -> io::Result<Value> {
    let (mut reader, writer) = io::pipe()?;
    let log_bundle = match home {
        Some(h) => match prepare_build_log(h) {
            Ok((path, file)) => Some((path, file)),
            Err(err) => {
                eprintln!("owo-updater: failed to create persistent build log: {err}");
                None
            }
        },
        None => None,
    };
    let log_path = log_bundle.as_ref().map(|(p, _)| p.clone());
    let mut log_writer = log_bundle.map(|(_, f)| f);

    let mut cmd = Command::new(worker);
    if let Some(h) = home {
        for (k, v) in load_updater_env(h) {
            cmd.env(k, v);
        }
    }
    if let Some(ref lp) = log_path {
        cmd.env("OWO_UPDATER_LOG_FILE", lp);
    }
    cmd.env("OWO_UPDATE_MANAGED", "1")
        .stdin(Stdio::null())
        .stderr(writer.try_clone()?)
        .stdout(writer)
        .process_group(0);

    let mut child = cmd.spawn()?;
    drop(cmd);

    let reader_handle = thread::Builder::new().spawn(move || -> io::Result<String> {
        let mut tail = Vec::with_capacity(TAIL);
        let mut block = [0u8; TAIL];
        loop {
            match reader.read(&mut block) {
                Ok(0) => break Ok(String::from_utf8_lossy(&tail).trim().to_owned()),
                Ok(n) => {
                    if let Some(ref mut log_file) = log_writer {
                        let _ = log_file.write_all(&block[..n]);
                    }
                    tail.drain(..(tail.len() + n).saturating_sub(TAIL));
                    tail.extend_from_slice(&block[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => break Err(e),
            }
        }
    })?;

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let exit_status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            let grace = Duration::from_secs(5).min(timeout);
            terminate_process_group(&mut child, grace);
            break child.wait()?;
        }
        thread::sleep(Duration::from_millis(25));
    };

    let output_str = match reader_handle.join() {
        Ok(Ok(s)) => s,
        Ok(Err(err)) => return Err(err),
        Err(_) => String::new(),
    };

    let mut report = Map::new();
    if timed_out {
        let timeout_secs = timeout.as_secs();
        let suffix = format!("[worker timed out after {timeout_secs}s]");
        let combined = if output_str.is_empty() {
            suffix
        } else {
            format!("{output_str}\n{suffix}")
        };
        report.insert("success".to_owned(), Value::Bool(false));
        report.insert("timed_out".to_owned(), Value::Bool(true));
        report.insert("timeout_secs".to_owned(), Value::from(timeout_secs));
        report.insert("exit_code".to_owned(), Value::Null);
        report.insert("output".to_owned(), Value::String(combined));
    } else {
        report.insert("success".to_owned(), Value::Bool(exit_status.success()));
        report.insert("exit_code".to_owned(), json!(exit_status.code()));
        report.insert("output".to_owned(), Value::String(output_str));
    }
    if let Some(lp) = log_path {
        report.insert(
            "log_path".to_owned(),
            Value::String(lp.display().to_string()),
        );
    }
    Ok(Value::Object(report))
}

pub struct Updater {
    worker: PathBuf,
    active: Option<JoinHandle<io::Result<Value>>>,
    last: Value,
    release: Option<(PathBuf, PathBuf)>,
    home: Option<PathBuf>,
    watchdog_timeout: Duration,
    last_session_wakeups: u64,
    idempotency: IdempotencyTable,
    clock: UptimeClock,
}

impl Updater {
    pub fn new(worker: PathBuf) -> Self {
        Self {
            worker,
            active: None,
            last: Value::Null,
            release: None,
            home: None,
            watchdog_timeout: DEFAULT_WATCHDOG_TIMEOUT,
            last_session_wakeups: 0,
            idempotency: IdempotencyTable::default(),
            clock: UptimeClock::new(),
        }
    }

    /// Returns the reactor wakeup count recorded by the most recent session (0 during idle wait).
    #[must_use]
    pub const fn last_session_wakeups(&self) -> u64 {
        self.last_session_wakeups
    }

    /// Configures `$OWO_HOME` for durable `updater-state.json`, persistent last-5 build logs,
    /// `updater-env.json` loading, and `installed_commits` reporting.
    pub fn with_home(&mut self, home: PathBuf) {
        let loaded = self.load_persisted_state(&home);
        if self.last.is_null() && !loaded.is_null() {
            self.last = loaded;
        }
        self.home = Some(home);
    }

    fn load_persisted_state(&self, home: &Path) -> Value {
        let path = home.join("global").join(UPDATER_STATE_FILENAME);
        let Ok(file) = open_regular_nofollow(&path) else {
            return Value::Null;
        };
        let mut buf = Vec::new();
        if file
            .take(MAX_STATE_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .is_err()
        {
            return Value::Null;
        }
        if buf.len() as u64 > MAX_STATE_FILE_BYTES {
            return Value::Null;
        }
        match serde_json::from_slice::<Value>(&buf) {
            Ok(Value::Object(mut obj)) => obj.remove("last").unwrap_or(Value::Null),
            _ => Value::Null,
        }
    }

    fn persist_state(&self) {
        let Some(ref home) = self.home else {
            return;
        };
        let path = home.join("global").join(UPDATER_STATE_FILENAME);
        let payload = json!({
            "schema_version": 1,
            "updated_unix_ms": now_saturating_ms(),
            "last": self.last,
        });
        match serde_json::to_vec_pretty(&payload) {
            Ok(bytes) => {
                if let Err(err) = write_atomic_0600(&path, &bytes) {
                    eprintln!("owo-updater: failed to persist '{}': {err}", path.display());
                }
            }
            Err(err) => {
                eprintln!("owo-updater: failed to serialize updater state: {err}");
            }
        }
    }

    /// Follow the stable release pointer only after the worker has finished.
    pub fn follow_release(&mut self, executable: PathBuf, current: PathBuf) -> Result<()> {
        if let Ok(previous) = std::env::var("OWO_UPDATE_PREVIOUS") {
            match serde_json::from_str(&previous) {
                Ok(parsed) => self.last = parsed,
                Err(err) => {
                    eprintln!("owo-updater: ignoring malformed OWO_UPDATE_PREVIOUS: {err}");
                }
            }
        }
        self.release = Some((executable, current));
        Ok(())
    }

    fn resolve_refresh_target(current: &Path) -> io::Result<PathBuf> {
        match current.canonicalize() {
            Ok(path) => Ok(path),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                // Smooth legacy -> canonical transition: if LaunchAgent `OWO_UPDATER_EXEC` still
                // points to `releases/current/owo-updater`, follow `releases/current/libexec/owo-updater`.
                if current.file_name().and_then(|n| n.to_str()) == Some("owo-updater") {
                    if let Some(parent) = current.parent() {
                        let canonical = parent.join("libexec").join("owo-updater");
                        if let Ok(resolved) = canonical.canonicalize() {
                            return Ok(resolved);
                        }
                    }
                }
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    fn refresh(&self) -> Result<()> {
        if let Some((executable, current)) = &self.release {
            let target = Self::resolve_refresh_target(current)?;
            if *executable != target {
                return Err(Command::new(target)
                    .envs([("OWO_UPDATE_PREVIOUS", self.last.to_string())])
                    .exec()
                    .into());
            }
        }
        Ok(())
    }

    fn status(
        &self,
        host: &mut owo_ctl::DaemonHost<std::os::unix::net::UnixStream>,
        setting: Option<(bool, u64)>,
    ) -> Result<Value> {
        let mut config =
            Value::Object(host.call("config.get", serde_json::from_value(json!({"key": KEY}))?)?);
        let mut enabled = config["value"] == true;
        if let Some((want, deadline)) = setting.filter(|(want, _)| *want != enabled) {
            if now()? >= deadline {
                return Err("Update request expired".into());
            }
            config = Value::Object(host.call(
                "config.set",
                serde_json::from_value(
                    json!({"entries": [{"key": KEY, "value": want}], "expected_rev": config["config_rev"]}),
                )?,
            )?);
            enabled = want;
        }
        Ok(json!({
            "cutting-edge": enabled,
            "config_rev": config["config_rev"],
            "running": self.active.is_some(),
            "last": self.last,
            "installed_commits": read_installed_commits(self.home.as_deref()),
        }))
    }

    fn publish(
        host: &mut owo_ctl::DaemonHost<std::os::unix::net::UnixStream>,
        status: &Value,
    ) -> Result<()> {
        let _ = host.call(
            "state.publish",
            serde_json::from_value(
                json!({"service_id": "updater", "key": "status", "payload": status}),
            )?,
        )?;
        if let Some(rev) = status.get("config_rev").and_then(Value::as_u64) {
            let _ = host.publish_config_applied("updater", rev);
        }
        Ok(())
    }

    fn invoke(
        &mut self,
        host: &mut owo_ctl::DaemonHost<std::os::unix::net::UnixStream>,
        call: &ForwardedServiceCall,
        worker_waker: Option<FdPollerWaker>,
    ) -> std::result::Result<Map<String, Value>, ErrorObject> {
        if call.service_id != "updater" || !call.arguments.is_empty() {
            return Err(ErrorObject::new(
                ErrorCode::InvalidParams,
                "Expected updater action with no arguments",
            ));
        }
        let setting = match call.action.as_str() {
            "enable" => Some(true),
            "disable" => Some(false),
            "status" | "check" => None,
            _ => {
                return Err(ErrorObject::new(
                    ErrorCode::InvalidParams,
                    "Unknown updater action",
                ))
            }
        };
        let deadline = call
            .deadline_unix_ms
            .ok_or_else(|| ErrorObject::new(ErrorCode::InvalidParams, "Missing deadline"))?;
        let now_ms = now().map_err(|e| ErrorObject::new(ErrorCode::InternalError, e.to_string()))?;
        if now_ms >= deadline {
            return Err(ErrorObject::new(
                ErrorCode::Timeout,
                "Update request expired",
            ));
        }
        let mut status = self
            .status(host, setting.map(|want| (want, deadline)))
            .map_err(|e| ErrorObject::new(ErrorCode::InvalidParams, e.to_string()))?;
        if call.action == "check" {
            if status["cutting-edge"] != true {
                return Err(ErrorObject::new(
                    ErrorCode::InvalidParams,
                    "Cutting-edge disabled. Run owo updater enable first",
                ));
            }
            if self.active.is_some() {
                return Err(ErrorObject::new(
                    ErrorCode::Conflict,
                    "Update already running",
                ));
            }
            let worker = self.worker.clone();
            let home = self.home.clone();
            let timeout = self.watchdog_timeout;
            let now_ms =
                now().map_err(|e| ErrorObject::new(ErrorCode::InternalError, e.to_string()))?;
            if now_ms >= deadline {
                return Err(ErrorObject::new(
                    ErrorCode::Timeout,
                    "Update request expired",
                ));
            }
            let handle = thread::Builder::new()
                .spawn(move || {
                    let res = run_worker(&worker, home.as_deref(), timeout);
                    if let Some(w) = worker_waker {
                        let _ = w.wake();
                    }
                    res
                })
                .map_err(|e| ErrorObject::new(ErrorCode::InternalError, e.to_string()))?;
            self.active = Some(handle);
            status["running"] = json!(true);
        }
        serde_json::from_value(status)
            .map_err(|e| ErrorObject::new(ErrorCode::InternalError, e.to_string()))
    }

    pub fn serve(&mut self, socket: &Path) -> Result<()> {
        let mut hub = Hub::open(socket)?;
        let shutdown = AtomicBool::new(false);
        let _ = self.serve_session(&mut hub, &shutdown, None)?;
        Ok(())
    }

    /// Runs `owo-updater` with automatic hub reconnection via [`owo_ctl::ProductDaemonRunner`],
    /// exiting cleanly on `shutdown` / `lifecycle.quit` or returning `Err` on security halt.
    pub fn serve_reconnecting(&mut self, socket: &Path, shutdown: &AtomicBool) -> Result<()> {
        self.serve_reconnecting_with_wake(socket, shutdown, None)
    }

    /// Same as [`Self::serve_reconnecting`], registering `wake_fd` (e.g., from
    /// [`owo_ctl::SignalWake::read_fd`]) on [`owo_ctl::FdPoller`] so idle sessions block
    /// indefinitely (`0 Hz` wakeups) and exit within `< 50 ms` on `SIGINT`/`SIGTERM`.
    pub fn serve_reconnecting_with_wake(
        &mut self,
        socket: &Path,
        shutdown: &AtomicBool,
        wake_fd: Option<RawFd>,
    ) -> Result<()> {
        let last_logged_err: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
        let mut runner = ProductDaemonRunner::new_uptime(
            BackoffConfig::default(),
            0x5550_4441_u64 ^ u64::from(std::process::id()),
        )
        .with_socket_path(socket);

        let cursor_slot = std::cell::RefCell::new(SyncCursor::new());
        let exit = runner.run(
            shutdown,
            || match Hub::open_ctl_with_cursor(socket, cursor_slot.borrow().clone()) {
                Ok(hub) => {
                    *last_logged_err.borrow_mut() = None;
                    Ok(hub)
                }
                Err(err) => {
                    let msg = err.to_string();
                    let mut logged = last_logged_err.borrow_mut();
                    if logged.as_deref() != Some(msg.as_str()) {
                        eprintln!(
                            "OwO Updater lost Control. Cause: {msg}. Check owod. Retrying with backoff."
                        );
                        *logged = Some(msg);
                    }
                    Err(err)
                }
            },
            |mut hub| {
                let outcome = match self.serve_session(&mut hub, shutdown, wake_fd) {
                    Ok(session_exit) => session_exit,
                    Err(err) => {
                        let msg = err.to_string();
                        let mut logged = last_logged_err.borrow_mut();
                        if logged.as_deref() != Some(msg.as_str()) {
                            eprintln!(
                                "OwO Updater lost Control. Cause: {msg}. Check owod. Retrying with backoff."
                            );
                            *logged = Some(msg);
                        }
                        SessionExit::Disconnected
                    }
                };
                *cursor_slot.borrow_mut() = hub.cursor();
                outcome
            },
        );

        if exit == RunnerExit::SecurityHalted {
            let msg = runner.last_error().map_or_else(
                || "hub peer security check failed".to_owned(),
                ToString::to_string,
            );
            return Err(msg.into());
        }
        Ok(())
    }

    fn serve_session(
        &mut self,
        hub: &mut Hub,
        shutdown: &AtomicBool,
        wake_fd: Option<RawFd>,
    ) -> Result<SessionExit> {
        let mut published = self.status(hub.host_mut(), None)?;
        Self::publish(hub.host_mut(), &published)?;

        let reactor_waker: Arc<Mutex<Option<FdPollerWaker>>> = Arc::new(Mutex::new(None));
        let waker_setter = Arc::clone(&reactor_waker);

        let outcome = hub
            .host_mut()
            .run_reactor::<Box<dyn std::error::Error>, _, _>(
                shutdown,
                wake_fd,
                move |w| {
                    if let Ok(mut slot) = waker_setter.lock() {
                        *slot = Some(w);
                    }
                },
                |host, step| match step {
                    HostStep::Tick => {
                        if self.active.as_ref().is_some_and(JoinHandle::is_finished) {
                            let task = self.active.take().ok_or("Missing worker")?;
                            self.last = match task
                                .join()
                                .map_err(|_| "Update worker thread failed")?
                            {
                                Ok(report) => report,
                                Err(err) => json!({"success": false, "output": err.to_string()}),
                            };
                            self.last["finished_unix_ms"] = json!(now()?);
                            self.persist_state();
                            published = self.status(host, None)?;
                            Self::publish(host, &published)?;
                            if let Err(err) = self.refresh() {
                                eprintln!("Could not reload updater: {err}");
                            }
                        }
                        let timeout = if wake_fd.is_some() {
                            None
                        } else {
                            Some(Duration::from_millis(200))
                        };
                        Ok(StepAction::Wait(timeout))
                    }
                    HostStep::Event(ev) => match ev {
                        HostEvent::Request { id, method, params } => {
                            if method != "service.call" {
                                host.reply_err(
                                    id,
                                    ErrorObject::new(
                                        ErrorCode::MethodNotFound,
                                        "Expected service.call",
                                    ),
                                )?;
                                return Ok(StepAction::Continue);
                            }
                            let call = match ForwardedServiceCall::from_params_map(params) {
                                Ok(c) => c,
                                Err(err) => {
                                    host.reply_err(id, err.to_error_object())?;
                                    return Ok(StepAction::Continue);
                                }
                            };
                            let w = reactor_waker.lock().ok().and_then(|g| g.clone());
                            let now_mono_ms = self.clock.now_ms();
                            let mut idempotency = std::mem::take(&mut self.idempotency);
                            let mut executed = false;
                            let result = idempotency.run_call(&call, now_mono_ms, |c| {
                                executed = true;
                                self.invoke(host, c, w)
                            });
                            self.idempotency = idempotency;
                            match result {
                                Ok(res_map) => {
                                    let status_val = Value::Object(res_map.clone());
                                    if executed && published != status_val {
                                        Self::publish(host, &status_val)?;
                                        published = status_val;
                                    }
                                    host.reply_ok(id, res_map)?;
                                }
                                Err(error) => {
                                    host.reply_err(id, error)?;
                                }
                            }
                            Ok(StepAction::Continue)
                        }
                        HostEvent::Exit(exit) => Ok(StepAction::Exit(exit)),
                        HostEvent::Notify {
                            method,
                            params,
                            sync,
                            ..
                        } => {
                            if matches!(sync, SyncStep::ResyncRequired) {
                                published = self.status(host, None)?;
                                Self::publish(host, &published)?;
                                host.cursor_mut().clear_resync();
                            } else {
                                let cfg_payload = if method == "config.changed" {
                                    Some(&params)
                                } else if matches!(method.as_str(), "event.emit" | "events.emit")
                                    && params.get("topic").and_then(Value::as_str)
                                        == Some("config.changed")
                                {
                                    params.get("payload").and_then(Value::as_object)
                                } else {
                                    None
                                };
                                if let Some(payload) = cfg_payload {
                                    let touches_key = payload
                                        .get("changed_keys")
                                        .and_then(Value::as_array)
                                        .is_some_and(|keys| {
                                            keys.iter().any(|k| k.as_str() == Some(KEY))
                                        });
                                    if touches_key {
                                        published = self.status(host, None)?;
                                        Self::publish(host, &published)?;
                                    } else if let Some(rev) =
                                        payload.get("config_rev").and_then(Value::as_u64)
                                    {
                                        let _ = host.publish_config_applied("updater", rev);
                                    }
                                }
                            }
                            Ok(StepAction::Continue)
                        }
                        HostEvent::Response(_) | HostEvent::StreamOpen(_) => {
                            Ok(StepAction::Continue)
                        }
                    },
                },
            );

        let exit = match outcome {
            Ok(reactor_out) => {
                self.last_session_wakeups = reactor_out.wakeups;
                reactor_out.exit
            }
            Err(err) => {
                if let Some(ctl) = err.downcast_ref::<CtlError>() {
                    if ctl.is_peer_closed() {
                        SessionExit::Disconnected
                    } else {
                        return Err(err);
                    }
                } else {
                    return Err(err);
                }
            }
        };

        if matches!(exit, SessionExit::Shutdown) {
            if let Some(task) = self.active.take() {
                if let Ok(res) = task.join() {
                    self.last = match res {
                        Ok(report) => report,
                        Err(err) => json!({"success": false, "output": err.to_string()}),
                    };
                    self.last["finished_unix_ms"] = json!(now_saturating_ms());
                    self.persist_state();
                }
            }
        }
        Ok(exit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp_home(tag: &str) -> Result<PathBuf> {
        let seq = LOG_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/owoupd-{tag}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        Ok(dir)
    }

    #[test]
    fn launchd_runs_the_control_cli_at_minute_zero() -> Result<()> {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/install-updater.sh");
        let output = Command::new("bash").arg(script).arg("--dry-run").output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let jobs: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(jobs[0]["Label"], "dev.owo.updater");
        assert_eq!(jobs[0]["AbandonProcessGroup"], true);
        assert_eq!(jobs[1]["StartCalendarInterval"], json!({"Minute": 0}));
        let argv = jobs[1]["ProgramArguments"]
            .as_array()
            .ok_or("missing argv")?;
        assert!(argv[0]
            .as_str()
            .is_some_and(|p| p.ends_with("/releases/current/owo")
                || p.ends_with("/releases/current/bin/owo")));
        assert_eq!(argv[1..], [json!("updater"), json!("check")]);
        assert!(jobs[1].get("RunAtLoad").is_none());
        Ok(())
    }

    #[test]
    fn manifest_disallows_extra_arguments() -> Result<()> {
        let manifest = manifest()?;
        manifest.validate()?;
        for cmd in &manifest.commands {
            assert_eq!(cmd.input_schema["additionalProperties"], false);
        }
        Ok(())
    }

    #[test]
    fn watchdog_terminates_hung_worker_and_retains_last_five_logs() -> Result<()> {
        let home = temp_home("watchdog")?;
        let worker = home.join("hang.sh");
        fs::write(&worker, "#!/bin/sh\necho starting\nsleep 30\n")?;
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o700))?;

        let started = Instant::now();
        let report = run_worker(&worker, Some(&home), Duration::from_millis(500))?;
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "watchdog must reap SIGTERM-exiting worker promptly without 5s zombie stall"
        );
        assert_eq!(report["success"], false);
        assert_eq!(report["timed_out"], true);
        let log_path = PathBuf::from(report["log_path"].as_str().ok_or("missing log_path")?);
        assert!(log_path.is_file());
        assert!(fs::read_to_string(&log_path)?.contains("starting"));

        // Run 7 fast failing builds and verify strictly 5 most recent logs persist.
        let fail_worker = home.join("fail.sh");
        fs::write(&fail_worker, "#!/bin/sh\necho build-failed-line\nexit 1\n")?;
        fs::set_permissions(&fail_worker, fs::Permissions::from_mode(0o700))?;
        for _ in 0..7 {
            let r = run_worker(&fail_worker, Some(&home), Duration::from_secs(5))?;
            assert_eq!(r["success"], false);
        }
        let logs_dir = home.join("global/logs/updater");
        let count = fs::read_dir(&logs_dir)?
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("build-"))
            .count();
        assert_eq!(count, MAX_PERSISTED_BUILD_LOGS);
        fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[test]
    fn updater_persists_state_loads_env_and_reads_installed_commits() -> Result<()> {
        let home = temp_home("state-env")?;
        let global = home.join("global");
        fs::create_dir_all(&global)?;
        fs::set_permissions(&global, fs::Permissions::from_mode(0o700))?;

        // Write updater-env.json and verify worker receives env while OWO_UPDATE_MANAGED=1 is forced.
        write_atomic_0600(
            &global.join(UPDATER_ENV_FILENAME),
            br#"{"OWO_TEST_CUSTOM":"hello-env","OWO_UPDATE_MANAGED":"0"}"#,
        )?;
        let env_worker = home.join("env.sh");
        fs::write(
            &env_worker,
            "#!/bin/sh\necho \"M=$OWO_UPDATE_MANAGED C=$OWO_TEST_CUSTOM L=$OWO_UPDATER_LOG_FILE\"\n",
        )?;
        fs::set_permissions(&env_worker, fs::Permissions::from_mode(0o700))?;
        let out = run_worker(&env_worker, Some(&home), Duration::from_secs(5))?;
        assert_eq!(out["success"], true);
        let text = out["output"].as_str().ok_or("missing output")?;
        assert!(text.contains("M=1"), "expected M=1, got {text}");
        assert!(
            text.contains("C=hello-env"),
            "expected C=hello-env, got {text}"
        );
        assert!(text.contains("L="), "expected log file env, got {text}");

        // Persist durable updater-state.json and verify reload into a fresh Updater instance.
        let mut u1 = Updater::new(env_worker.clone());
        u1.with_home(home.clone());
        u1.last = json!({"success": true, "output": "core updated abcdef123456"});
        u1.persist_state();
        let mut u2 = Updater::new(env_worker);
        u2.with_home(home.clone());
        assert_eq!(u2.last["output"], "core updated abcdef123456");

        // Verify installed_commits reads both release.json and legacy .cutting-edge-* receipts,
        // and verify legacy OWO_UPDATER_EXEC refresh fallback resolves canonical libexec/owo-updater.
        let releases = global.join("releases");
        let rel = releases.join("20261217T160000Z-0001-aaaaaaaaaaaa");
        fs::create_dir_all(rel.join("libexec"))?;
        write_atomic_0600(&rel.join("libexec/owo-updater"), b"#!/bin/sh\n")?;
        let core_sha = "a".repeat(40);
        let macros_sha = "b".repeat(40);
        write_atomic_0600(
            &rel.join("release.json"),
            format!(r#"{{"schema_version":1,"commits":{{"core":"{core_sha}"}}}}"#).as_bytes(),
        )?;
        write_atomic_0600(&rel.join(".cutting-edge-macros"), macros_sha.as_bytes())?;
        symlink(rel.file_name().ok_or("rel name")?, releases.join("current"))?;

        let resolved_updater =
            Updater::resolve_refresh_target(&releases.join("current/owo-updater"))?;
        assert_eq!(
            resolved_updater,
            rel.join("libexec/owo-updater").canonicalize()?
        );

        let commits = read_installed_commits(Some(&home));
        assert_eq!(commits["core"], core_sha);
        assert_eq!(commits["macros"], macros_sha);
        assert!(commits.get("speak").is_none());

        fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[test]
    fn updater_idles_at_zero_hz_and_wakes_within_50ms_on_shutdown() -> Result<()> {
        use owo_ctl::{
            read_frame, write_frame, CallerOrigin, CtlClient, DaemonHost, Envelope, HelloParams,
            SyncCursor, VerifiedPeer, WakePipe, MAX_FRAME_BYTES, PROTOCOL_NAME,
            PROTOCOL_VERSION_STR,
        };
        use std::os::unix::net::UnixStream;

        let (client_sock, mut server_sock) = UnixStream::pair()?;
        let server = thread::spawn(move || -> std::result::Result<(), String> {
            let Envelope::Req { id: h_id, .. } =
                read_frame(&mut server_sock, MAX_FRAME_BYTES).map_err(|e| e.to_string())?
            else {
                return Err("expected hello".into());
            };
            let hello_res: Map<String, Value> = serde_json::from_value(json!({
                "protocol": PROTOCOL_NAME,
                "negotiated_protocol_version": PROTOCOL_VERSION_STR,
                "server_protocol_version": PROTOCOL_VERSION_STR,
                "server_min_protocol_version": PROTOCOL_VERSION_STR,
                "daemon_version": "2.0.0",
                "session_id": "ses_0123456789abcdef",
                "max_frame_bytes": MAX_FRAME_BYTES,
                "ping_interval_ms": 0,
                "idle_timeout_ms": 45000,
                "capabilities": [],
                "snapshot": { "config_rev": 1 },
                "features": [],
                "hub_epoch": 1
            }))
            .map_err(|e| e.to_string())?;
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: h_id,
                    result: hello_res,
                },
                MAX_FRAME_BYTES,
            )
            .map_err(|e| e.to_string())?;
            // Respond to initial `config.get` + `state.publish`.
            for _ in 0..2 {
                let Envelope::Req { id, method, .. } =
                    read_frame(&mut server_sock, MAX_FRAME_BYTES).map_err(|e| e.to_string())?
                else {
                    return Err("expected startup req".into());
                };
                let res = if method == "config.get" {
                    json!({"value": false, "config_rev": 1})
                } else {
                    json!({"published": true})
                };
                let res_map: Map<String, Value> =
                    serde_json::from_value(res).map_err(|e| e.to_string())?;
                write_frame(
                    &mut server_sock,
                    &Envelope::ResOk {
                        id,
                        result: res_map,
                    },
                    MAX_FRAME_BYTES,
                )
                .map_err(|e| e.to_string())?;
            }
            thread::sleep(Duration::from_millis(600));
            Ok(())
        });

        let peer = VerifiedPeer {
            euid: 501,
            egid: 20,
            pid: 100,
            pidversion: 1,
            audit_token: [501, 501, 20, 501, 20, 100, 1, 1],
            origin: CallerOrigin::LocalCli,
            code_signing: None,
        };
        let hello = HelloParams::product("updater", "2.0.0", &["commands"], &[]);
        let host = DaemonHost::from_client(
            CtlClient::from_stream(client_sock, peer),
            &hello,
            SyncCursor::new(),
        )?
        .with_unix_fd();
        let mut hub = Hub::from_host(host);
        let mut updater = Updater::new(PathBuf::from("/bin/true"));
        let wake_pipe = WakePipe::new()?;
        let waker = wake_pipe.waker();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_trigger = Arc::clone(&shutdown);
        let trigger_at = Arc::new(Mutex::new(None::<Instant>));
        let trigger_writer = Arc::clone(&trigger_at);

        let stopper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(450));
            if let Ok(mut slot) = trigger_writer.lock() {
                *slot = Some(Instant::now());
            }
            shutdown_trigger.store(true, Ordering::SeqCst);
            let _ = waker.wake();
        });

        let exit = updater.serve_session(&mut hub, &shutdown, Some(wake_pipe.read_fd()))?;
        let wake_latency = trigger_at
            .lock()
            .ok()
            .and_then(|g| *g)
            .map(|t| t.elapsed())
            .ok_or("missing trigger time")?;

        assert!(matches!(exit, SessionExit::Shutdown));
        assert_eq!(
            updater.last_session_wakeups(),
            1,
            "idle updater must record 0 timer wakeups and exactly 1 wakeup on shutdown"
        );
        assert!(
            wake_latency < Duration::from_millis(50),
            "updater shutdown wake latency {wake_latency:?} exceeded 50 ms"
        );

        stopper.join().map_err(|_| "stopper panicked")?;
        server.join().map_err(|_| "server panicked")??;
        Ok(())
    }
}
