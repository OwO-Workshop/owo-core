//! Real macOS POSIX PTY host (`posix_openpt` + `TIOCPTYGNAME` + `setsid` + `TIOCSCTTY`),
//! per-session bounded `4 MiB` / `5,000`-line [`ScrollbackRing`], non-blocking bounded
//! master writes, automatic zombie reaping, and bidirectional `stream.open` VT100
//! `socketpair` viewer fan-out that survives `OwO Mux` and `owod` restarts.

use std::ffi::CStr;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use owo_ctl::{set_fd_cloexec, set_nosigpipe, wait_ready, ErrorCode, PollInterest};

use crate::agent_profile::probe_foreground_process_name;
use crate::ring::{
    redact_log_chunk, ScrollbackRing, DEFAULT_MAX_RING_BYTES, DEFAULT_MAX_RING_LINES,
};

/// Bounded per-viewer outbound chunk queue so a stalled viewer never blocks PTY output.
const VIEWER_QUEUE_CAPACITY: usize = 256;

/// Bounded `pty_in`/`pty_out` log capture queue capacity (`try_send`, never blocks PTY I/O).
pub const DEFAULT_PTY_LOG_QUEUE_CAPACITY: usize = 256;

/// Hard byte cap per emitted `pty_in`/`pty_out` log chunk message so `log.emit` frames stay small.
pub const MAX_PTY_LOG_CHUNK_BYTES: usize = 16 * 1024;

/// PTY master read buffer size (`16 KiB`).
const PTY_READ_BUF_BYTES: usize = 16 * 1024;

/// Bounded deadline for writing input bytes to a PTY master descriptor so a stalled child
/// can never deadlock `master_writer` or the `owo-ptyd` control loop.
const PTY_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// PTY error type mapping cleanly to `owo-ctl` [`ErrorCode`].
#[derive(Debug)]
#[non_exhaustive]
pub enum PtyError {
    InvalidParams(String),
    Io { context: String, source: io::Error },
    Exited(String),
    LockPoisoned,
}

impl PtyError {
    /// Maps this error to a canonical `owo-ctl` [`ErrorCode`].
    #[must_use]
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidParams(_) => ErrorCode::InvalidParams,
            Self::Exited(_) => ErrorCode::Unavailable,
            Self::Io { source, .. } if source.kind() == io::ErrorKind::TimedOut => {
                ErrorCode::Timeout
            }
            Self::Io { .. } | Self::LockPoisoned => ErrorCode::InternalError,
        }
    }

    fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}

impl fmt::Display for PtyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidParams(msg) => write!(f, "invalid PTY params: {msg}"),
            Self::Io { context, source } => write!(f, "PTY I/O error ({context}): {source}"),
            Self::Exited(msg) => write!(f, "PTY session exited: {msg}"),
            Self::LockPoisoned => write!(f, "PTY internal lock poisoned"),
        }
    }
}

impl std::error::Error for PtyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Configuration for spawning a live POSIX PTY child process.
#[derive(Debug, Clone)]
pub struct PtySpawnConfig {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
    pub max_ring_bytes: usize,
    pub max_ring_lines: usize,
    pub initial_scrollback: Vec<u8>,
}

impl Default for PtySpawnConfig {
    fn default() -> Self {
        Self {
            program: "/bin/sh".to_owned(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
            max_ring_bytes: DEFAULT_MAX_RING_BYTES,
            max_ring_lines: DEFAULT_MAX_RING_LINES,
            initial_scrollback: Vec::new(),
        }
    }
}

/// Direction of captured PTY I/O mapped to `owod` `log.emit` `kind` (`pty_in` / `pty_out`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtyLogDirection {
    PtyIn,
    PtyOut,
}

impl PtyLogDirection {
    /// Canonical `owod` `LogKind` wire string.
    #[must_use]
    pub const fn as_log_kind(self) -> &'static str {
        match self {
            Self::PtyIn => "pty_in",
            Self::PtyOut => "pty_out",
        }
    }
}

/// Edge-scrubbed PTY I/O chunk queued for non-blocking `owod` `log.emit` delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyLogChunk {
    pub session_id: String,
    pub direction: PtyLogDirection,
    pub message: String,
}

/// Snapshot of live PTY metrics (scrollback bounds, attached viewers, dropped log count).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtyMetrics {
    pub child_pid: u32,
    pub alive: bool,
    pub cols: u16,
    pub rows: u16,
    pub ring_bytes: usize,
    pub ring_lines: usize,
    pub evicted_bytes: u64,
    pub evicted_lines: u64,
    pub attached_viewers: usize,
    pub dropped_log_chunks: u64,
}

