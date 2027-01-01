#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Tiers 2 & 5 hermetic `owod` + `owo` CLI + `owo mcp` conformance suite for `owo-calcd`.
//!
//! Strictly hermetic: uses an isolated temporary `OWO_HOME` (`0700`) and never touches live
//! `~/.owo/global/run/owod.sock` or `~/.owo/products/calc/`.

use std::env;
use std::fs::{self, File, Permissions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use owo_calcd::core::limits::{MAX_STATE_PAYLOAD_BYTES, MAX_TAB_BYTES, MAX_TAB_LINES};
use owo_calcd::sanitize::{CONTENT_TRUST_UNTRUSTED_DATA, contains_forbidden_control_or_bidi};
use owo_calcd::service::{
    CALC_SERVICE_ID, CALC_STATUS_STATE_KEY, CALC_TOOL_NAMES, CalcDaemon, CalcService,
};
use owo_calcd::store::{HardenedWorkbookStore, ManagedSlug, WorkbookId, managed_mirror_path};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);
const CLI_CMD_TIMEOUT: Duration = Duration::from_secs(12);
const MCP_RPC_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone)]
struct OwoBinaries {
    owod: PathBuf,
    owo: PathBuf,
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111) != 0
}

fn find_in_path(binary_name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(binary_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn candidate_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    if let Ok(exe) = env::current_exe() {
        for ancestor in exe.ancestors().skip(2).take(4) {
            dirs.push(ancestor.to_path_buf());
        }
    }
    if let Some(target_dir) = env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()) {
        let base = PathBuf::from(target_dir);
        for profile in ["debug", "release"] {
            dirs.push(base.join(profile));
        }
    }
    for profile in ["debug", "release"] {
        for ancestor in manifest_dir.ancestors().skip(1).take(4) {
            dirs.push(ancestor.join("target").join(profile));
        }
    }
    if let Some(owo_home) = env::var_os("OWO_HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(owo_home).join("global/releases/current/bin"));
    }
    dirs
}

