//! Full-duplex and sequential stdio <-> `owod.sock` wire-frame relays for `owo-ssh-bridge`.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use owo_ctl::{read_wire_frame, write_wire_frame, CtlError, SplitStream, WireFrame};

use crate::auth::{build_ssh_bridge_args, connect_authenticated_owod, SshBridgeSpec};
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
impl StdioWriter for io::Stdout {}
impl StdioWriter for File {}
impl StdioWriter for Vec<u8> {}

/// Summary returned after a stdio bridge session exits cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BridgeRelayReport {
    pub stats: BridgeStats,
}

/// Connects to `socket_path` with fail-closed local `audit_token_t` + `Team-ID` peer auth, then
/// runs the full-duplex stdio bridge until either side closes or encounters a protocol violation.
pub fn run_stdio_bridge_on_socket<R, W>(
    socket_path: &Path,
    connect_timeout: Duration,
    config: BridgeConfig,
    stdio_in: R,
    stdio_out: W,
) -> Result<BridgeRelayReport, BridgeError>
where
    R: Read + Send,
    W: StdioWriter,
{
    config.validate()?;
    let (stream, _peer) = connect_authenticated_owod(socket_path, connect_timeout, &config.auth)?;
    // Clear read/write timeouts after connect so idle full-duplex sessions do not drop.
    stream
        .set_read_timeout(None)
        .map_err(|err| BridgeError::Ctl(CtlError::io("clear socket read timeout", err)))?;
    stream
        .set_write_timeout(None)
        .map_err(|err| BridgeError::Ctl(CtlError::io("clear socket write timeout", err)))?;
    run_stdio_bridge(config, stream, stdio_in, stdio_out)
}

/// Runs a full-duplex concurrent bridge between an already-authenticated local `owod.sock`
/// [`UnixStream`] and an SSH stdio pair `(stdio_in, stdio_out)`.
///
/// Uses [`SplitStream`] + scoped threads with strict single-lock discipline (the engine mutex is
/// never held across blocking I/O) and symmetric half-close EOF propagation.
pub fn run_stdio_bridge<R, W>(
    config: BridgeConfig,
    local_stream: UnixStream,
    mut stdio_in: R,
    stdio_out: W,
) -> Result<BridgeRelayReport, BridgeError>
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

    let (stdio_res, local_res) = std::thread::scope(|scope| {
        let h_stdio = scope.spawn(|| -> Result<(), BridgeError> {
            loop {
                let frame = match read_wire_frame_or_eof(&mut stdio_in, max_frame_bytes) {
                    Ok(Some(frame)) => frame,
                    Ok(None) => {
                        if let Ok(writer) = local_writer.lock() {
                            let _ = writer.shutdown(Shutdown::Write);
                        }
                        return Ok(());
                    }
                    Err(err) => {
                        if let Ok(writer) = local_writer.lock() {
                            let _ = writer.shutdown(Shutdown::Both);
                        }
                        close_stdio_writer(&stdio_writer);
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
                            if let Ok(writer) = local_writer.lock() {
                                let _ = writer.shutdown(Shutdown::Both);
                            }
                            close_stdio_writer(&stdio_writer);
                            return Err(err);
                        }
                    }
                    Err(err) => {
                        if let Ok(writer) = local_writer.lock() {
                            let _ = writer.shutdown(Shutdown::Both);
                        }
                        close_stdio_writer(&stdio_writer);
                        return Err(err);
                    }
                }
            }
        });

        let h_local = scope.spawn(|| -> Result<(), BridgeError> {
            loop {
                let frame = match read_wire_frame_or_eof(&mut local_reader, max_frame_bytes) {
                    Ok(Some(frame)) => frame,
                    Ok(None) => {
                        close_stdio_writer(&stdio_writer);
                        return Ok(());
                    }
                    Err(err) => {
                        close_stdio_writer(&stdio_writer);
                        return Err(BridgeError::from(err));
                    }
                };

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
                            close_stdio_writer(&stdio_writer);
                            return Err(err);
                        }
                    }
                    Err(err) => {
                        close_stdio_writer(&stdio_writer);
                        return Err(err);
                    }
                }
            }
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

    stdio_res?;
    local_res?;

    let stats = engine
        .into_inner()
        .map_err(|_| BridgeError::Ctl(CtlError::LockPoisoned))?
        .stats();
    Ok(BridgeRelayReport { stats })
}