struct ViewerChannel {
    id: u64,
    tx: SyncSender<Vec<u8>>,
}

struct PtyLogSink {
    session_id: String,
    tx: Option<SyncSender<PtyLogChunk>>,
    dropped: Arc<AtomicU64>,
}

impl PtyLogSink {
    fn emit(&self, direction: PtyLogDirection, raw_bytes: &[u8]) {
        enqueue_pty_log(
            self.tx.as_ref(),
            &self.dropped,
            &self.session_id,
            direction,
            raw_bytes,
        );
    }
}

struct OutputState {
    ring: ScrollbackRing,
    viewers: Vec<ViewerChannel>,
}

struct ViewerPumpHandles {
    out_thread: JoinHandle<()>,
    in_thread: JoinHandle<()>,
}

/// Live POSIX PTY session owning a detached child process (`setsid`), bounded scrollback ring,
/// and zero or more attached `stream.open` `socketpair` viewers.
pub struct LivePtySession {
    session_id: String,
    child_pid: u32,
    child: Arc<Mutex<Child>>,
    master_writer: Arc<Mutex<OwnedFd>>,
    output: Arc<Mutex<OutputState>>,
    alive: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    size: Mutex<(u16, u16)>,
    next_viewer_id: AtomicU64,
    viewer_threads: Mutex<Vec<ViewerPumpHandles>>,
    log_tx: Option<SyncSender<PtyLogChunk>>,
    dropped_log_chunks: Arc<AtomicU64>,
    reader_thread: Option<JoinHandle<()>>,
}

impl LivePtySession {
    /// Spawns a new real POSIX PTY child process in its own session (`setsid`) with
    /// `FD_CLOEXEC` + `O_NONBLOCK` master descriptors and a background reader feeding
    /// [`ScrollbackRing`].
    pub fn spawn(session_id: impl Into<String>, config: &PtySpawnConfig) -> Result<Self, PtyError> {
        Self::spawn_with_log_sink(session_id, config, None)
    }