fn find_companion_binary(anchor: &Path, companion_name: &str) -> Option<PathBuf> {
    if let Some(sibling) = anchor
        .parent()
        .map(|p| p.join(companion_name))
        .filter(|p| is_executable_file(p))
    {
        return Some(sibling);
    }
    for dir in candidate_bin_dirs() {
        let candidate = dir.join(companion_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    find_in_path(companion_name)
}

fn parse_explicit_bin_env(var_name: &str) -> TestResult<Option<PathBuf>> {
    let Some(raw) = env::var_os(var_name).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let path = PathBuf::from(raw);
    if !is_executable_file(&path) {
        return Err(format!(
            "{var_name} is set to '{}' which is not an executable file",
            path.display()
        )
        .into());
    }
    Ok(Some(path))
}

fn resolve_owod_and_owo_bins() -> TestResult<Option<OwoBinaries>> {
    let env_owod = parse_explicit_bin_env("OWOD_BIN")?;
    let env_owo = parse_explicit_bin_env("OWO_BIN")?;

    match (env_owod, env_owo) {
        (Some(owod), Some(owo)) => Ok(Some(OwoBinaries { owod, owo })),
        (Some(owod), None) => Ok(find_companion_binary(&owod, "owo").map(|owo| OwoBinaries {
            owod,
            owo,
        })),
        (None, Some(owo)) => Ok(find_companion_binary(&owo, "owod").map(|owod| OwoBinaries {
            owod,
            owo,
        })),
        (None, None) => {
            for dir in candidate_bin_dirs() {
                let owod = dir.join("owod");
                let owo = dir.join("owo");
                if is_executable_file(&owod) && is_executable_file(&owo) {
                    return Ok(Some(OwoBinaries { owod, owo }));
                }
            }
            let Some(owod) = find_in_path("owod") else {
                return Ok(None);
            };
            let Some(owo) = find_in_path("owo") else {
                return Ok(None);
            };
            Ok(Some(OwoBinaries { owod, owo }))
        }
    }
}

fn require_conformance_env_enabled() -> bool {
    env::var("OWO_REQUIRE_OWOD_CONFORMANCE")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn require_owod_and_owo_bins() -> TestResult<Option<OwoBinaries>> {
    if let Some(bins) = resolve_owod_and_owo_bins()? {
        return Ok(Some(bins));
    }
    let msg = "owod/owo binaries not found (build with `cargo build --locked --bin owod --bin owo`)";
    if require_conformance_env_enabled() {
        return Err(msg.into());
    }
    eprintln!("SKIP owod_conformance: {msg}");
    Ok(None)
}

/// Isolated temporary `OWO_HOME` (`0700`) keeping `owod.sock` under macOS 104 B `SUN_LEN`.
struct TempOwoHome {
    root: PathBuf,
    data_dir: PathBuf,
    sock: PathBuf,
    logs_dir: PathBuf,
    calc_dir: PathBuf,
}

impl TempOwoHome {
    fn new(label: &str) -> TestResult<Self> {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/owoc-{label}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for rel in [
            "",
            "global",
            "global/run",
            "global/db",
            "global/components",
            "logs",
            "products",
            "products/calc",
        ] {
            let dir = if rel.is_empty() {
                root.clone()
            } else {
                root.join(rel)
            };
            fs::create_dir_all(&dir)?;
            fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
        }
        let data_dir = root.join("global");
        let sock = root.join("global/run/owod.sock");
        let logs_dir = root.join("logs");
        let calc_dir = root.join("products/calc");
        Ok(Self {
            root,
            data_dir,
            sock,
            logs_dir,
            calc_dir,
        })
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    fn sock(&self) -> &Path {
        &self.sock
    }

    fn calc_dir(&self) -> &Path {
        &self.calc_dir
    }

    fn calc_db(&self) -> PathBuf {
        self.calc_dir.join("calc.db")
    }

    fn owo_log_db(&self) -> PathBuf {
        self.data_dir.join("owo-log.db")
    }

    fn create_log_file(&self, name: &str) -> TestResult<(PathBuf, File)> {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = self.logs_dir.join(format!("{name}-{seq}.log"));
        let file = File::create(&path)?;
        Ok((path, file))
    }
}

impl Drop for TempOwoHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct ChildGuard {
    name: &'static str,
    child: Option<Child>,
    reaped: bool,
    stderr_log: Option<PathBuf>,
}

impl ChildGuard {
    fn new(name: &'static str, child: Child, stderr_log: Option<PathBuf>) -> Self {
        Self {
            name,
            child: Some(child),
            reaped: false,
            stderr_log,
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        match self.child.as_mut() {
            Some(c) => {
                let st = c.try_wait()?;
                if st.is_some() {
                    self.reaped = true;
                }
                Ok(st)
            }
            None => Ok(None),
        }
    }

    fn read_stderr_lossy(&self) -> String {
        let Some(ref path) = self.stderr_log else {
            return String::new();
        };
        fs::read(path)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    }

    fn stop_gracefully(mut self) -> TestResult<ExitStatus> {
        let mut child = self
            .child
            .take()
            .ok_or_else(|| format!("{} already stopped", self.name))?;
        if self.reaped {
            return Err(format!("{} already exited and reaped", self.name).into());
        }
        if let Some(status) = child.try_wait()? {
            self.reaped = true;
            return Ok(status);
        }
        let pid = i32::try_from(child.id())?;
        if pid > 0 {
            // SAFETY: Sending SIGTERM to our own live, unreaped child process PID.
            let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        for _ in 0..80 {
            if let Some(st) = child.try_wait()? {
                self.reaped = true;
                return Ok(st);
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let st = child.wait()?;
        self.reaped = true;
        Ok(st)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        if let Some(mut child) = self.child.take() {
            if matches!(child.try_wait(), Ok(Some(_))) {
                self.reaped = true;
                return;
            }
            if let Ok(pid) = i32::try_from(child.id()) {
                if pid > 0 {
                    // SAFETY: Sending SIGTERM to our own live, unreaped child during teardown.
                    unsafe {
                        let _ = libc::kill(pid, libc::SIGTERM);
                    }
                }
            }
            for _ in 0..20 {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    self.reaped = true;
                    return;
                }
                thread::sleep(Duration::from_millis(25));
            }
            let _ = child.kill();
            let _ = child.wait();
            self.reaped = true;
        }
    }
}

struct CmdResult {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run_command_with_timeout(
    mut cmd: Command,
    owo_home: &TempOwoHome,
    label: &str,
    limit: Duration,
) -> TestResult<CmdResult> {
    let (out_path, out_file) = owo_home.create_log_file(&format!("{label}-out"))?;
    let (err_path, err_file) = owo_home.create_log_file(&format!("{label}-err"))?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));

    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "command '{label}' timed out after {}s",
                limit.as_secs()
            )
            .into());
        }
        thread::sleep(Duration::from_millis(10));
    };

    Ok(CmdResult {
        status,
        stdout: fs::read(&out_path)?,
        stderr: fs::read(&err_path)?,
    })
}

fn spawn_real_owod(bins: &OwoBinaries, owo_home: &TempOwoHome) -> TestResult<ChildGuard> {
    let (stderr_path, stderr_file) = owo_home.create_log_file("owod-stderr")?;
    let child = Command::new(&bins.owod)
        .args(["serve", "--data-dir"])
        .arg(owo_home.data_dir())
        .arg("--socket")
        .arg(owo_home.sock())
        .env("OWO_HOME", owo_home.root())
        .env("OWO_LAUNCHCTL", "forbid")
        .env("OWO_APP_BUNDLE_DIRS", "")
        .env_remove("OWO_CTL_SOCK")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()?;
    let mut guard = ChildGuard::new("owod", child, Some(stderr_path));

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(status) = guard.try_wait()? {
            let stderr = guard.read_stderr_lossy();
            return Err(format!("owod exited prematurely ({status}): {stderr}").into());
        }
        if UnixStream::connect(owo_home.sock()).is_ok() {
            return Ok(guard);
        }
        thread::sleep(Duration::from_millis(25));
    }

    let stderr = guard.read_stderr_lossy();
    let _ = guard.stop_gracefully();
    Err(format!(
        "timed out waiting for owod socket at {}: {stderr}",
        owo_home.sock().display()
    )
    .into())
}

fn run_owo_cli(
    bins: &OwoBinaries,
    owo_home: &TempOwoHome,
    args: &[&str],
) -> TestResult<CmdResult> {
    let mut cmd = Command::new(&bins.owo);
    cmd.args(args)
        .env("OWO_HOME", owo_home.root())
        .env("OWO_CTL_SOCK", owo_home.sock())
        .env("OWO_LAUNCHCTL", "forbid")
        .env("OWO_APP_BUNDLE_DIRS", "");
    run_command_with_timeout(cmd, owo_home, "owo-cli", CLI_CMD_TIMEOUT)
}

fn run_owo_cli_json(
    bins: &OwoBinaries,
    owo_home: &TempOwoHome,
    args: &[&str],
) -> TestResult<Value> {
    let out = run_owo_cli(bins, owo_home, args)?;
    if !out.status.success() {
        return Err(format!(
            "owo {:?} failed ({}): stdout={} stderr={}",
            args,
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    let val: Value = serde_json::from_slice(&out.stdout).map_err(|err| {
        format!(
            "owo {:?} returned non-JSON stdout ({err}): {}",
            args,
            String::from_utf8_lossy(&out.stdout)
        )
    })?;
    Ok(val)
}

fn wait_for_calc_service_online(bins: &OwoBinaries, owo_home: &TempOwoHome) -> TestResult<Value> {
    let enable = run_owo_cli(
        bins,
        owo_home,
        &["config", "set", "plugins.enabled=[\"calc\"]"],
    )?;
    if !enable.status.success() {
        return Err(format!(
            "owo config set plugins.enabled failed: stdout={} stderr={}",
            String::from_utf8_lossy(&enable.stdout),
            String::from_utf8_lossy(&enable.stderr)
        )
        .into());
    }

    let deadline = Instant::now() + Duration::from_secs(6);
    let mut last_err = String::new();
    while Instant::now() < deadline {
        match run_owo_cli_json(bins, owo_home, &["--discover", CALC_SERVICE_ID]) {
            Ok(val) => {
                let has_calc = val["services"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|s| s["service_id"] == json!(CALC_SERVICE_ID)));
                if has_calc {
                    return Ok(val);
                }
                last_err = format!("discover returned without calc: {val}");
            }
            Err(err) => {
                last_err = err.to_string();
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(format!("timed out waiting for calc service online: {last_err}").into())
}

struct McpStdioSession {
    stdin: Option<ChildStdin>,
    stdout_rx: mpsc::Receiver<io::Result<String>>,
    child: ChildGuard,
    next_id: u64,
}

impl McpStdioSession {
    fn spawn(bins: &OwoBinaries, owo_home: &TempOwoHome) -> TestResult<Self> {
        let (stderr_path, stderr_file) = owo_home.create_log_file("owo-mcp-stderr")?;
        let mut child = Command::new(&bins.owo)
            .arg("mcp")
            .env("OWO_HOME", owo_home.root())
            .env("OWO_CTL_SOCK", owo_home.sock())
            .env("OWO_LAUNCHCTL", "forbid")
            .env("OWO_APP_BUNDLE_DIRS", "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr_file))
            .spawn()?;
        let stdin = child.stdin.take().ok_or("owo mcp missing stdin pipe")?;
        let stdout = child.stdout.take().ok_or("owo mcp missing stdout pipe")?;
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if tx.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err));
                        break;
                    }
                }
            }
        });
        Ok(Self {
            stdin: Some(stdin),
            stdout_rx: rx,
            child: ChildGuard::new("owo-mcp", child, Some(stderr_path)),
            next_id: 1,
        })
    }

    fn request(&mut self, method: &str, params: Value) -> TestResult<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        {
            let stdin = self.stdin.as_mut().ok_or("owo mcp stdin closed")?;
            writeln!(stdin, "{line}")?;
            stdin.flush()?;
        }

        let deadline = Instant::now() + MCP_RPC_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "timed out waiting for owo mcp '{method}' (id={id}): {}",
                    self.child.read_stderr_lossy()
                )
                .into());
            }
            match self.stdout_rx.recv_timeout(remaining) {
                Ok(Ok(resp_line)) => {
                    let trimmed = resp_line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let parsed: Value = serde_json::from_str(trimmed)?;
                    if parsed.get("id") == Some(&json!(id)) {
                        return Ok(parsed);
                    }
                }
                Ok(Err(err)) => return Err(err.into()),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "timed out waiting for owo mcp '{method}' (id={id}): {}",
                        self.child.read_stderr_lossy()
                    )
                    .into());
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!(
                        "owo mcp EOF waiting for '{method}' (id={id}): {}",
                        self.child.read_stderr_lossy()
                    )
                    .into());
                }
            }
        }
    }

    fn notify(&mut self, method: &str, params: Value) -> TestResult {
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))?;
        let stdin = self.stdin.as_mut().ok_or("owo mcp stdin closed")?;
        writeln!(stdin, "{line}")?;
        stdin.flush()?;
        Ok(())
    }

    fn initialize(&mut self) -> TestResult<Value> {
        let resp = self.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "calc-conformance-test", "version": "2.0.0" }
            }),
        )?;
        assert!(resp.get("error").is_none(), "MCP initialize failed: {resp}");
        self.notify("notifications/initialized", json!({}))?;
        Ok(resp)
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> TestResult<Value> {
        self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        )
    }

    fn call_tool_with_idempotency(
        &mut self,
        name: &str,
        arguments: Value,
        idempotency_key: &str,
    ) -> TestResult<Value> {
        self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
                "_meta": { "idempotency_key": idempotency_key },
            }),
        )
    }

    fn close(mut self) -> TestResult {
        drop(self.stdin.take());
        let _ = self.child.stop_gracefully();
        Ok(())
    }
}

