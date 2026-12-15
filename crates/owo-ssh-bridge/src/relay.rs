//! Full-duplex stdio <-> `owod.sock` wire-frame relays for `owo-ssh-bridge`.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Bounded grace period to wait for remote SSH stdout EOF after the local `owod.sock`
/// closes before terminating the SSH child cleanly so the relay never hangs.
pub const DEFAULT_SSH_CHILD_EOF_GRACE: Duration = Duration::from_secs(2);

use owo_ctl::{
    is_launchd_socket_activation_peer, read_wire_frame, verify_client_peer_with_policy,
    write_wire_frame, CtlError, PeerAuthPolicy, SplitStream, VerifiedPeer, WireFrame,
};

use crate::auth::{
    build_ssh_bridge_args, connect_authenticated_owod, verify_post_launchd_peer, SshBridgeSpec,
};
use crate::engine::{BridgeActions, BridgeEngine, BridgeStats};
use crate::{BridgeConfig, BridgeError};

/// Write-side stdio sink supporting clean half-close (EOF propagation) across pipes and sockets.
pub trait StdioWriter: Write + Send {
    /// Signals write-side EOF to the remote peer when the local socket closes.
    fn shutdown_write(&mut self) {
        let _ = self.flush();
    }
}

impl StdioWriter for UnixStream {
    fn shutdown_write(&mut self) {
        let _ = self.flush();
        let _ = self.shutdown(Shutdown::Write);
    }
}

impl StdioWriter for ChildStdin {}

/// Process `STDOUT_FILENO` writer that flushes and closes FD 1 on [`StdioWriter::shutdown_write`]
/// so `ssh <host> owo bridge-stdio` delivers immediate stdout EOF to the remote SSH peer when
/// the local `owod.sock` disconnects (preventing a `stdin.read()` hang).
#[derive(Debug, Default)]
pub struct ProcessStdoutWriter {
    closed: bool,
}

impl Write for ProcessStdoutWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stdout already closed",
            ));
        }
        io::stdout().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        io::stdout().flush()
    }
}

impl StdioWriter for ProcessStdoutWriter {
    fn shutdown_write(&mut self) {
        if !self.closed {
            let _ = io::stdout().flush();
            // SAFETY: Closing `STDOUT_FILENO` once during bridge teardown propagates EOF to the
            // parent OpenSSH pipe so the peer closes stdin and exits cleanly without hanging.
            unsafe {
                libc::close(libc::STDOUT_FILENO);
            }
            self.closed = true;
        }
    }
}

/// Connects to `socket_path` with fail-closed local `audit_token_t` + `Team-ID` peer auth, then
/// runs the full-duplex stdio bridge until either side closes or encounters a protocol violation.
///
/// If the initial connection hit cold macOS `launchd` activation (`euid == 0, pid == 1`),
/// automatically enforces post-`hello` `LOCAL_PEERTOKEN` + `Team-ID` re-verification before
/// forwarding frame #1 back over stdio.
pub fn run_stdio_bridge_on_socket<R, W>(
    socket_path: &Path,
    connect_timeout: Duration,
    config: BridgeConfig,
    stdio_in: R,
    stdio_out: W,
) -> Result<BridgeStats, BridgeError>
where
    R: Read + Send,
    W: StdioWriter,
{
    config.validate()?;
    let policy = config.auth.to_peer_auth_policy()?;
    let (stream, peer) = connect_authenticated_owod(socket_path, connect_timeout, &config.auth)?;
    clear_stream_timeouts(&stream)?;
    run_stdio_bridge_internal(
        config,
        stream,
        Some((peer, policy)),
        stdio_in,
        stdio_out,
        None,
    )
}

/// Runs a full-duplex concurrent bridge between an already-authenticated local `owod.sock`
/// [`UnixStream`] and an SSH stdio pair `(stdio_in, stdio_out)`.
pub fn run_stdio_bridge<R, W>(
    config: BridgeConfig,
    local_stream: UnixStream,
    stdio_in: R,
    stdio_out: W,
) -> Result<BridgeStats, BridgeError>
where
    R: Read + Send,
    W: StdioWriter,
{
    run_stdio_bridge_internal(config, local_stream, None, stdio_in, stdio_out, None)
}