    /// Spawns a new real POSIX PTY child process and optionally streams edge-scrubbed
    /// `pty_in` / `pty_out` chunks to a bounded non-blocking [`SyncSender<PtyLogChunk>`].
    pub fn spawn_with_log_sink(
        session_id: impl Into<String>,
        config: &PtySpawnConfig,
        log_tx: Option<SyncSender<PtyLogChunk>>,
    ) -> Result<Self, PtyError> {
        let session_id = session_id.into();
        if config.program.trim().is_empty() {
            return Err(PtyError::InvalidParams(
                "PTY program must not be empty".into(),
            ));
        }
        let cols = config.cols.max(1);
        let rows = config.rows.max(1);

        let (master_fd, slave_fd) = open_pty_pair(cols, rows)?;
        let master_read_fd = dup_fd_cloexec(master_fd.as_raw_fd())?;

        let mut cmd = Command::new(&config.program);
        cmd.args(&config.args);
        if let Some(ref cwd) = config.cwd {
            cmd.current_dir(cwd);
        }
        cmd.env("TERM", "xterm-256color");
        for (k, v) in &config.env {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let slave_raw = slave_fd.as_raw_fd();
        // SAFETY: `pre_exec` executes only async-signal-safe POSIX syscalls (`signal`, `setsid`,
        // `ioctl`, `dup2`, `fcntl`, `close`) between `fork` and `exec`.
        unsafe {
            cmd.pre_exec(move || {
                // Restore default signal dispositions so children never inherit `SIGHUP = SIG_IGN`.
                let _ = libc::signal(libc::SIGHUP, libc::SIG_DFL);
                let _ = libc::signal(libc::SIGINT, libc::SIG_DFL);
                let _ = libc::signal(libc::SIGTERM, libc::SIG_DFL);
                let _ = libc::signal(libc::SIGPIPE, libc::SIG_DFL);

                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(
                    slave_raw,
                    libc::TIOCSCTTY as libc::c_ulong,
                    0 as libc::c_int,
                ) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                for target_fd in 0..=2 {
                    if slave_raw == target_fd {
                        // `dup2(fd, fd)` is a no-op that preserves `O_CLOEXEC`; clear it explicitly.
                        if libc::fcntl(target_fd, libc::F_SETFD, 0) < 0 {
                            return Err(io::Error::last_os_error());
                        }
                    } else if libc::dup2(slave_raw, target_fd) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if slave_raw > 2 {
                    let _ = libc::close(slave_raw);
                }
                Ok(())
            });
        }

        let child = cmd
            .spawn()
            .map_err(|err| PtyError::io(format!("spawn PTY '{}'", config.program), err))?;
        let child_pid = child.id();

        // Close parent's copy of the slave PTY so child exit produces prompt EOF on master.
        drop(slave_fd);

        let mut ring = ScrollbackRing::new(config.max_ring_bytes, config.max_ring_lines);
        if !config.initial_scrollback.is_empty() {
            ring.push(&config.initial_scrollback);
        }

        let child_arc = Arc::new(Mutex::new(child));
        let master_writer = Arc::new(Mutex::new(master_fd));
        let output = Arc::new(Mutex::new(OutputState {
            ring,
            viewers: Vec::new(),
        }));
        let alive = Arc::new(AtomicBool::new(true));
        let shutdown = Arc::new(AtomicBool::new(false));
        let dropped_log_chunks = Arc::new(AtomicU64::new(0));

        let output_clone = Arc::clone(&output);
        let child_clone = Arc::clone(&child_arc);
        let alive_clone = Arc::clone(&alive);
        let shutdown_clone = Arc::clone(&shutdown);
        let reader_sink = PtyLogSink {
            session_id: session_id.clone(),
            tx: log_tx.clone(),
            dropped: Arc::clone(&dropped_log_chunks),
        };
        let reader_name = format!("ptyd-read-{child_pid}");
        let reader_thread = match thread::Builder::new().name(reader_name).spawn(move || {
            pty_reader_loop(
                master_read_fd,
                output_clone,
                child_clone,
                alive_clone,
                shutdown_clone,
                reader_sink,
            );
        }) {
            Ok(h) => h,
            Err(err) => {
                if let Ok(mut ch) = child_arc.lock() {
                    if let Err(err) = ch.kill() {
                        eprintln!("ptyd: cannot stop child after reader setup failure: {err}");
                    }
                    drop(ch);
                    reap_after_kill(&child_arc);
                }
                return Err(PtyError::io("spawn PTY reader thread", err));
            }
        };

        Ok(Self {
            session_id,
            child_pid,
            child: child_arc,
            master_writer,
            output,
            alive,
            shutdown,
            size: Mutex::new((cols, rows)),
            next_viewer_id: AtomicU64::new(1),
            viewer_threads: Mutex::new(Vec::new()),
            log_tx,
            dropped_log_chunks,
            reader_thread: Some(reader_thread),
        })
    }

    /// Session identifier owning this PTY.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// OS PID of the spawned child process.
    #[must_use]
    pub const fn child_pid(&self) -> u32 {
        self.child_pid
    }

    /// Returns `true` if the child process has not yet exited and reaps exited children promptly.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        if self.shutdown.load(Ordering::Acquire) {
            return false;
        }
        if let Ok(mut child) = self.child.lock() {
            if let Ok(Some(_status)) = child.try_wait() {
                self.alive.store(false, Ordering::Release);
                return false;
            }
        }
        self.alive.load(Ordering::Acquire)
    }

    /// Probes the current foreground process name on this PTY master descriptor (`tcgetpgrp`).
    #[must_use]
    pub fn foreground_process_name(&self) -> Option<String> {
        if !self.is_alive() {
            return None;
        }
        let guard = self.master_writer.lock().ok()?;
        probe_foreground_process_name(guard.as_raw_fd())
    }

    /// Writes raw input bytes to the non-blocking PTY master descriptor with a bounded timeout,
    /// and queues an edge-scrubbed `pty_in` log chunk without blocking PTY I/O.
    pub fn write_input(&self, bytes: &[u8]) -> Result<usize, PtyError> {
        if bytes.is_empty() {
            return Ok(0);
        }
        if !self.is_alive() {
            return Err(PtyError::Exited(self.session_id.clone()));
        }
        let guard = self
            .master_writer
            .lock()
            .map_err(|_| PtyError::LockPoisoned)?;
        write_all_fd_timeout(guard.as_raw_fd(), bytes, PTY_WRITE_TIMEOUT)?;
        drop(guard);
        enqueue_pty_log(
            self.log_tx.as_ref(),
            &self.dropped_log_chunks,
            &self.session_id,
            PtyLogDirection::PtyIn,
            bytes,
        );
        Ok(bytes.len())
    }