/// Runs a deterministic single-threaded sequential request/response bridge loop for non-`Send`
/// `Read`/`Write` handles (such as `run_cli_with_io` tests).
///
/// For each frame read from `stdio_in`:
/// - Processes it through [`BridgeEngine::on_from_stdio`]
/// - Writes immediate replies to `stdio_out`
/// - Forwards `to_local` frames to `local_stream`; for `Envelope::Req` / `Envelope::Ping` frames,
///   reads the corresponding response from `local_stream`, processes it through
///   [`BridgeEngine::on_from_local`], and writes any resulting frames to `stdio_out`.
pub fn run_sequential_bridge<R, W, S>(
    config: BridgeConfig,
    mut local_stream: S,
    mut stdio_in: R,
    mut stdio_out: W,
) -> Result<BridgeRelayReport, BridgeError>
where
    R: Read,
    W: Write,
    S: Read + Write,
{
    let max_frame_bytes = config.max_frame_bytes;
    let mut engine = BridgeEngine::new(config)?;

    loop {
        let frame = match read_wire_frame_or_eof(&mut stdio_in, max_frame_bytes) {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(err) => return Err(BridgeError::from(err)),
        };

        let actions = engine.on_from_stdio(frame)?;
        for out_stdio in actions.to_stdio {
            write_wire_frame(&mut stdio_out, &out_stdio, max_frame_bytes)?;
        }
        for out_local in actions.to_local {
            let expects_reply = matches!(
                out_local,
                WireFrame::Control(owo_ctl::Envelope::Req { .. } | owo_ctl::Envelope::Ping { .. })
            );
            write_wire_frame(&mut local_stream, &out_local, max_frame_bytes)?;
            if expects_reply {
                let reply = read_wire_frame(&mut local_stream, max_frame_bytes)?;
                let reply_actions = engine.on_from_local(reply)?;
                for f in reply_actions.to_stdio {
                    write_wire_frame(&mut stdio_out, &f, max_frame_bytes)?;
                }
                for f in reply_actions.to_local {
                    write_wire_frame(&mut local_stream, &f, max_frame_bytes)?;
                }
            }
        }
    }

    Ok(BridgeRelayReport {
        stats: engine.stats(),
    })
}

/// Spawns `ssh -T ... <target> owo bridge-stdio ...`, verifies the local `owod.sock` via
/// `audit_token_t` + `Team-ID`, and runs the full-duplex bridge over the child's stdio pipes.
pub fn spawn_and_run_ssh_bridge(
    local_socket_path: &Path,
    connect_timeout: Duration,
    config: BridgeConfig,
    ssh_spec: &SshBridgeSpec,
) -> Result<BridgeRelayReport, BridgeError> {
    config.validate()?;
    let args = build_ssh_bridge_args(ssh_spec)?;
    let (local_stream, _peer) =
        connect_authenticated_owod(local_socket_path, connect_timeout, &config.auth)?;
    local_stream
        .set_read_timeout(None)
        .map_err(|err| BridgeError::Ctl(CtlError::io("clear socket read timeout", err)))?;
    local_stream
        .set_write_timeout(None)
        .map_err(|err| BridgeError::Ctl(CtlError::io("clear socket write timeout", err)))?;

    let mut child = Command::new("ssh")
        .args(&args)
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

    let relay_res = run_stdio_bridge(config, local_stream, child_stdout, child_stdin);
    let status = child
        .wait()
        .map_err(|err| BridgeError::Process(format!("failed waiting on ssh child: {err}")))?;

    let report = relay_res?;
    if !status.success() {
        return Err(BridgeError::Process(format!(
            "ssh bridge child exited with status {status}"
        )));
    }
    Ok(report)
}

fn close_stdio_writer<W: StdioWriter>(stdio_writer: &Mutex<Option<W>>) {
    if let Ok(mut guard) = stdio_writer.lock() {
        if let Some(mut writer) = guard.take() {
            writer.shutdown_write();
            drop(writer);
        }
    }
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
