//! Non-blocking Control owner for bounded helper turns. Only the agent kind crosses
//! Control. The host resolves the binary and constructs argv without a shell.
use crate::PtydError;
use owo_ctl::helper::{
    build_helper_agent_argv, find_executable_in_path, format_helper_agent_prompt,
    HelperAgentKind as Kind, HelperAgentRequest,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{
    collections::VecDeque,
    ffi::OsString,
    io::{self, Read},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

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
    worker: Option<thread::JoinHandle<Result<String, String>>>,
    outcome: Option<Result<String, String>>,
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
            Some(Ok(text)) => {
                response.insert("reply".into(), json!(text));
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
        let (agent, bin) = [Kind::Agy, Kind::Claude, Kind::Codex]
            .into_iter()
            .filter(|k| turn.agent == "auto" || k.program() == turn.agent)
            .find_map(|k| find_executable_in_path(k.program(), search.as_deref()).map(|p| (k, p)))
            .ok_or_else(|| {
                PtydError::InvalidParams(
                    "No matching helper CLI. Install agy, claude or codex on the PTY host.".into(),
                )
            })?;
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
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                run(&mut command, timeout, &stop).map_err(|e| format!("{label} {e}"))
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
    #[cfg(unix)]
    #[test]
    fn ticket_189_cli_subprocess_handles_reply_error_and_timeout(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir =
            std::env::temp_dir().join(format!("owo_ptyd_189_subproc_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;

        let ok_script = dir.join("fake_ok");
        std::fs::write(&ok_script, "#!/bin/sh\necho \"hello from fake agent\"\n")?;
        std::fs::set_permissions(&ok_script, std::fs::Permissions::from_mode(0o755))?;
        let reply = fixture(&ok_script, Duration::from_secs(5))?;
        assert_eq!(reply, "hello from fake agent");

        let err_script = dir.join("fake_err");
        std::fs::write(&err_script, "#!/bin/sh\necho \"boom detail\" >&2\nexit 2\n")?;
        std::fs::set_permissions(&err_script, std::fs::Permissions::from_mode(0o755))?;
        let err = fixture(&err_script, Duration::from_secs(5))
            .err()
            .ok_or("expected non-zero exit error")?;
        assert!(err.contains("exited (2)"));
        assert!(err.contains("boom detail"));

        let slow_script = dir.join("fake_slow");
        std::fs::write(&slow_script, "#!/bin/sh\nsleep 5\n")?;
        std::fs::set_permissions(&slow_script, std::fs::Permissions::from_mode(0o755))?;
        let timeout_err = fixture(&slow_script, Duration::from_secs(1))
            .err()
            .ok_or("expected timeout error")?;
        assert!(timeout_err.contains("timed out after 1s"));

        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