    /// Updates the PTY terminal window size via `ioctl(TIOCSWINSZ)`.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), PtyError> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let guard = self
            .master_writer
            .lock()
            .map_err(|_| PtyError::LockPoisoned)?;
        apply_winsize(guard.as_raw_fd(), cols, rows)?;
        if let Ok(mut sz) = self.size.lock() {
            *sz = (cols, rows);
        }
        Ok(())
    }

    /// Returns a contiguous snapshot of the bounded scrollback ring.
    pub fn scrollback_snapshot(&self) -> Result<Vec<u8>, PtyError> {
        let guard = self.output.lock().map_err(|_| PtyError::LockPoisoned)?;
        Ok(guard.ring.snapshot_bytes())
    }

    /// Returns the trailing `max_lines` logical lines of scrollback.
    pub fn scrollback_tail(&self, max_lines: usize) -> Result<Vec<u8>, PtyError> {
        let guard = self.output.lock().map_err(|_| PtyError::LockPoisoned)?;
        Ok(guard.ring.tail_lines(max_lines))
    }

    /// Returns current PTY metrics (scrollback usage, evictions, attached viewers, liveness).
    pub fn metrics(&self) -> Result<PtyMetrics, PtyError> {
        let (cols, rows) = self.size.lock().map_or((80, 24), |g| *g);
        let alive = self.is_alive();
        let out = self.output.lock().map_err(|_| PtyError::LockPoisoned)?;
        Ok(PtyMetrics {
            child_pid: self.child_pid,
            alive,
            cols,
            rows,
            ring_bytes: out.ring.len_bytes(),
            ring_lines: out.ring.len_lines(),
            evicted_bytes: out.ring.evicted_bytes(),
            evicted_lines: out.ring.evicted_lines(),
            attached_viewers: out.viewers.len(),
            dropped_log_chunks: self.dropped_log_chunks.load(Ordering::Acquire),
        })
    }

    /// Attaches a `stream.open` `socketpair` FD directly to this live PTY for bidirectional
    /// raw VT100 I/O, optionally replaying the retained scrollback ring first.
    ///
    /// Disconnecting the viewer closes only this `socketpair` and leaves the PTY + scrollback
    /// ring completely intact.
    pub fn attach_stream(
        &self,
        stream_fd: OwnedFd,
        replay_scrollback: bool,
    ) -> Result<u64, PtyError> {
        set_fd_cloexec(stream_fd.as_raw_fd())
            .map_err(|err| PtyError::InvalidParams(format!("set FD_CLOEXEC on stream: {err}")))?;
        let _ = set_nosigpipe(stream_fd.as_raw_fd());

        let viewer_reader = UnixStream::from(stream_fd);
        let mut viewer_writer = viewer_reader
            .try_clone()
            .map_err(|err| PtyError::io("clone stream socketpair fd", err))?;
        let _ = viewer_writer.set_write_timeout(Some(Duration::from_secs(2)));

        let viewer_id = self.next_viewer_id.fetch_add(1, Ordering::AcqRel);
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(VIEWER_QUEUE_CAPACITY);

        let initial_snapshot = {
            let mut guard = self.output.lock().map_err(|_| PtyError::LockPoisoned)?;
            let snap = if replay_scrollback {
                guard.ring.snapshot_bytes()
            } else {
                Vec::new()
            };
            guard.viewers.push(ViewerChannel { id: viewer_id, tx });
            snap
        };

        let output_for_out = Arc::clone(&self.output);
        let out_thread = match thread::Builder::new()
            .name(format!("ptyd-vout-{viewer_id}"))
            .spawn(move || {
                let mut write_failed = false;
                if !initial_snapshot.is_empty()
                    && viewer_writer.write_all(&initial_snapshot).is_err()
                {
                    write_failed = true;
                }
                if !write_failed {
                    while let Ok(chunk) = rx.recv() {
                        if viewer_writer.write_all(&chunk).is_err() {
                            write_failed = true;
                            break;
                        }
                    }
                }
                if write_failed {
                    // Wake the paired inbound reader thread so stalled viewers never leak threads/FDs.
                    shutdown_fd_both(viewer_writer.as_raw_fd());
                }
                remove_viewer(&output_for_out, viewer_id);
            }) {
            Ok(h) => h,
            Err(err) => {
                remove_viewer(&self.output, viewer_id);
                return Err(PtyError::io("spawn viewer outbound thread", err));
            }
        };

        let master_for_in = Arc::clone(&self.master_writer);
        let shutdown_for_in = Arc::clone(&self.shutdown);
        let alive_for_in = Arc::clone(&self.alive);
        let output_for_in = Arc::clone(&self.output);
        let viewer_sink = PtyLogSink {
            session_id: self.session_id.clone(),
            tx: self.log_tx.clone(),
            dropped: Arc::clone(&self.dropped_log_chunks),
        };
        let in_thread = match thread::Builder::new()
            .name(format!("ptyd-vin-{viewer_id}"))
            .spawn(move || {
                viewer_input_loop(
                    viewer_reader,
                    master_for_in,
                    shutdown_for_in,
                    alive_for_in,
                    viewer_sink,
                );
                remove_viewer(&output_for_in, viewer_id);
            }) {
            Ok(h) => h,
            Err(err) => {
                remove_viewer(&self.output, viewer_id);
                let _ = out_thread.join();
                return Err(PtyError::io("spawn viewer inbound thread", err));
            }
        };

        if let Ok(mut list) = self.viewer_threads.lock() {
            list.retain(|h| !h.out_thread.is_finished() || !h.in_thread.is_finished());
            list.push(ViewerPumpHandles {
                out_thread,
                in_thread,
            });
        }

        Ok(viewer_id)
    }

    /// Cleanly terminates the PTY process group and joins I/O threads.
    pub fn terminate(&mut self) {
        if self.shutdown.swap(true, Ordering::AcqRel) {
            return;
        }
        self.alive.store(false, Ordering::Release);

        // Drop all viewer outbound channels so outbound writer threads exit immediately.
        if let Ok(mut guard) = self.output.lock() {
            guard.viewers.clear();
        }

        let mut escalated = false;
        if let Ok(mut child) = self.child.lock() {
            if matches!(child.try_wait(), Ok(None)) {
                let pgrp = i32::try_from(child.id()).ok().filter(|&pid| pid > 1);
                if let Some(pid_i32) = pgrp {
                    // SAFETY: `pid_i32 > 1` is our detached child process group leader (`setsid`).
                    unsafe {
                        let _ = libc::kill(-pid_i32, libc::SIGTERM);
                    }
                }
                for _ in 0..10 {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                if matches!(child.try_wait(), Ok(None)) {
                    if let Some(pid_i32) = pgrp {
                        // SAFETY: `pid_i32 > 1` is our detached child process group leader.
                        unsafe {
                            let _ = libc::kill(-pid_i32, libc::SIGKILL);
                        }
                    }
                    if let Err(err) = child.kill() {
                        eprintln!("ptyd: cannot stop child {}: {err}", self.child_pid);
                    }
                    escalated = true;
                }
            }
        }

        if let Some(handle) = self.reader_thread.take() {
            if handle.join().is_err() {
                eprintln!("ptyd: reader failed during shutdown");
            }
        }
        // Only hand off the wait after the reader has released the master and child lock.
        if escalated {
            reap_after_kill(&self.child);
        }

        let handles: Vec<ViewerPumpHandles> = self
            .viewer_threads
            .lock()
            .map(|mut list| list.drain(..).collect())
            .unwrap_or_default();
        for h in handles {
            let _ = h.out_thread.join();
            let _ = h.in_thread.join();
        }
    }
}