struct ChildEofWatchdog<'a> {
    child: &'a Mutex<Child>,
    grace: Duration,
    killed: &'a AtomicBool,
}

fn run_stdio_bridge_internal<R, W>(
    config: BridgeConfig,
    local_stream: UnixStream,
    launchd_check: Option<(VerifiedPeer, PeerAuthPolicy)>,
    mut stdio_in: R,
    stdio_out: W,
    child_watchdog: Option<ChildEofWatchdog<'_>>,
) -> Result<BridgeStats, BridgeError>
where
    R: Read + Send,
    W: StdioWriter,
{
    let max_frame_bytes = config.max_frame_bytes;
    let engine = Mutex::new(BridgeEngine::new(config)?);
    let split = SplitStream::split(local_stream)?;
    let mut local_reader = split.reader;
    let local_writer = Mutex::new(split.writer);
    let stdio_writer = Mutex::new(Some(stdio_out));
    let stdio_done = (Mutex::new(false), Condvar::new());

    let mut pending_launchd_policy = launchd_check.and_then(|(peer, policy)| {
        is_launchd_socket_activation_peer(peer.euid, peer.pid).then_some(policy)
    });

    let (stdio_res, local_res) = std::thread::scope(|scope| {
        let h_stdio = scope.spawn(|| -> Result<(), BridgeError> {
            let result = (|| -> Result<(), BridgeError> {
                loop {
                    let frame = match read_wire_frame_or_eof(&mut stdio_in, max_frame_bytes) {
                        Ok(Some(frame)) => frame,
                        Ok(None) => {
                            shutdown_local(&local_writer, Shutdown::Write);
                            return Ok(());
                        }
                        Err(err) => {
                            abort_both(&local_writer, &stdio_writer);
                            return Err(BridgeError::from(err));
                        }
                    };

                    let actions = {
                        let mut guard = engine
                            .lock()
                            .map_err(|_| BridgeError::Ctl(CtlError::LockPoisoned))?;
                        guard.on_from_stdio(frame)
                    };

                    match actions {
                        Ok(acts) => {
                            if let Err(err) =
                                dispatch_actions(acts, &local_writer, &stdio_writer, max_frame_bytes)
                            {
                                abort_both(&local_writer, &stdio_writer);
                                return Err(err);
                            }
                        }
                        Err(err) => {
                            abort_both(&local_writer, &stdio_writer);
                            return Err(err);
                        }
                    }
                }
            })();
            if let Ok(mut done) = stdio_done.0.lock() {
                *done = true;
                stdio_done.1.notify_all();
            }
            result
        });

        let h_local = scope.spawn(|| -> Result<(), BridgeError> {
            let result = (|| -> Result<(), BridgeError> {
                loop {
                    let frame = match read_wire_frame_or_eof(&mut local_reader, max_frame_bytes) {
                        Ok(Some(frame)) => frame,
                        Ok(None) => {
                            close_stdio_writer(&stdio_writer);
                            return Ok(());
                        }
                        Err(err) => {
                            abort_both(&local_writer, &stdio_writer);
                            return Err(BridgeError::from(err));
                        }
                    };

                    // Cold `launchd` (`uid=0, pid=1`) post-handshake re-verification: once `owod`
                    // emits frame #1 (`hello` response), verify the spawned daemon's real
                    // `LOCAL_PEERTOKEN` + `Team-ID` BEFORE forwarding anything to stdio.
                    if let Some(policy) = pending_launchd_policy.take() {
                        let refreshed =
                            match verify_client_peer_with_policy(local_reader.as_raw_fd(), &policy)
                            {
                                Ok(peer) => peer,
                                Err(err) => {
                                    abort_both(&local_writer, &stdio_writer);
                                    return Err(BridgeError::from(err));
                                }
                            };
                        if let Err(err) = verify_post_launchd_peer(&refreshed, &policy) {
                            abort_both(&local_writer, &stdio_writer);
                            return Err(err);
                        }
                    }

                    let actions = {
                        let mut guard = engine
                            .lock()
                            .map_err(|_| BridgeError::Ctl(CtlError::LockPoisoned))?;
                        guard.on_from_local(frame)
                    };

                    match actions {
                        Ok(acts) => {
                            if let Err(err) =
                                dispatch_actions(acts, &local_writer, &stdio_writer, max_frame_bytes)
                            {
                                abort_both(&local_writer, &stdio_writer);
                                return Err(err);
                            }
                        }
                        Err(err) => {
                            abort_both(&local_writer, &stdio_writer);
                            return Err(err);
                        }
                    }
                }
            })();

            // If the local socket closed or errored and remote stdout does not hit EOF within
            // `grace`, terminate the SSH child cleanly so `h_stdio` never wedges forever.
            if let Some(ref wd) = child_watchdog {
                let hung = match stdio_done.0.lock() {
                    Ok(guard) => stdio_done
                        .1
                        .wait_timeout_while(guard, wd.grace, |done| !*done)
                        .map_or(true, |(g, _)| !*g),
                    Err(_) => true,
                };
                if hung {
                    wd.killed.store(true, Ordering::Release);
                    if let Ok(mut child) = wd.child.lock() {
                        let _ = child.kill();
                    }
                }
            }
            result
        });

        let r1 = h_stdio.join().unwrap_or_else(|_| {
            Err(BridgeError::Process(
                "stdio->local relay thread terminated abnormally".into(),
            ))
        });
        let r2 = h_local.join().unwrap_or_else(|_| {
            Err(BridgeError::Process(
                "local->stdio relay thread terminated abnormally".into(),
            ))
        });
        (r1, r2)
    });

    // Preserve the primary protocol error rather than letting a teardown-induced BrokenPipe mask it.
    match (stdio_res, local_res) {
        (Ok(()), Ok(())) => {}
        (Err(e1), Ok(())) => return Err(e1),
        (Ok(()), Err(e2)) => return Err(e2),
        (Err(e1), Err(e2)) => {
            if is_teardown_broken_pipe(&e1) && !is_teardown_broken_pipe(&e2) {
                return Err(e2);
            }
            return Err(e1);
        }
    }

    let stats = engine
        .into_inner()
        .map_err(|_| BridgeError::Ctl(CtlError::LockPoisoned))?
        .stats();
    Ok(stats)
}

