//! Non-blocking Control owner for bounded helper turns. Only the agent kind crosses
//! Control. The host resolves the binary and constructs argv without a shell.
use crate::PtydError;
use owo_ctl::helper::{
    build_helper_agent_argv, find_executable_in_path, format_helper_agent_prompt,
    HelperAgentKind as Kind, HelperAgentRequest, HelperTransport,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    collections::VecDeque,
    ffi::{OsStr, OsString},
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::PathBuf,
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

const PI_RPC_MAX_FRAME_BYTES: usize = 1024 * 1024;
const PI_RPC_MAX_REPLY_BYTES: usize = PI_RPC_MAX_FRAME_BYTES;
const PI_RPC_STDERR_TAIL_BYTES: usize = 8 * 1024;
const PI_RPC_GRACE_TIMEOUT: Duration = Duration::from_millis(500);
const PI_RPC_SETTLED_EXIT_GRACE: Duration = Duration::from_millis(50);

type BackendDriver = HelperTransport;

#[derive(Debug, Clone, PartialEq, Serialize)]
struct HelperUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_pct: Option<f64>,
}

impl HelperUsage {
    fn is_empty(&self) -> bool {
        self.tokens.is_none() && self.cost.is_none() && self.context_pct.is_none()
    }
}

#[derive(Debug, Clone, PartialEq)]
struct TurnReply {
    reply: String,
    usage: Option<HelperUsage>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Start { turn: Turn },
    Result { id: u64 },
    Cancel { id: u64 },
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Turn {
    agent: String,
    prompt: String,
    cwd: PathBuf,
    #[serde(default)]
    workspace_summary: String,
    timeout_ms: Option<u64>,
}
struct Job {
    id: u64,
    agent: Kind,
    cancel: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<Result<TurnReply, String>>>,
    outcome: Option<Result<TurnReply, String>>,
}
impl Job {
    fn collect(&mut self) {
        if self.worker.as_ref().is_some_and(|h| h.is_finished()) {
            if let Some(h) = self.worker.take() {
                self.outcome = Some(
                    h.join()
                        .unwrap_or_else(|_| Err("Helper worker stopped unexpectedly".into())),
                );
            }
        }
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if self.worker.take().is_some_and(|h| h.join().is_err()) {
            eprintln!("Helper worker stopped unexpectedly");
        }
    }
}

#[derive(Default)]
pub(crate) struct Helpers {
    pub(crate) search: Option<OsString>,
    jobs: VecDeque<Job>,
    next: u64,
}
impl Helpers {
    pub(crate) fn dispatch(&mut self, input: Value) -> Result<Map<String, Value>, PtydError> {
        let op: Operation =
            serde_json::from_value(input).map_err(|e| PtydError::InvalidParams(e.to_string()))?;
        let (id, cancel) = match op {
            Operation::Start { turn } => (self.start(turn)?, false),
            Operation::Result { id } => (id, false),
            Operation::Cancel { id } => (id, true),
        };
        let job = self
            .jobs
            .iter_mut()
            .find(|j| j.id == id)
            .ok_or_else(|| PtydError::NotFound("Unknown helper turn".into()))?;
        job.collect();
        if cancel {
            job.cancel.store(true, Ordering::Release);
        }
        let mut response = Map::from_iter([
            ("id".into(), json!(job.id)),
            ("agent".into(), json!(job.agent.program())),
            ("done".into(), json!(job.outcome.is_some())),
        ]);
        match &job.outcome {
            Some(Ok(turn_reply)) => {
                response.insert("reply".into(), json!(turn_reply.reply));
                if let Some(usage) = &turn_reply.usage {
                    if let Ok(value) = serde_json::to_value(usage) {
                        response.insert("usage".into(), value);
                    }
                }
            }
            Some(Err(error)) => {
                response.insert("error".into(), json!(error));
            }
            None => {}
        }
        Ok(response)
    }

    fn start(&mut self, turn: Turn) -> Result<u64, PtydError> {
        let timeout = turn.timeout_ms.unwrap_or(90000);
        if !(1_000..=300_000).contains(&timeout)
            || turn.prompt.trim().is_empty()
            || !turn.cwd.is_absolute()
            || !turn.cwd.is_dir()
        {
            return Err(PtydError::InvalidParams(
                "Expected a prompt, absolute workspace directory and 1000 to 300000 ms timeout"
                    .into(),
            ));
        }
        let search = self.search.clone().or_else(|| std::env::var_os("PATH"));
        let (agent, bin) = resolve_helper_agent(&turn.agent, search.as_deref())?;
        for j in &mut self.jobs {
            j.collect();
        }
        if self.jobs.iter().filter(|j| j.worker.is_some()).count() >= 4 {
            return Err(PtydError::InvalidParams(
                "Four helpers are active. Wait for a turn or cancel it.".into(),
            ));
        }
        let id = self
            .next
            .checked_add(1)
            .ok_or_else(|| PtydError::InvalidParams("Turn limit reached".into()))?;
        let request = HelperAgentRequest {
            request_id: id,
            cwd: turn.cwd,
            prompt: turn.prompt,
            workspace_summary: turn.workspace_summary,
        };
        let timeout = Duration::from_millis(timeout);
        let driver: BackendDriver = agent.transport();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let worker = thread::Builder::new()
            .name("ptyd-helper".into())
            .spawn(move || {
                let prompt = format_helper_agent_prompt(&request);
                let (label, args) = build_helper_agent_argv(agent, &prompt, None, timeout);
                let mut command = Command::new(bin);
                command
                    .args(args)
                    .current_dir(request.cwd)
                    .process_group(0)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let outcome = match driver {
                    BackendDriver::PlainTextCli => {
                        command.stdin(Stdio::null());
                        run(&mut command, timeout, &stop).map(|reply| TurnReply {
                            reply,
                            usage: None,
                        })
                    }
                    BackendDriver::PiRpc => {
                        command.stdin(Stdio::piped());
                        run_pi_rpc(&mut command, &prompt, timeout, &stop)
                    }
                };
                outcome.map_err(|e| format!("{label} {e}"))
            })
            .map_err(|source| PtydError::Io {
                context: "Start helper worker".into(),
                source,
            })?;
        self.next = id;
        if self.jobs.len() >= 16 {
            if let Some(i) = self.jobs.iter().position(|j| j.outcome.is_some()) {
                self.jobs.remove(i);
            }
        }
        self.jobs.push_back(Job {
            id,
            agent,
            cancel,
            worker: Some(worker),
            outcome: None,
        });
        Ok(id)
    }
}

fn resolve_helper_agent(
    requested: &str,
    search: Option<&OsStr>,
) -> Result<(Kind, PathBuf), PtydError> {
    let trimmed = requested.trim();
    let auto = trimmed.eq_ignore_ascii_case("auto");
    let forced = if auto { None } else { Kind::parse_cli(trimmed) };
    Kind::CLI_AUTO_ORDER
        .into_iter()
        .filter(|k| auto || forced == Some(*k))
        .find_map(|k| find_executable_in_path(k.program(), search).map(|p| (k, p)))
        .ok_or_else(|| {
            PtydError::InvalidParams(
                "No matching helper CLI. Install agy, claude, codex or pi on the PTY host.".into(),
            )
        })
}

fn nonblocking(pipe: &impl AsRawFd) -> io::Result<()> {
    // SAFETY: borrowed handles outlive both fcntl calls and no ownership changes.
    unsafe {
        let flags = libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

// Limit each drain so noisy agents cannot prevent timeout or cancellation.
fn drain(pipe: &mut impl Read, out: &mut Vec<u8>) -> io::Result<()> {
    let mut buf = [0_u8; 8192];
    for _ in 0..16 {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n.min(65536 - out.len())]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn run(command: &mut Command, timeout: Duration, stop: &AtomicBool) -> io::Result<String> {
    let deadline = Instant::now() + timeout;
    let mut child = command.spawn()?;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let result = (|| {
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("Missing stdout"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("Missing stderr"))?;
        nonblocking(&stdout)?;
        nonblocking(&stderr)?;
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(io::Error::other("cancelled"));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(format!("timed out after {timeout:?}")));
            }
            drain(&mut stdout, &mut out)?;
            drain(&mut stderr, &mut err)?;
            if let Some(status) = child.try_wait()? {
                drain(&mut stdout, &mut out)?;
                drain(&mut stderr, &mut err)?;
                return Ok(status);
            }
            thread::sleep(Duration::from_millis(20));
        }
    })();
    let status = match result {
        Ok(status) => status,
        Err(e) => {
            if child.try_wait()?.is_none() {
                let pid = i32::try_from(child.id()).map_err(io::Error::other)?;
                // SAFETY: process_group(0) made this unreaped child its own group leader.
                if unsafe { libc::kill(-pid, libc::SIGKILL) } != 0 {
                    child.kill()?;
                }
                child.wait()?;
            }
            return Err(e);
        }
    };
    let text = String::from_utf8_lossy(&out);
    if !status.success() {
        let detail = String::from_utf8_lossy(&err);
        let line = detail
            .lines()
            .chain(text.lines())
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("no error output");
        let code = status
            .code()
            .map_or_else(|| "signal".to_owned(), |code| code.to_string());
        return Err(io::Error::other(format!("exited ({code}): {line}")));
    }
    if text.trim().is_empty() {
        return Err(io::Error::other("returned an empty reply"));
    }
    Ok(text.trim().to_owned())
}

/// Splits raw stdout byte chunks strictly on `0x0A` (LF) boundaries with a hard frame cap.
struct LfFramer {
    buf: Vec<u8>,
    max_frame_bytes: usize,
}

impl LfFramer {
    fn new(max_frame_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_frame_bytes,
        }
    }