impl Drop for LivePtySession {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn shutdown_fd_both(fd: RawFd) {
    // SAFETY: `shutdown(fd, SHUT_RDWR)` on an open Unix domain socket is safe and avoids `std::net`.
    unsafe {
        let _ = libc::shutdown(fd, libc::SHUT_RDWR);
    }
}

fn remove_viewer(output: &Arc<Mutex<OutputState>>, viewer_id: u64) {
    if let Ok(mut guard) = output.lock() {
        guard.viewers.retain(|v| v.id != viewer_id);
    }
}

fn enqueue_pty_log(
    log_tx: Option<&SyncSender<PtyLogChunk>>,
    dropped_counter: &AtomicU64,
    session_id: &str,
    direction: PtyLogDirection,
    raw_bytes: &[u8],
) {
    let Some(tx) = log_tx else {
        return;
    };
    let mut message = redact_log_chunk(raw_bytes);
    if message.is_empty() {
        return;
    }
    if message.len() > MAX_PTY_LOG_CHUNK_BYTES {
        let mut end = MAX_PTY_LOG_CHUNK_BYTES;
        while end > 0 && !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
    }
    let chunk = PtyLogChunk {
        session_id: session_id.to_owned(),
        direction,
        message,
    };
    if tx.try_send(chunk).is_err() {
        dropped_counter.fetch_add(1, Ordering::Relaxed);
    }
}

fn pty_reader_loop(
    master_read_fd: OwnedFd,
    output: Arc<Mutex<OutputState>>,
    child: Arc<Mutex<Child>>,
    alive: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    log_sink: PtyLogSink,
) {
    let mut buf = [0u8; PTY_READ_BUF_BYTES];
    let raw_fd = master_read_fd.as_raw_fd();

    while !shutdown.load(Ordering::Acquire) {
        match wait_ready(raw_fd, PollInterest::Readable, Duration::from_millis(50)) {
            Ok(ready) if ready.readable || ready.hangup => {}
            Ok(_) => continue,
            Err(_) => break,
        }

        // SAFETY: `raw_fd` is owned by `master_read_fd` and `buf` is valid writable memory.
        let n = unsafe { libc::read(raw_fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n > 0 {
            let chunk = &buf[..(n as usize)];
            if let Ok(mut guard) = output.lock() {
                guard.ring.push(chunk);
                guard
                    .viewers
                    .retain(|viewer| match viewer.tx.try_send(chunk.to_vec()) {
                        Ok(()) => true,
                        Err(TrySendError::Full(_)) => true,
                        Err(TrySendError::Disconnected(_)) => false,
                    });
            }
            log_sink.emit(PtyLogDirection::PtyOut, chunk);
        } else if n == 0 {
            break;
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted || err.kind() == io::ErrorKind::WouldBlock {
                continue;
            }
            // Darwin & Linux return `EIO` when the slave side of a PTY closes.
            break;
        }
    }

    alive.store(false, Ordering::Release);
    // Reap naturally exited children immediately so no `<defunct>` zombies accumulate.
    if let Ok(mut ch) = child.lock() {
        let _ = ch.try_wait();
    }
    if let Ok(mut guard) = output.lock() {
        guard.viewers.clear();
    }
}

fn viewer_input_loop(
    mut viewer_reader: UnixStream,
    master_writer: Arc<Mutex<OwnedFd>>,
    shutdown: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    log_sink: PtyLogSink,
) {
    let mut buf = [0u8; 4096];
    let raw_fd = viewer_reader.as_raw_fd();

    while !shutdown.load(Ordering::Acquire) && alive.load(Ordering::Acquire) {
        match wait_ready(raw_fd, PollInterest::Readable, Duration::from_millis(50)) {
            Ok(ready) if ready.readable || ready.hangup => {}
            Ok(_) => continue,
            Err(_) => break,
        }

        match viewer_reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let write_res = {
                    let Ok(guard) = master_writer.lock() else {
                        break;
                    };
                    write_all_fd_timeout(guard.as_raw_fd(), &buf[..n], PTY_WRITE_TIMEOUT)
                };
                if write_res.is_err() {
                    break;
                }
                log_sink.emit(PtyLogDirection::PtyIn, &buf[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(_) => break,
        }
    }
}

fn write_all_fd_timeout(fd: RawFd, mut data: &[u8], timeout: Duration) -> Result<(), PtyError> {
    let deadline = Instant::now() + timeout;
    while !data.is_empty() {
        // SAFETY: `fd` is a valid non-blocking PTY master descriptor and `data` is readable.
        let written = unsafe { libc::write(fd, data.as_ptr().cast::<libc::c_void>(), data.len()) };
        if written > 0 {
            data = &data[(written as usize)..];
        } else if written == 0 {
            return Err(PtyError::io(
                "write PTY master",
                io::Error::new(io::ErrorKind::WriteZero, "zero-byte write to PTY master"),
            ));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                let now = Instant::now();
                if now >= deadline {
                    return Err(PtyError::io(
                        "write PTY master",
                        io::Error::new(
                            io::ErrorKind::TimedOut,
                            "PTY master write timed out (child stopped draining stdin)",
                        ),
                    ));
                }
                let rem = deadline
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(100));
                let ready = wait_ready(fd, PollInterest::Writable, rem).map_err(|e| {
                    PtyError::io("poll PTY master writable", io::Error::other(e.to_string()))
                })?;
                if ready.hangup {
                    return Err(PtyError::Exited("PTY master hangup during write".into()));
                }
                continue;
            }
            return Err(PtyError::io("write PTY master", err));
        }
    }
    Ok(())
}

fn set_fd_nonblocking(fd: RawFd) -> Result<(), PtyError> {
    // SAFETY: `F_GETFL` takes no variadic argument.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(PtyError::io("fcntl(F_GETFL)", io::Error::last_os_error()));
    }
    // SAFETY: `F_SETFL` sets `O_NONBLOCK` on the open descriptor.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(PtyError::io(
            "fcntl(F_SETFL, O_NONBLOCK)",
            io::Error::last_os_error(),
        ));
    }
    Ok(())
}