/// Spawns `ssh -T ... <target> owo bridge-stdio ...`, verifies the local `owod.sock` via
/// `audit_token_t` + `Team-ID`, and runs the full-duplex bridge over the child's stdio pipes.
pub fn spawn_and_run_ssh_bridge(
    local_socket_path: &Path,
    connect_timeout: Duration,
    config: BridgeConfig,
    ssh_spec: &SshBridgeSpec,
) -> Result<BridgeStats, BridgeError> {
    config.validate()?;
    let args = build_ssh_bridge_args(ssh_spec)?;
    spawn_and_run_bridge_command(
        local_socket_path,
        connect_timeout,
        config,
        "ssh",
        &args,
        DEFAULT_SSH_CHILD_EOF_GRACE,
    )
}

/// Spawns `program` with `args`, verifies `local_socket_path`, and relays full-duplex wire frames
/// while enforcing a bounded `eof_grace` deadline to kill hung children when the local socket closes.
pub fn spawn_and_run_bridge_command(
    local_socket_path: &Path,
    connect_timeout: Duration,
    config: BridgeConfig,
    program: &str,
    args: &[String],
    eof_grace: Duration,
) -> Result<BridgeStats, BridgeError> {
    config.validate()?;
    let policy = config.auth.to_peer_auth_policy()?;
    let (local_stream, peer) =
        connect_authenticated_owod(local_socket_path, connect_timeout, &config.auth)?;
    clear_stream_timeouts(&local_stream)?;

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|err| BridgeError::Process(format!("failed to spawn ssh bridge child: {err}")))?;

    let Some(child_stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(BridgeError::Process(
            "ssh bridge child missing piped stdin".into(),
        ));
    };
    let Some(child_stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(BridgeError::Process(
            "ssh bridge child missing piped stdout".into(),
        ));
    };

    let child_mutex = Mutex::new(child);
    let killed_by_watchdog = AtomicBool::new(false);
    let relay_res = run_stdio_bridge_internal(
        config,
        local_stream,
        Some((peer, policy)),
        child_stdout,
        child_stdin,
        Some(ChildEofWatchdog {
            child: &child_mutex,
            grace: eof_grace,
            killed: &killed_by_watchdog,
        }),
    );

    let mut child = child_mutex
        .into_inner()
        .map_err(|_| BridgeError::Ctl(CtlError::LockPoisoned))?;

    match relay_res {
        Ok(stats) => {
            if killed_by_watchdog.load(Ordering::Acquire) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(BridgeError::Process(
                    "ssh bridge child did not close stdout after local disconnect; terminated"
                        .into(),
                ));
            }
            let status = wait_child_bounded(&mut child, eof_grace)?;
            if !status.success() {
                return Err(BridgeError::Process(format!(
                    "ssh bridge child exited with status {status}"
                )));
            }
            Ok(stats)
        }
        Err(relay_err) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(relay_err)
        }
    }
}