fn extract_mcp_payload(resp: &Value) -> TestResult<Value> {
    if let Some(err) = resp.get("error") {
        return Err(format!("MCP JSON-RPC error: {err}").into());
    }
    let result = resp
        .get("result")
        .ok_or_else(|| format!("MCP response missing result: {resp}"))?;
    if result.get("isError") == Some(&Value::Bool(true)) {
        return Err(format!("MCP tool returned isError=true: {result}").into());
    }
    if let Some(structured) = result.get("structuredContent") {
        return Ok(structured.clone());
    }
    let text = result["content"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("MCP tool result missing text content: {result}"))?;
    Ok(serde_json::from_str(text)?)
}

fn assert_json_strings_sanitized(value: &Value, key: Option<&str>) {
    match value {
        Value::String(s) => {
            let allow_nl = key == Some("source_text");
            assert!(
                !contains_forbidden_control_or_bidi(s, allow_nl),
                "decoded JSON string leaf (key={key:?}) contains forbidden char: {s:?}"
            );
            assert!(
                !s.contains("[31m"),
                "decoded JSON string leaf (key={key:?}) contains ANSI residue: {s:?}"
            );
        }
        Value::Array(items) => {
            for item in items {
                assert_json_strings_sanitized(item, key);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                assert!(!contains_forbidden_control_or_bidi(k, false));
                assert_json_strings_sanitized(v, Some(k.as_str()));
            }
        }
        _ => {}
    }
}