fn dup_fd_cloexec(fd: RawFd) -> Result<OwnedFd, PtyError> {
    // SAFETY: `F_DUPFD_CLOEXEC` duplicates an open descriptor with `FD_CLOEXEC` atomically.
    let raw = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if raw < 0 {
        return Err(PtyError::io(
            "fcntl(F_DUPFD_CLOEXEC)",
            io::Error::last_os_error(),
        ));
    }
    // SAFETY: `raw` is a fresh non-negative descriptor owned by the caller.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn apply_winsize(master_fd: RawFd, cols: u16, rows: u16) -> Result<(), PtyError> {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `ws` is a valid initialized `libc::winsize` passed to `TIOCSWINSZ`.
    let rc = unsafe { libc::ioctl(master_fd, libc::TIOCSWINSZ, &ws) };
    if rc != 0 {
        return Err(PtyError::io(
            "ioctl(TIOCSWINSZ)",
            io::Error::last_os_error(),
        ));
    }
    Ok(())
}

/// Allocates a POSIX PTY `(master, slave)` pair with `FD_CLOEXEC`, `O_NONBLOCK` on master,
/// and initial window size.
fn open_pty_pair(cols: u16, rows: u16) -> Result<(OwnedFd, OwnedFd), PtyError> {
    // SAFETY: `posix_openpt` opens a fresh pseudoterminal master device.
    let master_raw = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    if master_raw < 0 {
        return Err(PtyError::io("posix_openpt", io::Error::last_os_error()));
    }
    // SAFETY: `master_raw` is a freshly opened valid descriptor.
    let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
    set_fd_cloexec(master.as_raw_fd())
        .map_err(|err| PtyError::InvalidParams(format!("master FD_CLOEXEC: {err}")))?;
    set_fd_nonblocking(master.as_raw_fd())?;

    // SAFETY: `master` is a valid PTY master descriptor.
    if unsafe { libc::grantpt(master.as_raw_fd()) } != 0 {
        return Err(PtyError::io("grantpt", io::Error::last_os_error()));
    }
    // SAFETY: `master` is a valid PTY master descriptor.
    if unsafe { libc::unlockpt(master.as_raw_fd()) } != 0 {
        return Err(PtyError::io("unlockpt", io::Error::last_os_error()));
    }

    let slave = open_pty_slave(&master)?;
    apply_winsize(master.as_raw_fd(), cols, rows)?;
    Ok((master, slave))
}