    fn push(&mut self, mut chunk: &[u8]) -> io::Result<Vec<Vec<u8>>> {
        let mut frames = Vec::new();
        while !chunk.is_empty() {
            if let Some(pos) = chunk.iter().position(|&b| b == 0x0A) {
                let frame_len = self.buf.len().saturating_add(pos);
                if frame_len > self.max_frame_bytes {
                    self.buf.clear();
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("rpc frame exceeded {} byte limit", self.max_frame_bytes),
                    ));
                }
                self.buf.extend_from_slice(&chunk[..pos]);
                frames.push(std::mem::take(&mut self.buf));
                chunk = &chunk[pos + 1..];
            } else {
                let buffered_len = self.buf.len().saturating_add(chunk.len());
                if buffered_len > self.max_frame_bytes {
                    self.buf.clear();
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("rpc frame exceeded {} byte limit", self.max_frame_bytes),
                    ));
                }
                self.buf.extend_from_slice(chunk);
                break;
            }
        }
        Ok(frames)
    }

    fn finish(&mut self) -> Option<Vec<u8>> {
        if self.buf.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.buf))
        }
    }
}

/// Fixed-capacity byte buffer that retains only the newest `cap` bytes of stderr.
struct TailBuffer {
    buf: Vec<u8>,
    cap: usize,
}

impl TailBuffer {
    fn new(cap: usize) -> Self {
        Self {
            buf: Vec::new(),
            cap,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if self.cap == 0 || bytes.is_empty() {
            return;
        }
        if bytes.len() >= self.cap {
            self.buf.clear();
            self.buf.extend_from_slice(&bytes[bytes.len() - self.cap..]);
            return;
        }
        let overflow = self
            .buf
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(self.cap);
        if overflow > 0 {
            self.buf.drain(..overflow);
        }
        self.buf.extend_from_slice(bytes);
    }

    fn to_lossy_string(&self) -> String {
        String::from_utf8_lossy(&self.buf).into_owned()
    }
}

#[derive(Default)]
struct PiRpcParser {
    completed_messages: Vec<String>,
    current_message_deltas: String,
    completed_bytes: usize,
    settled: bool,
    stats_received: bool,
    usage: Option<HelperUsage>,
    fatal_error: Option<String>,
    assistant_error: Option<String>,
}

impl PiRpcParser {
    fn check_reply_budget(&mut self, added_bytes: usize) -> bool {
        let total = self
            .completed_bytes
            .saturating_add(self.current_message_deltas.len())
            .saturating_add(added_bytes);
        if total > PI_RPC_MAX_REPLY_BYTES {
            self.fatal_error = Some(format!(
                "rpc reply exceeded {PI_RPC_MAX_REPLY_BYTES} byte limit"
            ));
            return false;
        }
        true
    }

    fn push_completed(&mut self, text: String) {
        if self.check_reply_budget(text.len()) {
            self.completed_bytes = self.completed_bytes.saturating_add(text.len());
            self.completed_messages.push(text);
        }
    }