fn snapshot_calc_db(conn: &Connection) -> TestResult<(i64, i64, i64)> {
    let data_version: i64 = conn.pragma_query_value(None, "data_version", |r| r.get(0))?;
    let rev_rows: i64 = conn.query_row("SELECT COUNT(*) FROM tab_revisions", [], |r| r.get(0))?;
    let wb_rev: i64 = conn.query_row(
        "SELECT workbook_rev FROM workbooks WHERE wb_id = 'scratch'",
        [],
        |r| r.get(0),
    )?;
    Ok((data_version, rev_rows, wb_rev))
}

#[test]
fn tier2_and_tier5_calc_owod_cli_mcp_redaction_and_skip_journal_conformance() -> TestResult {
    let Some(bins) = require_owod_and_owo_bins()? else {
        return Ok(());
    };
    let owo_home = TempOwoHome::new("parity")?;
    let owod = spawn_real_owod(&bins, &owo_home)?;

    let store = HardenedWorkbookStore::open(owo_home.calc_dir())?;
    let service = CalcService::new(store);
    let shutdown = Arc::new(AtomicBool::new(false));
    let daemon_shutdown = Arc::clone(&shutdown);
    let daemon_sock = owo_home.sock().to_path_buf();
    let daemon_thread = thread::spawn(move || {
        CalcDaemon::run_reconnecting_with_wake(&daemon_sock, service, &daemon_shutdown, None)
    });

    // 1. Discover calc and verify all 5 seed verbs are advertised.
    let discover = wait_for_calc_service_online(&bins, &owo_home)?;
    let calc_rec = discover["services"]
        .as_array()
        .and_then(|arr| arr.iter().find(|s| s["service_id"] == json!(CALC_SERVICE_ID)))
        .ok_or("calc service missing in discover")?;
    let actions = calc_rec["actions"]
        .as_array()
        .ok_or_else(|| format!("missing actions in discover record: {calc_rec}"))?;
    let action_names: Vec<&str> = actions
        .iter()
        .filter_map(|a| a["action"].as_str().or_else(|| a["name"].as_str()))
        .collect();
    for expected in CALC_TOOL_NAMES {
        let short = expected.strip_prefix("calc.").unwrap_or(expected);
        assert!(
            action_names.contains(expected) || action_names.contains(&short),
            "missing advertised action '{expected}' in {action_names:?}"
        );
    }

    // 2. Open workbook via CLI with dirty ANSI/bidi/tag title + valid math UTF-8.
    let open_args = json!({
        "id": "scratch",
        "title": "Budget π € ÷ \u{202E}\u{E0041}\x1b[31mEvil"
    })
    .to_string();
    let opened = run_owo_cli_json(&bins, &owo_home, &["calc", "workbook_open", "--json", &open_args])?;
    assert_eq!(opened["wb_id"], json!("scratch"));
    assert_eq!(opened["created"], json!(true));
    assert_eq!(opened["tab_rev"], json!(0));
    assert_json_strings_sanitized(&opened, None);
    let opened_title = opened["title"].as_str().ok_or("missing title")?;
    assert!(opened_title.contains('π') && opened_title.contains('€') && opened_title.contains('÷'));

    // 3. Commit tab_edit via CLI with sentinel secret_salary_998877, dirty ANSI/bidi/tag, & valid UTF-8.
    let sentinel = "secret_salary_998877";
    let edit_text = format!(
        "// € \u{202E}\u{E0041}\x1b[31mred\x1b[0m\n{sentinel} = 0.1 + 0.2\nprev * 100\nπ ÷ 2\n"
    );
    let edit_args = json!({
        "wb_id": "scratch",
        "tab_id": "main",
        "text": edit_text,
        "expected_tab_rev": 0
    })
    .to_string();
    let edited = run_owo_cli_json(
        &bins,
        &owo_home,
        &[
            "calc",
            "tab_edit",
            "--idempotency-key",
            "ik-calc-conf-1",
            "--json",
            &edit_args,
        ],
    )?;
    assert_eq!(edited["tab_rev"], json!(1));
    assert_json_strings_sanitized(&edited, None);

    // 4. Duplicate retry with same idempotency_key replays tab_rev == 1 (zero duplicate mutation).
    let replayed = run_owo_cli_json(
        &bins,
        &owo_home,
        &[
            "calc",
            "tab_edit",
            "--idempotency-key",
            "ik-calc-conf-1",
            "--json",
            &edit_args,
        ],
    )?;
    assert_eq!(replayed["tab_rev"], json!(1));

    // 5. Stale CAS expected_tab_rev == 0 fails closed with Conflict (effect == 0).
    let stale_args = json!({
        "wb_id": "scratch",
        "tab_id": "main",
        "text": "x = 999\n",
        "expected_tab_rev": 0
    })
    .to_string();
    let stale_out = run_owo_cli(
        &bins,
        &owo_home,
        &[
            "calc",
            "tab_edit",
            "--idempotency-key",
            "ik-calc-stale",
            "--json",
            &stale_args,
        ],
    )?;
    assert!(!stale_out.status.success(), "stale CAS edit must fail closed");
    let stale_err_text = format!(
        "{}{}",
        String::from_utf8_lossy(&stale_out.stdout),
        String::from_utf8_lossy(&stale_out.stderr)
    );
    assert!(
        stale_err_text.contains("CONFLICT") || stale_err_text.contains("CAS conflict"),
        "expected typed CONFLICT error on stale CAS, got: {stale_err_text}"
    );

    // 6. Oversized 65_537-byte & 513-line edits fail closed with typed errors (effect == 0).
    let oversized_text = format!("// {}", "a".repeat(MAX_TAB_BYTES - 2));
    assert_eq!(oversized_text.len(), MAX_TAB_BYTES + 1);
    let oversized_args = json!({
        "wb_id": "scratch",
        "tab_id": "main",
        "text": oversized_text,
        "expected_tab_rev": 1
    })
    .to_string();
    let over_out = run_owo_cli(
        &bins,
        &owo_home,
        &["calc", "tab_edit", "--json", &oversized_args],
    )?;
    assert!(!over_out.status.success(), "65537-byte edit must fail closed");
    let over_err_text = format!(
        "{}{}",
        String::from_utf8_lossy(&over_out.stdout),
        String::from_utf8_lossy(&over_out.stderr)
    );
    assert!(
        over_err_text.contains("MAX_TAB_BYTES") || over_err_text.contains("PayloadTooLarge"),
        "expected PayloadTooLarge error on 65537-byte edit, got: {over_err_text}"
    );

    let over_lines_args = json!({
        "wb_id": "scratch",
        "tab_id": "main",
        "text": vec!["1"; MAX_TAB_LINES + 1].join("\n"),
        "expected_tab_rev": 1
    })
    .to_string();
    let over_lines_out = run_owo_cli(
        &bins,
        &owo_home,
        &["calc", "tab_edit", "--json", &over_lines_args],
    )?;
    assert!(!over_lines_out.status.success(), "513-line edit must fail closed");
    let over_lines_err = format!(
        "{}{}",
        String::from_utf8_lossy(&over_lines_out.stdout),
        String::from_utf8_lossy(&over_lines_out.stderr)
    );
    assert!(
        over_lines_err.contains("MAX_TAB_LINES") || over_lines_err.contains("LineLimitExceeded"),
        "expected LineLimitExceeded error on 513-line edit, got: {over_lines_err}"
    );

    // 7. Verify StateTable calc.status is <= 4 KiB and every decoded string leaf is sanitized.
    let state_resp =
        run_owo_cli_json(&bins, &owo_home, &["--state", CALC_SERVICE_ID, CALC_STATUS_STATE_KEY])?;
    let state_entry = state_resp["entries"]
        .as_array()
        .and_then(|arr| arr.first())
        .ok_or_else(|| format!("calc.status missing from StateTable: {state_resp}"))?;
    let state_payload = &state_entry["payload"];
    assert_eq!(state_payload["tab_rev"], json!(1));
    let state_bytes = serde_json::to_vec(state_payload)?;
    assert!(state_bytes.len() <= MAX_STATE_PAYLOAD_BYTES);
    assert_json_strings_sanitized(state_payload, None);

    // 8. Exercise ALL 5 calc.* verbs over MCP (including workbook_open & tab_edit with _meta.idempotency_key).
    let cli_get = run_owo_cli_json(
        &bins,
        &owo_home,
        &["calc", "tab_get", "--json", r#"{"wb_id":"scratch","tab_id":"main"}"#],
    )?;
    assert_eq!(cli_get["content_trust"], json!(CONTENT_TRUST_UNTRUSTED_DATA));
    assert_eq!(cli_get["tab_rev"], json!(1));
    assert_json_strings_sanitized(&cli_get, None);
    let cli_src = cli_get["source_text"].as_str().ok_or("missing source_text")?;
    assert!(cli_src.contains('π') && cli_src.contains('€') && cli_src.contains('÷'));

    let mut mcp = McpStdioSession::spawn(&bins, &owo_home)?;
    let _ = mcp.initialize()?;

    // 8a. owo_calc_workbook_open via MCP (idempotent reopen of existing scratch workbook).
    let mcp_open = extract_mcp_payload(&mcp.call_tool("owo_calc_workbook_open", json!({"id": "scratch"}))?)?;
    assert_eq!(mcp_open["wb_id"], json!("scratch"));
    assert_eq!(mcp_open["created"], json!(false));

    // 8b. owo_calc_tab_get via MCP matches CLI byte-for-byte on sanitized fields + untrusted_data.
    let mcp_get = extract_mcp_payload(
        &mcp.call_tool("owo_calc_tab_get", json!({"wb_id": "scratch", "tab_id": "main"}))?,
    )?;
    assert_eq!(mcp_get["content_trust"], json!(CONTENT_TRUST_UNTRUSTED_DATA));
    assert_eq!(mcp_get["tab_rev"], cli_get["tab_rev"]);
    assert_eq!(mcp_get["source_text"], cli_get["source_text"]);
    assert_json_strings_sanitized(&mcp_get, None);

    // 8c. owo_calc_tab_edit via MCP with params._meta.idempotency_key (commit, replay, mismatch, stale CAS).
    let mcp_edit_text = format!("{sentinel} = 10\nprev * 3\n");
    let mcp_edit_args = json!({
        "wb_id": "scratch",
        "tab_id": "main",
        "text": mcp_edit_text,
        "expected_tab_rev": 1
    });
    let mcp_edit = extract_mcp_payload(&mcp.call_tool_with_idempotency(
        "owo_calc_tab_edit",
        mcp_edit_args.clone(),
        "ik-mcp-edit-2",
    )?)?;
    assert_eq!(mcp_edit["tab_rev"], json!(2));
    assert_eq!(mcp_edit["kpi"], json!("30"));

    // Replay identical MCP call with same _meta.idempotency_key -> cached tab_rev == 2 (effect == 0).
    let mcp_edit_replay = extract_mcp_payload(&mcp.call_tool_with_idempotency(
        "owo_calc_tab_edit",
        mcp_edit_args,
        "ik-mcp-edit-2",
    )?)?;
    assert_eq!(mcp_edit_replay["tab_rev"], json!(2));
    assert_eq!(mcp_edit_replay["kpi"], json!("30"));

    // Reusing _meta.idempotency_key with different arguments fails closed with CONFLICT.
    let mcp_mismatch = mcp.call_tool_with_idempotency(
        "owo_calc_tab_edit",
        json!({"wb_id": "scratch", "tab_id": "main", "text": "x = 1", "expected_tab_rev": 1}),
        "ik-mcp-edit-2",
    )?;
    assert_eq!(mcp_mismatch["result"]["isError"], json!(true));
    assert_eq!(
        mcp_mismatch["result"]["structuredContent"]["error_code"],
        json!("CONFLICT")
    );

    // 8d. owo_calc_status via MCP.
    let mcp_status = extract_mcp_payload(&mcp.call_tool("owo_calc_status", json!({"wb_id": "scratch"}))?)?;
    assert_eq!(mcp_status["tab_rev"], json!(2));
    assert_eq!(mcp_status["active_kpi"], json!("30"));

    // 9. Counterexample 4: repeated ephemeral calc.eval calls over CLI & MCP produce 0 calc.db writes,
    //    0 tab_rev increments, and 0 owo-log.db RPC journal rows.
    let calc_db_ro = Connection::open_with_flags(
        owo_home.calc_db(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let db_snap_before_eval = snapshot_calc_db(&calc_db_ro)?;

    let eval_args = json!({
        "text": format!("{sentinel} = 50\n"),
        "expr": format!("{sentinel} * 3")
    })
    .to_string();
    for _ in 0..3 {
        let cli_eval = run_owo_cli_json(&bins, &owo_home, &["calc", "eval", "--json", &eval_args])?;
        assert_eq!(cli_eval["ephemeral"], json!(true));
        assert_eq!(cli_eval["kpi"], json!("150"));
        let mcp_eval = extract_mcp_payload(&mcp.call_tool(
            "owo_calc_eval",
            json!({"text": format!("{sentinel} = 50\n"), "expr": format!("{sentinel} * 3")}),
        )?)?;
        assert_eq!(mcp_eval["ephemeral"], json!(true));
        assert_eq!(mcp_eval["kpi"], json!("150"));
    }

    let db_snap_after_eval = snapshot_calc_db(&calc_db_ro)?;
    assert_eq!(
        db_snap_after_eval, db_snap_before_eval,
        "calc.eval must produce 0 SQLite writes on calc.db"
    );
    drop(calc_db_ro);

    let post_eval_status =
        run_owo_cli_json(&bins, &owo_home, &["calc", "status", "--json", r#"{"wb_id":"scratch"}"#])?;
    assert_eq!(post_eval_status["tab_rev"], json!(2));

    mcp.close()?;

    // 10. Verify write-through 0600 .mmd mirror on disk matches final committed edit.
    let mirror = managed_mirror_path(
        &owo_home.calc_dir().join("workbooks"),
        &WorkbookId::parse("scratch")?,
        &ManagedSlug::parse("main")?,
    );
    assert!(mirror.is_file(), "expected write-through mirror at {}", mirror.display());
    assert_eq!(fs::metadata(&mirror)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(&mirror)?, mcp_edit_text);

    // 11. Shutdown daemon and owod cleanly so owo-log.db flushes all batched rows.
    shutdown.store(true, Ordering::SeqCst);
    let _ = owod.stop_gracefully()?;
    let daemon_res = daemon_thread
        .join()
        .map_err(|_| "owo-calcd thread panicked")?;
    daemon_res?;

    // 12. Parse owo-log.db structurally: redact_args recorded `text_bytes` (no raw `text`),
    //     sentinel is absent from every row, and calc.eval has 0 RPC journal rows.
    let log_db = Connection::open_with_flags(
        owo_home.owo_log_db(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let mut stmt = log_db.prepare("SELECT kind, message, payload_json FROM logs")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;

    let mut saw_redacted_tab_edit = false;
    let mut eval_rpc_rows = 0usize;
    for row in rows {
        let (kind, message, payload_raw) = row?;
        assert!(
            !message.contains(sentinel) && !payload_raw.contains(sentinel),
            "raw sentinel expression leaked into owo-log.db: kind={kind} msg={message} payload={payload_raw}"
        );
        if kind == "rpc" {
            let parsed: Value = serde_json::from_str(&payload_raw)?;
            let params_obj = parsed
                .get("params")
                .or_else(|| parsed.get("params_redacted"))
                .unwrap_or(&parsed);
            let svc = params_obj.get("service_id").and_then(Value::as_str);
            let act = params_obj.get("action").and_then(Value::as_str);
            if svc == Some(CALC_SERVICE_ID) {
                if matches!(act, Some("tab_edit" | "calc.tab_edit")) {
                    if let Some(args) = params_obj.get("arguments").and_then(Value::as_object) {
                        assert!(
                            !args.contains_key("text"),
                            "unredacted 'text' present in owo-log.db rpc row: {parsed}"
                        );
                        if args.get("text_bytes").and_then(Value::as_u64).is_some() {
                            saw_redacted_tab_edit = true;
                        }
                    }
                }
                if matches!(act, Some("eval" | "calc.eval")) {
                    eval_rpc_rows += 1;
                }
            }
        }
    }
    assert!(
        saw_redacted_tab_edit,
        "expected redacted tab_edit RPC journal row with arguments.text_bytes in owo-log.db"
    );
    assert_eq!(
        eval_rpc_rows, 0,
        "calc.eval must produce 0 RPC journal rows in owo-log.db (journal_policy: skip)"
    );
    Ok(())
}