#[cfg(target_os = "macos")]
fn open_pty_slave(master: &OwnedFd) -> Result<OwnedFd, PtyError> {
    let mut name_buf = [0 as libc::c_char; 128];
    // SAFETY: `TIOCPTYGNAME` expects a 128-byte char buffer on Darwin.
    let rc = unsafe {
        libc::ioctl(
            master.as_raw_fd(),
            libc::c_ulong::from(libc::TIOCPTYGNAME),
            name_buf.as_mut_ptr(),
        )
    };
    if rc != 0 {
        return Err(PtyError::io(
            "ioctl(TIOCPTYGNAME)",
            io::Error::last_os_error(),
        ));
    }
    name_buf[name_buf.len() - 1] = 0;
    // SAFETY: `name_buf` is guaranteed NUL-terminated above.
    let slave_cstr = unsafe { CStr::from_ptr(name_buf.as_ptr()) };
    // SAFETY: `slave_cstr` is a valid NUL-terminated device path returned by the kernel.
    let slave_raw = unsafe {
        libc::open(
            slave_cstr.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if slave_raw < 0 {
        return Err(PtyError::io("open PTY slave", io::Error::last_os_error()));
    }
    // SAFETY: `slave_raw` is a fresh valid descriptor returned by `open(2)`.
    Ok(unsafe { OwnedFd::from_raw_fd(slave_raw) })
}

#[cfg(not(target_os = "macos"))]
fn open_pty_slave(master: &OwnedFd) -> Result<OwnedFd, PtyError> {
    let mut name_buf = [0 as libc::c_char; 128];
    // SAFETY: `ptsname_r` writes a NUL-terminated slave path into `name_buf`.
    let rc = unsafe { libc::ptsname_r(master.as_raw_fd(), name_buf.as_mut_ptr(), name_buf.len()) };
    if rc != 0 {
        return Err(PtyError::io("ptsname_r", io::Error::from_raw_os_error(rc)));
    }
    name_buf[name_buf.len() - 1] = 0;
    // SAFETY: `name_buf` is guaranteed NUL-terminated above.
    let slave_cstr = unsafe { CStr::from_ptr(name_buf.as_ptr()) };
    // SAFETY: `slave_cstr` is a valid NUL-terminated device path returned by `ptsname_r`.
    let slave_raw = unsafe {
        libc::open(
            slave_cstr.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if slave_raw < 0 {
        return Err(PtyError::io("open PTY slave", io::Error::last_os_error()));
    }
    // SAFETY: `slave_raw` is a fresh valid descriptor returned by `open(2)`.
    Ok(unsafe { OwnedFd::from_raw_fd(slave_raw) })
}

// SIGKILL delivery does not guarantee that waitpid is ready. Keep the ordinary
// fast path synchronous, but never pin the PTY service waiting on a delayed exit.
fn poll_exit(child: &Mutex<Child>) -> bool {
    let deadline = Instant::now() + Duration::from_millis(100);
    let mut guard = child.lock().unwrap_or_else(|err| err.into_inner());
    loop {
        match guard.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            Ok(None) => break,
            Err(err) => {
                eprintln!("ptyd: cannot poll child {}: {err}", guard.id());
                break;
            }
        }
    }
    false
}

fn reap_after_kill(child: &Arc<Mutex<Child>>) {
    if poll_exit(child) {
        return;
    }
    let pending = Arc::clone(child);
    if let Err(err) = thread::Builder::new()
        .name("ptyd-reap".into())
        .spawn(move || {
            let mut child = pending.lock().unwrap_or_else(|err| err.into_inner());
            if let Err(err) = child.wait() {
                eprintln!("ptyd: cannot reap child {}: {err}", child.id());
            }
        })
    {
        eprintln!("ptyd: cannot start reaper: {err}. Retrying foreground poll.");
        if !poll_exit(child) {
            let pid = child.lock().unwrap_or_else(|err| err.into_inner()).id();
            eprintln!("ptyd: child {pid} still unreaped after reaper startup failure");
        }
    }
}

#[cfg(test)]
mod teardown {
    use super::*;

    #[test]
    fn shutdown_reaps_graceful_and_stubborn_children_once() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::os::unix::process::ExitStatusExt;
        for trap in ["exit 17", "", "exit 17", ""] {
            let cfg = PtySpawnConfig {
                args: vec![
                    "-c".into(),
                    format!("trap '{trap}' TERM; echo ready; while :; do read -r line; done"),
                ],
                ..Default::default()
            };
            let mut session = LivePtySession::spawn("teardown", &cfg)?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !session.scrollback_snapshot()?.starts_with(b"ready") {
                assert!(Instant::now() < deadline, "fixture unavailable");
                thread::sleep(Duration::from_millis(10));
            }
            let started = Instant::now();
            session.terminate();
            session.terminate();
            assert!(started.elapsed() < Duration::from_secs(2));
            assert!(!session.is_alive());
            let status = session
                .child
                .lock()
                .map_err(|_| "child lock")?
                .try_wait()?
                .ok_or("still running")?;
            if trap.is_empty() {
                assert_eq!(status.signal(), Some(libc::SIGKILL));
            } else {
                assert_eq!(status.code(), Some(17));
            }
        }
        Ok(())
    }

    #[test]
    fn delayed_reap_does_not_block_session_shutdown() -> Result<(), Box<dyn std::error::Error>> {
        // Model a child that stays un-waitable beyond escalation. The fixture exits on its own.
        let child = Arc::new(Mutex::new(Command::new("/bin/sleep").arg("2").spawn()?));
        let started = Instant::now();
        reap_after_kill(&child);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "reaping blocked teardown"
        );
        let deadline = started + Duration::from_secs(6);
        while Arc::strong_count(&child) > 1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(Arc::strong_count(&child), 1);
        let pid = i32::try_from(child.lock().map_err(|_| "child lock")?.id())?;
        // SAFETY: inspect only this fixture's direct child. No signal or group operation.
        let result = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(result, -1);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        Ok(())
    }
}