    fn ingest_frame(&mut self, frame: &[u8]) {
        if frame.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let Ok(value) = serde_json::from_slice::<Value>(frame) else {
            return;
        };
        let Some(kind) = value.get("type").and_then(Value::as_str) else {
            return;
        };
        match kind {
            "message_start" => {
                if value
                    .get("message")
                    .and_then(|m| m.get("role"))
                    .and_then(Value::as_str)
                    == Some("assistant")
                    && !self.current_message_deltas.is_empty()
                {
                    let flushed = std::mem::take(&mut self.current_message_deltas);
                    self.push_completed(flushed);
                }
            }
            "message_update" => {
                if let Some(event) = value.get("assistantMessageEvent") {
                    match event.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                                if self.check_reply_budget(delta.len()) {
                                    self.current_message_deltas.push_str(delta);
                                }
                            }
                        }
                        Some("error") => {
                            let detail = event
                                .get("error")
                                .and_then(|e| e.get("errorMessage").or(Some(e)))
                                .and_then(Value::as_str)
                                .or_else(|| event.get("reason").and_then(Value::as_str))
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            if let Some(detail) = detail {
                                self.assistant_error = Some(detail.to_owned());
                            }
                        }
                        _ => {}
                    }
                } else if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    if self.check_reply_budget(delta.len()) {
                        self.current_message_deltas.push_str(delta);
                    }
                }
            }
            "message_end" => {
                let Some(message) = value.get("message") else {
                    return;
                };
                if message.get("role").and_then(Value::as_str) != Some("assistant") {
                    return;
                }
                if let Some(err) = message
                    .get("errorMessage")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.assistant_error = Some(err.to_owned());
                } else if message.get("stopReason").and_then(Value::as_str) != Some("error") {
                    // A clean finalized assistant message supersedes any earlier retried error.
                    self.assistant_error = None;
                }
                let extracted = extract_assistant_content_text(message.get("content"));
                let streamed = std::mem::take(&mut self.current_message_deltas);
                if !extracted.is_empty() {
                    self.push_completed(extracted);
                } else if !streamed.is_empty() {
                    self.push_completed(streamed);
                }
            }
            "agent_settled" | "agent_end" => {
                self.settled = true;
            }
            "response" => {
                let command = value.get("command").and_then(Value::as_str);
                let success = value
                    .get("success")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                match command {
                    Some("prompt") if !success => {
                        let err = value
                            .get("error")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("prompt command failed");
                        self.fatal_error = Some(err.to_owned());
                    }
                    Some("get_session_stats") => {
                        self.stats_received = true;
                        if success {
                            if let Some(data) = value.get("data") {
                                self.usage = parse_session_stats_usage(data);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn final_reply(&self) -> String {
        let mut parts: Vec<&str> = self
            .completed_messages
            .iter()
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .collect();
        if !self.current_message_deltas.trim().is_empty() {
            parts.push(self.current_message_deltas.as_str());
        }
        parts.join("\n\n").trim().to_owned()
    }
}

fn extract_assistant_content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => {
            let mut out = String::new();
            for item in items {
                match item {
                    Value::String(text) => out.push_str(text),
                    Value::Object(obj)
                        if obj.get("type").and_then(Value::as_str) == Some("text") =>
                    {
                        if let Some(text) = obj.get("text").and_then(Value::as_str) {
                            out.push_str(text);
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn parse_session_stats_usage(data: &Value) -> Option<HelperUsage> {
    let tokens = data.get("tokens").and_then(|t| {
        t.as_u64()
            .or_else(|| t.get("total").and_then(Value::as_u64))
            .or_else(|| {
                let input = t.get("input").and_then(Value::as_u64);
                let output = t.get("output").and_then(Value::as_u64);
                let cache_read = t.get("cacheRead").and_then(Value::as_u64).unwrap_or(0);
                let cache_write = t.get("cacheWrite").and_then(Value::as_u64).unwrap_or(0);
                match (input, output) {
                    (None, None) => None,
                    _ => Some(
                        input
                            .unwrap_or(0)
                            .saturating_add(output.unwrap_or(0))
                            .saturating_add(cache_read)
                            .saturating_add(cache_write),
                    ),
                }
            })
    });
    let cost = data
        .get("cost")
        .and_then(|c| {
            c.as_f64()
                .or_else(|| c.get("total").and_then(Value::as_f64))
        })
        .filter(|v| v.is_finite());
    let context_pct = data
        .get("contextUsage")
        .and_then(|cu| {
            cu.get("percent").and_then(Value::as_f64).or_else(|| {
                let used = cu.get("tokens").and_then(Value::as_f64)?;
                let window = cu.get("contextWindow").and_then(Value::as_f64)?;
                if window > 0.0 {
                    Some((used / window) * 100.0)
                } else {
                    None
                }
            })
        })
        .or_else(|| data.get("context_pct").and_then(Value::as_f64))
        .filter(|v| v.is_finite());
    let usage = HelperUsage {
        tokens,
        cost,
        context_pct,
    };
    (!usage.is_empty()).then_some(usage)
}

fn encode_rpc_command(payload: &Value) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(payload)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    // Invariant: strict LF (0x0A) frame terminator, never CRLF.
    bytes.push(0x0A);
    Ok(bytes)
}

enum WriteOutcome {
    Written,
    BrokenPipe,
}

struct ChildGuard {
    child: Child,
    reaped: Option<ExitStatus>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self {
            child,
            reaped: None,
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.reaped {
            return Ok(Some(status));
        }
        if let Some(status) = self.child.try_wait()? {
            self.reaped = Some(status);
            return Ok(Some(status));
        }
        Ok(None)
    }

    fn kill_group_and_reap(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.try_wait()? {
            return Ok(status);
        }
        let pid = i32::try_from(self.child.id()).map_err(io::Error::other)?;
        // SAFETY: process_group(0) made this unreaped child its own group leader.
        if unsafe { libc::kill(-pid, libc::SIGKILL) } != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                let _ = self.child.kill();
            }
        }
        let status = self.child.wait()?;
        self.reaped = Some(status);
        Ok(status)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.reaped.is_none() {
            let _ = self.kill_group_and_reap();
        }
    }
}

struct PiRpcSession {
    guard: ChildGuard,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    stderr: ChildStderr,
    stdout_eof: bool,
    stderr_eof: bool,
    framer: LfFramer,
    parser: PiRpcParser,
    stderr_tail: TailBuffer,
}

impl PiRpcSession {
    fn spawn(command: &mut Command) -> io::Result<Self> {
        let mut guard = ChildGuard::new(command.spawn()?);
        let stdin = guard
            .child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("Missing stdin"))?;
        let stdout = guard
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("Missing stdout"))?;
        let stderr = guard
            .child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("Missing stderr"))?;
        nonblocking(&stdin)?;
        nonblocking(&stdout)?;
        nonblocking(&stderr)?;
        Ok(Self {
            guard,
            stdin: Some(stdin),
            stdout,
            stderr,
            stdout_eof: false,
            stderr_eof: false,
            framer: LfFramer::new(PI_RPC_MAX_FRAME_BYTES),
            parser: PiRpcParser::default(),
            stderr_tail: TailBuffer::new(PI_RPC_STDERR_TAIL_BYTES),
        })
    }

    fn drain_stdout(&mut self) -> io::Result<usize> {
        if self.stdout_eof {
            return Ok(0);
        }
        let mut buf = [0_u8; 8192];
        let mut reads = 0;
        let mut total = 0;
        while reads < 64 {
            match self.stdout.read(&mut buf) {
                Ok(0) => {
                    self.stdout_eof = true;
                    if let Some(trailing) = self.framer.finish() {
                        self.parser.ingest_frame(&trailing);
                    }
                    break;
                }
                Ok(n) => {
                    reads += 1;
                    total += n;
                    let frames = self.framer.push(&buf[..n])?;
                    for frame in frames {
                        self.parser.ingest_frame(&frame);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(total)
    }

    fn drain_stderr(&mut self) -> io::Result<usize> {
        if self.stderr_eof {
            return Ok(0);
        }
        let mut buf = [0_u8; 8192];
        let mut reads = 0;
        let mut total = 0;
        while reads < 32 {
            match self.stderr.read(&mut buf) {
                Ok(0) => {
                    self.stderr_eof = true;
                    break;
                }
                Ok(n) => {
                    reads += 1;
                    total += n;
                    self.stderr_tail.push(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(total)
    }

    fn drain_all_after_exit(&mut self) -> io::Result<()> {
        while !self.stdout_eof && self.drain_stdout()? > 0 {}
        while !self.stderr_eof && self.drain_stderr().unwrap_or(0) > 0 {}
        Ok(())
    }

    fn poll(&self, timeout: Duration, watch_stdin: bool) -> io::Result<()> {
        let stdin_fd = if watch_stdin {
            self.stdin.as_ref().map(AsRawFd::as_raw_fd).unwrap_or(-1)
        } else {
            -1
        };
        let mut fds = [
            libc::pollfd {
                fd: if self.stdout_eof {
                    -1
                } else {
                    self.stdout.as_raw_fd()
                },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if self.stderr_eof {
                    -1
                } else {
                    self.stderr.as_raw_fd()
                },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLOUT,
                revents: 0,
            },
        ];
        if fds.iter().all(|p| p.fd < 0) {
            thread::sleep(timeout.min(Duration::from_millis(10)));
            return Ok(());
        }
        // Clamp non-zero remaining time to >=1 ms so sub-ms deadlines never busy-spin poll(..., 0).
        let timeout_ms = if timeout.is_zero() {
            0
        } else {
            i32::try_from(timeout.as_millis().clamp(1, 10)).unwrap_or(10)
        };
        // SAFETY: `fds` is a valid stack array of length 3 for the duration of `poll`.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 3, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
        Ok(())
    }

    fn write_command(
        &mut self,
        payload: &Value,
        deadline: Instant,
        check_stop: Option<&AtomicBool>,
    ) -> io::Result<WriteOutcome> {
        let bytes = encode_rpc_command(payload)?;
        let mut written = 0;
        while written < bytes.len() {
            if check_stop.is_some_and(|stop| stop.load(Ordering::Acquire)) {
                return Err(io::Error::other("cancelled"));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::other("timed out writing rpc command"));
            }
            let Some(child_stdin) = self.stdin.as_mut() else {
                return Ok(WriteOutcome::BrokenPipe);
            };
            match child_stdin.write(&bytes[written..]) {
                Ok(0) => return Ok(WriteOutcome::BrokenPipe),
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                    return Ok(WriteOutcome::BrokenPipe);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // Drain stdout/stderr while blocked on stdin to prevent pipe-buffer deadlock.
                    self.drain_stdout()?;
                    if self.drain_stderr().is_err() {
                        self.stderr_eof = true;
                    }
                    self.poll(remaining, true)?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(WriteOutcome::Written)
    }

    fn drain_until(&mut self, deadline: Instant, mut done: impl FnMut(&mut Self) -> bool) {
        while Instant::now() < deadline {
            if done(self) {
                break;
            }
            if self.drain_stdout().is_err() {
                self.stdout_eof = true;
                break;
            }
            if self.drain_stderr().is_err() {
                self.stderr_eof = true;
            }
            if done(self) {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if self.poll(remaining, false).is_err() {
                break;
            }
        }
    }

    fn abort_and_reap(&mut self) {
        let grace_deadline = Instant::now() + PI_RPC_GRACE_TIMEOUT;
        let _ = self.write_command(&json!({ "type": "abort" }), grace_deadline, None);
        self.drain_until(grace_deadline, |s| {
            s.parser.settled || matches!(s.guard.try_wait(), Ok(Some(_)))
        });
        drop(self.stdin.take());
        if self.parser.settled {
            let exit_deadline = Instant::now() + PI_RPC_SETTLED_EXIT_GRACE;
            while Instant::now() < exit_deadline {
                if matches!(self.guard.try_wait(), Ok(Some(_))) {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        let _ = self.guard.kill_group_and_reap();
    }

    fn fetch_session_stats(&mut self, stop: &AtomicBool) {
        let stats_deadline = Instant::now() + PI_RPC_GRACE_TIMEOUT;
        if !matches!(
            self.write_command(
                &json!({ "type": "get_session_stats" }),
                stats_deadline,
                Some(stop),
            ),
            Ok(WriteOutcome::Written)
        ) {
            return;
        }
        // Do not stop on try_wait(): a fast-exiting child can exit before buffered stdout drains.
        self.drain_until(stats_deadline, |s| {
            stop.load(Ordering::Acquire) || s.parser.stats_received || s.stdout_eof
        });
    }
}

fn format_exit_error(
    status: ExitStatus,
    stderr_tail: &TailBuffer,
    parser: &PiRpcParser,
) -> io::Error {
    let stderr_text = stderr_tail.to_lossy_string();
    let line = stderr_text
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .or(parser.fatal_error.as_deref())
        .or(parser.assistant_error.as_deref())
        .unwrap_or("no error output");
    let code = status
        .code()
        .map_or_else(|| "signal".to_owned(), |code| code.to_string());
    io::Error::other(format!("exited ({code}): {line}"))
}

fn run_pi_rpc(
    command: &mut Command,
    prompt: &str,
    timeout: Duration,
    stop: &AtomicBool,
) -> io::Result<TurnReply> {
    let deadline = Instant::now() + timeout;
    let mut session = PiRpcSession::spawn(command)?;

    if let Err(err) = session.write_command(
        &json!({ "type": "prompt", "message": prompt }),
        deadline,
        Some(stop),
    ) {
        // Avoid writing `abort` onto a partial/full prompt frame; close stdin and reap directly.
        drop(session.stdin.take());
        let _ = session.guard.kill_group_and_reap();
        return Err(err);
    }

    let mut natural_exit = None;
    loop {
        if stop.load(Ordering::Acquire) {
            session.abort_and_reap();
            return Err(io::Error::other("cancelled"));
        }
        if Instant::now() >= deadline {
            session.abort_and_reap();
            return Err(io::Error::other(format!("timed out after {timeout:?}")));
        }

        if let Err(err) = session.drain_stdout() {
            drop(session.stdin.take());
            let _ = session.guard.kill_group_and_reap();
            return Err(err);
        }
        if session.drain_stderr().is_err() {
            session.stderr_eof = true;
        }

        if session.parser.fatal_error.is_some() || session.parser.settled {
            break;
        }

        if let Some(status) = session.guard.try_wait()? {
            session.drain_all_after_exit()?;
            natural_exit = Some(status);
            break;
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            continue;
        }
        session.poll(remaining, false)?;
    }

    if let Some(fatal) = session.parser.fatal_error.take() {
        drop(session.stdin.take());
        let _ = session.guard.kill_group_and_reap();
        return Err(io::Error::other(fatal));
    }

    if session.parser.settled {
        session.fetch_session_stats(stop);
        drop(session.stdin.take());
        let reap_deadline = Instant::now() + PI_RPC_GRACE_TIMEOUT;
        session.drain_until(reap_deadline, |s| {
            matches!(s.guard.try_wait(), Ok(Some(_)))
        });
        if let Ok(Some(status)) = session.guard.try_wait() {
            natural_exit = Some(status);
        } else {
            let _ = session.guard.kill_group_and_reap();
        }
    } else if let Some(status) = natural_exit {
        drop(session.stdin.take());
        if !status.success() {
            return Err(format_exit_error(
                status,
                &session.stderr_tail,
                &session.parser,
            ));
        }
    }

    if let Some(err) = session.parser.assistant_error.take() {
        return Err(io::Error::other(err));
    }

    let reply = session.parser.final_reply();
    if reply.is_empty() {
        if let Some(status) = natural_exit.filter(|s| !s.success()) {
            return Err(format_exit_error(
                status,
                &session.stderr_tail,
                &session.parser,
            ));
        }
        return Err(io::Error::other("returned an empty reply"));
    }
    Ok(TurnReply {
        reply,
        usage: session.parser.usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fixture(path: &std::path::Path, timeout: Duration) -> Result<String, String> {
        run(
            Command::new(path)
                .process_group(0)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
            timeout,
            &AtomicBool::new(false),
        )
        .map_err(|e| e.to_string())
    }

    fn wait_for_turn(
        helpers: &mut Helpers,
        id: u64,
        timeout: Duration,
    ) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
        let deadline = Instant::now() + timeout;
        loop {
            let res = helpers.dispatch(json!({ "op": "result", "id": id }))?;
            if res.get("done").and_then(Value::as_bool) == Some(true) {
                return Ok(res);
            }
            if Instant::now() >= deadline {
                return Err(format!("timed out waiting for turn {id}").into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn temp_test_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!(
            "owo_ptyd_472_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn write_exec(path: &std::path::Path, content: &str) -> Result<(), Box<dyn std::error::Error>> {
        std::fs::write(path, content)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    #[test]
    fn lf_framer_splits_strictly_on_0x0a_and_caps_at_1mib(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut framer = LfFramer::new(PI_RPC_MAX_FRAME_BYTES);
        // Unicode line separators (U+2028, U+2029) and CR must never split frames.
        let line1 = "{\"a\":\"x\u{2028}y\u{2029}z\r\"}\n";
        let line2 = "{\"b\":2}\n";
        let combined = format!("{line1}{line2}");
        let mut collected = Vec::new();
        for b in combined.as_bytes() {
            collected.extend(framer.push(std::slice::from_ref(b))?);
        }
        assert_eq!(collected.len(), 2);
        assert_eq!(collected[0], &line1.as_bytes()[..line1.len() - 1]);
        assert_eq!(collected[1], &line2.as_bytes()[..line2.len() - 1]);

        // Multi-frame single chunk.
        let multi = framer.push(b"one\ntwo\nthree")?;
        assert_eq!(multi, vec![b"one".to_vec(), b"two".to_vec()]);
        assert_eq!(framer.finish(), Some(b"three".to_vec()));

        // Exact 1 MiB frame succeeds.
        let mut exact_framer = LfFramer::new(PI_RPC_MAX_FRAME_BYTES);
        let exact = vec![b'a'; PI_RPC_MAX_FRAME_BYTES];
        assert!(exact_framer.push(&exact)?.is_empty());
        let done = exact_framer.push(b"\n")?;
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].len(), PI_RPC_MAX_FRAME_BYTES);

        // 1 MiB + 1 byte without newline fails fast.
        let mut over_framer = LfFramer::new(PI_RPC_MAX_FRAME_BYTES);
        assert!(over_framer.push(&vec![b'x'; PI_RPC_MAX_FRAME_BYTES])?.is_empty());
        let err = over_framer
            .push(b"y")
            .err()
            .ok_or("expected >1 MiB frame error")?;
        assert!(err.to_string().contains("exceeded"));

        // 1 MiB + 1 byte terminated by LF also fails fast.
        let mut over_lf = LfFramer::new(PI_RPC_MAX_FRAME_BYTES);
        let mut oversized = vec![b'z'; PI_RPC_MAX_FRAME_BYTES + 1];
        oversized.push(0x0A);
        assert!(over_lf.push(&oversized).is_err());
        Ok(())
    }

    #[test]
    fn tail_buffer_retains_newest_8kib() {
        let mut tail = TailBuffer::new(PI_RPC_STDERR_TAIL_BYTES);
        tail.push(&vec![b'A'; 6000]);
        tail.push(&vec![b'B'; 4000]);
        let s = tail.to_lossy_string();
        assert_eq!(s.len(), PI_RPC_STDERR_TAIL_BYTES);
        assert!(s.starts_with(&"A".repeat(4192)));
        assert!(s.ends_with(&"B".repeat(4000)));

        // Single push larger than cap retains exact newest 8 KiB.
        let mut big = vec![b'C'; 10_000];
        big.extend_from_slice(b"TAIL_MARKER");
        tail.push(&big);
        let s2 = tail.to_lossy_string();
        assert_eq!(s2.len(), PI_RPC_STDERR_TAIL_BYTES);
        assert!(s2.ends_with("TAIL_MARKER"));
    }

    #[test]
    fn pi_rpc_parser_deduplicates_deltas_and_parses_usage(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut parser = PiRpcParser::default();
        parser.ingest_frame(b"not json at all");
        parser.ingest_frame(b"");
        parser.ingest_frame(br#"{"type":"message_end","message":{"role":"user","content":"ignored"}}"#);
        parser.ingest_frame(br#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"hel"}}"#);
        parser.ingest_frame(br#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"lo"}}"#);
        parser.ingest_frame(br#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"hello"}]}}"#);
        parser.ingest_frame(br#"{"type":"message_end","message":{"role":"toolResult","content":"ignored tool"}}"#);
        parser.ingest_frame(br#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"world"}}"#);
        parser.ingest_frame(br#"{"type":"agent_settled"}"#);
        parser.ingest_frame(br#"{"type":"response","command":"get_session_stats","success":true,"data":{"tokens":{"input":20,"output":10,"total":30},"cost":0.01,"contextUsage":{"tokens":30,"contextWindow":1000,"percent":3.0}}}"#);

        assert!(parser.settled);
        assert!(parser.stats_received);
        assert_eq!(parser.final_reply(), "hello\n\nworld");
        let usage = parser.usage.as_ref().ok_or("missing parsed usage")?;
        assert_eq!(usage.tokens, Some(30));
        assert_eq!(usage.cost, Some(0.01));
        assert_eq!(usage.context_pct, Some(3.0));

        // Fallback usage shape without `total` or `percent`.
        let fallback = parse_session_stats_usage(&json!({
            "tokens": { "input": 40, "output": 10 },
            "cost": { "total": 0.05 },
            "contextUsage": { "tokens": 50, "contextWindow": 200 }
        }))
        .ok_or("missing fallback usage")?;
        assert_eq!(fallback.tokens, Some(50));
        assert_eq!(fallback.cost, Some(0.05));
        assert_eq!(fallback.context_pct, Some(25.0));

        // Mid-stream nested error is captured even after partial text, and cleared on clean retry.
        let mut err_parser = PiRpcParser::default();
        err_parser.ingest_frame(br#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"partial..."}}"#);
        err_parser.ingest_frame(br#"{"type":"message_update","assistantMessageEvent":{"type":"error","error":{"errorMessage":"rate limit exceeded"}}}"#);
        assert_eq!(
            err_parser.assistant_error.as_deref(),
            Some("rate limit exceeded")
        );
        err_parser.ingest_frame(br#"{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"recovered"}]}}"#);
        assert_eq!(err_parser.assistant_error, None);
        assert_eq!(err_parser.final_reply(), "recovered");

        // Cumulative multi-frame reply cap prevents unbounded memory growth.
        let mut cap_parser = PiRpcParser::default();
        let big_delta = format!(
            r#"{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","delta":"{}"}}}}"#,
            "A".repeat(65_536)
        );
        for _ in 0..17 {
            cap_parser.ingest_frame(big_delta.as_bytes());
        }
        assert!(cap_parser
            .fatal_error
            .as_deref()
            .is_some_and(|e| e.contains("exceeded")));
        Ok(())
    }

    #[test]
    fn encode_rpc_command_terminates_strictly_with_lf() -> Result<(), Box<dyn std::error::Error>> {
        let bytes = encode_rpc_command(&json!({
            "type": "prompt",
            "message": "line1\r\nline2\nline3"
        }))?;
        assert_eq!(bytes.last(), Some(&0x0A));
        assert!(!bytes.ends_with(b"\r\n"));
        assert!(!bytes[..bytes.len() - 1].contains(&0x0A));
        assert!(!bytes[..bytes.len() - 1].contains(&0x0D));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_189_cli_subprocess_handles_reply_error_and_timeout(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir =
            std::env::temp_dir().join(format!("owo_ptyd_189_subproc_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;

        let ok_script = dir.join("fake_ok");
        write_exec(&ok_script, "#!/bin/sh\necho \"hello from fake agent\"\n")?;
        let reply = fixture(&ok_script, Duration::from_secs(5))?;
        assert_eq!(reply, "hello from fake agent");

        let err_script = dir.join("fake_err");
        write_exec(&err_script, "#!/bin/sh\necho \"boom detail\" >&2\nexit 2\n")?;
        let err = fixture(&err_script, Duration::from_secs(5))
            .err()
            .ok_or("expected non-zero exit error")?;
        assert!(err.contains("exited (2)"));
        assert!(err.contains("boom detail"));

        let slow_script = dir.join("fake_slow");
        write_exec(&slow_script, "#!/bin/sh\nsleep 5\n")?;
        let timeout_err = fixture(&slow_script, Duration::from_secs(1))
            .err()
            .ok_or("expected timeout error")?;
        assert!(timeout_err.contains("timed out after 1s"));

        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_turn_returns_reply_and_usage() -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_basic")?;
        let fake_pi = dir.join("pi");
        let stdin_capture = dir.join("stdin.raw");
        write_exec(
            &fake_pi,
            &format!(
                r#"#!/bin/sh
if [ "$1" != "--mode" ] || [ "$2" != "rpc" ] || [ "$3" != "--no-session" ]; then
  echo "bad argv: $*" >&2
  exit 2
fi
IFS= read -r line
printf '%s\n' "$line" >> "{capture}"
printf '{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","delta":"hello "}}}}\n'
printf '{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","delta":"from pi"}}}}\n'
printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"hello from pi"}}]}}}}\n'
printf '{{"type":"agent_settled"}}\n'
IFS= read -r stats_req
printf '%s\n' "$stats_req" >> "{capture}"
printf '{{"type":"response","command":"get_session_stats","success":true,"data":{{"tokens":{{"input":10,"output":5,"total":15}},"cost":0.0025,"contextUsage":{{"tokens":15,"contextWindow":1000,"percent":1.5}}}}}}\n'
"#,
                capture = stdin_capture.display()
            ),
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": {
                "agent": "pi",
                "prompt": "ping",
                "cwd": dir,
                "timeout_ms": 5000
            }
        }))?;
        let id = started
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("missing turn id")?;
        let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
        let captured = std::fs::read(&stdin_capture)?;
        assert!(!captured.contains(&0x0D), "stdin contained CR byte");
        let captured_str = String::from_utf8(captured)?;
        let mut lines = captured_str.lines();
        let prompt_cmd: Value = serde_json::from_str(lines.next().ok_or("missing prompt line")?)?;
        assert_eq!(prompt_cmd["type"], "prompt");
        assert!(prompt_cmd["message"]
            .as_str()
            .is_some_and(|m| m.contains("ping")));
        let stats_cmd: Value = serde_json::from_str(lines.next().ok_or("missing stats line")?)?;
        assert_eq!(stats_cmd["type"], "get_session_stats");

        std::fs::remove_dir_all(&dir)?;
        assert_eq!(outcome.get("agent").and_then(Value::as_str), Some("pi"));
        assert_eq!(
            outcome.get("reply").and_then(Value::as_str),
            Some("hello from pi")
        );
        let usage = outcome.get("usage").ok_or("missing usage field")?;
        assert_eq!(usage.get("tokens").and_then(Value::as_u64), Some(15));
        assert_eq!(usage.get("cost").and_then(Value::as_f64), Some(0.0025));
        assert_eq!(usage.get("context_pct").and_then(Value::as_f64), Some(1.5));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_preserves_reply_over_64kib() -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_large")?;
        let fake_pi = dir.join("pi");
        let chunk = "X".repeat(1024);
        write_exec(
            &fake_pi,
            &format!(
                r#"#!/bin/sh
IFS= read -r _prompt
i=0
while [ "$i" -lt 80 ]; do
  printf '{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","delta":"{chunk}"}}}}\n'
  i=$((i + 1))
done
printf '{{"type":"agent_settled"}}\n'
IFS= read -r _stats
printf '{{"type":"response","command":"get_session_stats","success":true,"data":{{"tokens":{{"total":81920}},"cost":0.12,"contextUsage":{{"percent":12.5}}}}}}\n'
"#
            ),
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": {
                "agent": "pi",
                "prompt": "big reply",
                "cwd": dir,
                "timeout_ms": 5000
            }
        }))?;
        let id = started
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("missing turn id")?;
        let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
        std::fs::remove_dir_all(&dir)?;
        let reply = outcome
            .get("reply")
            .and_then(Value::as_str)
            .ok_or("missing reply")?;
        assert_eq!(reply.len(), 80 * 1024);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_nonzero_exit_reports_stderr_tail() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = temp_test_dir("pi_err")?;
        let fake_pi = dir.join("pi");
        let pad = "E".repeat(1024);
        write_exec(
            &fake_pi,
            &format!(
                r#"#!/bin/sh
i=0
while [ "$i" -lt 12 ]; do
  printf 'noise-%d-{pad}\n' "$i" >&2
  i=$((i + 1))
done
printf 'fatal pi tail detail\n' >&2
exit 3
"#
            ),
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": {
                "agent": "pi",
                "prompt": "fail please",
                "cwd": dir,
                "timeout_ms": 5000
            }
        }))?;
        let id = started
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("missing turn id")?;
        let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
        std::fs::remove_dir_all(&dir)?;
        let err = outcome
            .get("error")
            .and_then(Value::as_str)
            .ok_or("expected error field")?;
        assert!(err.contains("exited (3)"), "{err}");
        assert!(err.contains("fatal pi tail detail"), "{err}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_partial_text_with_assistant_error_fails(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_partial_err")?;
        let fake_pi = dir.join("pi");
        write_exec(
            &fake_pi,
            r#"#!/bin/sh
IFS= read -r _prompt
printf '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"partial answer "}}\n'
printf '{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"provider rate limit","content":[{"type":"text","text":"partial answer"}]}}\n'
printf '{"type":"agent_settled"}\n'
"#,
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "pi", "prompt": "partial", "cwd": dir, "timeout_ms": 5000 }
        }))?;
        let id = started.get("id").and_then(Value::as_u64).ok_or("missing id")?;
        let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
        std::fs::remove_dir_all(&dir)?;
        assert!(outcome.get("reply").is_none());
        let err = outcome
            .get("error")
            .and_then(Value::as_str)
            .ok_or("expected assistant error")?;
        assert!(err.contains("provider rate limit"), "{err}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_cancel_sends_graceful_abort() -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_cancel")?;
        let fake_pi = dir.join("pi");
        let started_marker = dir.join("started");
        let abort_marker = dir.join("aborted");
        write_exec(
            &fake_pi,
            &format!(
                r#"#!/bin/sh
IFS= read -r _prompt
printf 'started\n' > "{started}"
while IFS= read -r cmd; do
  case "$cmd" in
    *'"type":"abort"'*)
      printf 'aborted\n' > "{aborted}"
      printf '{{"type":"agent_settled"}}\n'
      exit 0
      ;;
  esac
done
"#,
                started = started_marker.display(),
                aborted = abort_marker.display()
            ),
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": {
                "agent": "pi",
                "prompt": "slow turn",
                "cwd": dir,
                "timeout_ms": 10000
            }
        }))?;
        let id = started
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("missing turn id")?;
        let wait_deadline = Instant::now() + Duration::from_secs(3);
        while !started_marker.exists() {
            if Instant::now() >= wait_deadline {
                return Err("fake pi never started".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
        helpers.dispatch(json!({ "op": "cancel", "id": id }))?;
        let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(3))?;
        let abort_text = std::fs::read_to_string(&abort_marker)?;
        std::fs::remove_dir_all(&dir)?;
        assert_eq!(abort_text.trim(), "aborted");
        assert!(outcome
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|e| e.contains("cancelled")));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_timeout_escalates_to_sigkill_on_hung_process(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_timeout")?;
        let fake_pi = dir.join("pi");
        let child_pid_file = dir.join("child.pid");
        write_exec(
            &fake_pi,
            &format!(
                r#"#!/bin/sh
trap '' TERM
/bin/sleep 30 &
echo "$!" > "{pid_file}"
wait
"#,
                pid_file = child_pid_file.display()
            ),
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": {
                "agent": "pi",
                "prompt": "hang forever",
                "cwd": dir,
                "timeout_ms": 1000
            }
        }))?;
        let id = started
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("missing turn id")?;
        let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
        let err = outcome
            .get("error")
            .and_then(Value::as_str)
            .ok_or("expected timeout error")?;
        assert!(err.contains("timed out after 1s"), "{err}");

        let pid_str = std::fs::read_to_string(&child_pid_file)?;
        let child_pid = pid_str.trim().parse::<i32>()?;
        let kill_deadline = Instant::now() + Duration::from_secs(1);
        loop {
            // SAFETY: signal 0 only probes process existence.
            let rc = unsafe { libc::kill(child_pid, 0) };
            if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                break;
            }
            if Instant::now() >= kill_deadline {
                return Err(format!("hung child pid {child_pid} survived SIGKILL").into());
            }
            thread::sleep(Duration::from_millis(10));
        }
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_auto_priority_and_four_concurrent_cap(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_auto_cap")?;
        let pi_only = dir.join("pi_only");
        let both = dir.join("both");
        std::fs::create_dir_all(&pi_only)?;
        std::fs::create_dir_all(&both)?;

        let spawn_log = dir.join("spawns.log");
        write_exec(
            &pi_only.join("pi"),
            &format!(
                r#"#!/bin/sh
echo "pi" >> "{log}"
IFS= read -r _prompt
while IFS= read -r cmd; do
  case "$cmd" in
    *'"type":"abort"'*)
      printf '{{"type":"agent_settled"}}\n'
      exit 0
      ;;
  esac
done
"#,
                log = spawn_log.display()
            ),
        )?;
        write_exec(&both.join("pi"), "#!/bin/sh\necho pi\n")?;
        write_exec(&both.join("agy"), "#!/bin/sh\necho agy_wins\n")?;

        // Auto prefers agy over pi when both are installed.
        let mut both_helpers = Helpers {
            search: Some(both.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let auto_both = both_helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "auto", "prompt": "hi", "cwd": dir, "timeout_ms": 5000 }
        }))?;
        let auto_both_id = auto_both
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("missing auto_both id")?;
        let auto_both_res = wait_for_turn(&mut both_helpers, auto_both_id, Duration::from_secs(5))?;
        assert_eq!(auto_both_res.get("agent").and_then(Value::as_str), Some("agy"));
        assert_eq!(
            auto_both_res.get("reply").and_then(Value::as_str),
            Some("agy_wins")
        );

        // When only pi is installed, auto selects pi and enforces 4-concurrent turn cap.
        let mut helpers = Helpers {
            search: Some(pi_only.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let mut ids = Vec::new();
        for i in 0..4 {
            let started = helpers.dispatch(json!({
                "op": "start",
                "turn": {
                    "agent": "auto",
                    "prompt": format!("turn-{i}"),
                    "cwd": dir,
                    "timeout_ms": 10000
                }
            }))?;
            assert_eq!(started.get("agent").and_then(Value::as_str), Some("pi"));
            ids.push(started.get("id").and_then(Value::as_u64).ok_or("missing id")?);
        }
        let fifth = helpers.dispatch(json!({
            "op": "start",
            "turn": {
                "agent": "pi",
                "prompt": "turn-5",
                "cwd": dir,
                "timeout_ms": 10000
            }
        }));
        assert!(fifth.is_err(), "5th concurrent turn must be rejected");

        // Wait until all 4 spawned, then cancel them cleanly.
        let spawn_deadline = Instant::now() + Duration::from_secs(3);
        while std::fs::read_to_string(&spawn_log)
            .unwrap_or_default()
            .lines()
            .count()
            < 4
        {
            if Instant::now() >= spawn_deadline {
                return Err("timed out waiting for 4 spawns".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read_to_string(&spawn_log)?.lines().count(),
            4,
            "rejected 5th turn must spawn zero extra processes"
        );
        for id in ids {
            helpers.dispatch(json!({ "op": "cancel", "id": id }))?;
            let done = wait_for_turn(&mut helpers, id, Duration::from_secs(3))?;
            assert_eq!(done.get("done").and_then(Value::as_bool), Some(true));
        }
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_soak_50_turns_and_4_concurrent_zero_leak(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_soak")?;
        let fake_pi = dir.join("pi");
        let pids_file = dir.join("pids.log");
        write_exec(
            &fake_pi,
            &format!(
                r#"#!/bin/sh
echo "$$" >> "{pids}"
IFS= read -r _prompt
printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"ok"}}]}}}}\n'
printf '{{"type":"agent_settled"}}\n'
IFS= read -r _stats
printf '{{"type":"response","command":"get_session_stats","success":true,"data":{{"tokens":{{"total":7}},"cost":0.001,"contextUsage":{{"percent":0.5}}}}}}\n'
"#,
                pids = pids_file.display()
            ),
        )?;
        let count_fds = || -> usize {
            std::fs::read_dir("/dev/fd")
                .map(|entries| entries.count())
                .unwrap_or(0)
        };
        let fds_before = count_fds();
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };

        // 50 sequential turns.
        for i in 0..50 {
            let started = helpers.dispatch(json!({
                "op": "start",
                "turn": {
                    "agent": "pi",
                    "prompt": format!("seq-{i}"),
                    "cwd": dir,
                    "timeout_ms": 5000
                }
            }))?;
            let id = started.get("id").and_then(Value::as_u64).ok_or("missing id")?;
            let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
            assert_eq!(outcome.get("reply").and_then(Value::as_str), Some("ok"));
            assert_eq!(
                outcome
                    .get("usage")
                    .and_then(|u| u.get("tokens"))
                    .and_then(Value::as_u64),
                Some(7)
            );
        }

        // 4 concurrent waves (12 more turns).
        for wave in 0..3 {
            let mut ids = Vec::new();
            for slot in 0..4 {
                let started = helpers.dispatch(json!({
                    "op": "start",
                    "turn": {
                        "agent": "pi",
                        "prompt": format!("wave-{wave}-{slot}"),
                        "cwd": dir,
                        "timeout_ms": 5000
                    }
                }))?;
                ids.push(started.get("id").and_then(Value::as_u64).ok_or("missing id")?);
            }
            for id in ids {
                let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
                assert_eq!(outcome.get("reply").and_then(Value::as_str), Some("ok"));
            }
        }
        drop(helpers);

        // Verify all 62 spawned children are reaped (0 zombies / 0 live processes).
        let pids_raw = std::fs::read_to_string(&pids_file)?;
        let pids: Vec<i32> = pids_raw
            .lines()
            .filter_map(|l| l.trim().parse::<i32>().ok())
            .collect();
        assert_eq!(pids.len(), 62);
        for pid in pids {
            // SAFETY: signal 0 only checks process existence.
            let rc = unsafe { libc::kill(pid, 0) };
            assert!(
                rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH),
                "leaked pi child pid {pid}"
            );
        }

        // Verify no FD leak (62 * 3 pipes = 186 FDs if leaked).
        let fds_after = count_fds();
        if fds_before > 0 {
            assert!(
                fds_after <= fds_before + 16,
                "possible FD leak: before={fds_before} after={fds_after}"
            );
        }
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_fuzz_malformed_jsonl_and_oversized_frame_flood(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_fuzz")?;

        // Subtest A: Malformed JSONL + unknown events interleaved with valid response.
        let malformed_dir = dir.join("malformed");
        std::fs::create_dir_all(&malformed_dir)?;
        write_exec(
            &malformed_dir.join("pi"),
            r#"#!/bin/sh
IFS= read -r _prompt
printf '{{{not-json\n'
printf 'plain debug noise\n'
printf '{"no_type_field":123}\n'
printf '{"type":"future_unknown_event","payload":[1,2,3]}\n'
printf '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"survived fuzz"}]}}\n'
printf '{"type":"agent_settled"}\n'
IFS= read -r _stats
printf 'corrupt stats line\n'
"#,
        )?;
        let mut malformed_helpers = Helpers {
            search: Some(malformed_dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = malformed_helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "pi", "prompt": "fuzz", "cwd": dir, "timeout_ms": 5000 }
        }))?;
        let id = started.get("id").and_then(Value::as_u64).ok_or("missing id")?;
        let outcome = wait_for_turn(&mut malformed_helpers, id, Duration::from_secs(5))?;
        assert_eq!(
            outcome.get("reply").and_then(Value::as_str),
            Some("survived fuzz")
        );
        assert!(outcome.get("usage").is_none());

        // Subtest B: >1 MiB single-line flood fails fast without unbounded allocation.
        let flood_dir = dir.join("flood");
        std::fs::create_dir_all(&flood_dir)?;
        write_exec(
            &flood_dir.join("pi"),
            r#"#!/bin/sh
IFS= read -r _prompt
dd if=/dev/zero bs=65536 count=24 2>/dev/null | tr '\0' 'A'
printf '\n'
"#,
        )?;
        let mut flood_helpers = Helpers {
            search: Some(flood_dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = flood_helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "pi", "prompt": "flood", "cwd": dir, "timeout_ms": 5000 }
        }))?;
        let id = started.get("id").and_then(Value::as_u64).ok_or("missing id")?;
        let outcome = wait_for_turn(&mut flood_helpers, id, Duration::from_secs(5))?;
        let err = outcome
            .get("error")
            .and_then(Value::as_str)
            .ok_or("expected oversized frame error")?;
        assert!(err.contains("exceeded"), "{err}");

        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_497_fetch_session_stats_drains_stdout_after_fast_child_exit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                concat!(
                    "exec 3<&0; cat <&3 3<&- >/dev/null 2>&1 & ",
                    r#"printf '{"type":"response","command":"get_session_stats","success":true,"data":{"tokens":{"total":42},"cost":0.01,"contextUsage":{"percent":2.5}}}\n'; "#,
                    "exit 0",
                ),
            ])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut session = PiRpcSession::spawn(&mut command)?;
        let exit_deadline = Instant::now() + Duration::from_secs(3);
        while session.guard.try_wait()?.is_none() {
            if Instant::now() >= exit_deadline {
                return Err("child did not exit before fetch_session_stats".into());
            }
            thread::sleep(Duration::from_millis(5));
        }

        let stop = AtomicBool::new(false);
        session.fetch_session_stats(&stop);
        drop(session.stdin.take());

        assert!(session.parser.stats_received);
        assert_eq!(
            session.parser.usage,
            Some(HelperUsage {
                tokens: Some(42),
                cost: Some(0.01),
                context_pct: Some(2.5),
            })
        );
        Ok(())
    }
}