fn wait_child_bounded(
    child: &mut Child,
    grace: Duration,
) -> Result<std::process::ExitStatus, BridgeError> {
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    return child.wait().map_err(|err| {
                        BridgeError::Process(format!("failed reaping killed ssh child: {err}"))
                    });
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                thread::sleep(rem.min(Duration::from_millis(10)));
            }
            Err(err) => {
                return Err(BridgeError::Process(format!(
                    "failed waiting on ssh child: {err}"
                )));
            }
        }
    }
}

fn clear_stream_timeouts(stream: &UnixStream) -> Result<(), BridgeError> {
    stream
        .set_read_timeout(None)
        .map_err(|err| BridgeError::Ctl(CtlError::io("clear socket read timeout", err)))?;
    stream
        .set_write_timeout(None)
        .map_err(|err| BridgeError::Ctl(CtlError::io("clear socket write timeout", err)))?;
    Ok(())
}

fn shutdown_local(local_writer: &Mutex<UnixStream>, how: Shutdown) {
    if let Ok(writer) = local_writer.lock() {
        let _ = writer.shutdown(how);
    }
}

fn close_stdio_writer<W: StdioWriter>(stdio_writer: &Mutex<Option<W>>) {
    if let Ok(mut guard) = stdio_writer.lock() {
        if let Some(mut writer) = guard.take() {
            writer.shutdown_write();
            drop(writer);
        }
    }
}

fn abort_both<W: StdioWriter>(local_writer: &Mutex<UnixStream>, stdio_writer: &Mutex<Option<W>>) {
    shutdown_local(local_writer, Shutdown::Both);
    close_stdio_writer(stdio_writer);
}

fn is_teardown_broken_pipe(err: &BridgeError) -> bool {
    matches!(
        err,
        BridgeError::Ctl(CtlError::Io { source, .. })
            if matches!(
                source.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            )
    )
}

fn dispatch_actions<L: Write, S: StdioWriter>(
    actions: BridgeActions,
    local_writer: &Mutex<L>,
    stdio_writer: &Mutex<Option<S>>,
    max_frame_bytes: usize,
) -> Result<(), BridgeError> {
    if !actions.to_local.is_empty() {
        let mut guard = local_writer
            .lock()
            .map_err(|_| BridgeError::Ctl(CtlError::LockPoisoned))?;
        for frame in &actions.to_local {
            write_wire_frame(&mut *guard, frame, max_frame_bytes)?;
        }
    }
    if !actions.to_stdio.is_empty() {
        let mut guard = stdio_writer
            .lock()
            .map_err(|_| BridgeError::Ctl(CtlError::LockPoisoned))?;
        let Some(ref mut writer) = *guard else {
            return Err(BridgeError::Ctl(CtlError::io(
                "write_wire_frame",
                io::Error::new(io::ErrorKind::BrokenPipe, "stdio writer already closed"),
            )));
        };
        for frame in &actions.to_stdio {
            write_wire_frame(writer, frame, max_frame_bytes)?;
        }
    }
    Ok(())
}

/// Reads one multiplexed `WireFrame`, returning `Ok(None)` only on clean 0-byte EOF before a
/// frame header (failing closed on mid-header or mid-payload truncation).
fn read_wire_frame_or_eof<R: Read>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<Option<WireFrame>, CtlError> {
    let mut first = [0u8; 1];
    loop {
        match reader.read(&mut first) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(CtlError::Timeout(format!(
                    "timed out reading wire frame header: {err}"
                )));
            }
            Err(err) => return Err(CtlError::io("read wire frame header", err)),
        }
    }
    let mut chained = (&first[..]).chain(reader);
    read_wire_frame(&mut chained, max_frame_bytes).map(Some)
}
