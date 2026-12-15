//! Non-blocking `AF_UNIX` `socketpair` PTY transport with lossless outbound queueing
//! and coalesced burst reads (`CHARTER.md` §3 `stream.open` data path).

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

use crate::left_rail::SessionLinkState;
use crate::terminal_vt::TerminalError;

/// Chunk size for each non-blocking `read()` syscall while draining the PTY socket.
pub const PTY_READ_CHUNK_BYTES: usize = 4_096;

/// Maximum coalesced bytes drained from a single PTY socket per poll tick (`256 KiB`).
pub const PTY_MAX_POLL_READ_BYTES: usize = 256 * 1024;

/// Non-blocking `AF_UNIX` `socketpair` transport for a single PTY session.
///
/// Owns the attached `UnixStream`, lossless `outbound_queue` (preserving unwritten bytes across
/// `WouldBlock` for large pastes and query replies), and connection `link_state`.
#[derive(Debug)]
pub struct PtyTransport {
    stream: Option<UnixStream>,
    outbound_queue: VecDeque<u8>,
    link_state: SessionLinkState,
}

impl Default for PtyTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl PtyTransport {
    /// Creates a detached transport initialized to [`SessionLinkState::Connected`]
    /// (preserving boot/demo pane defaults until a live stream attaches or disconnects).
    #[must_use]
    pub fn new() -> Self {
        Self {
            stream: None,
            outbound_queue: VecDeque::new(),
            link_state: SessionLinkState::Connected,
        }
    }

    /// Attaches a `stream.open` `socketpair` `UnixStream` in non-blocking mode.
    pub fn attach(&mut self, stream: UnixStream) -> Result<(), TerminalError> {
        stream.set_nonblocking(true)?;
        self.stream = Some(stream);
        self.outbound_queue.clear();
        self.link_state = SessionLinkState::Connected;
        Ok(())
    }

    /// Detaches any active stream, clears pending outbound bytes, and marks the link disconnected.
    pub fn detach(&mut self) {
        self.stream = None;
        self.outbound_queue.clear();
        self.link_state = SessionLinkState::Disconnected;
    }

    #[must_use]
    pub fn is_attached(&self) -> bool {
        self.stream.is_some()
    }

    /// Returns the raw Unix file descriptor of the attached PTY `socketpair`, if any.
    #[must_use]
    pub fn attached_fd(&self) -> Option<i32> {
        self.stream.as_ref().map(AsRawFd::as_raw_fd)
    }

    #[must_use]
    pub const fn link_state(&self) -> SessionLinkState {
        self.link_state
    }

    pub fn set_link_state(&mut self, state: SessionLinkState) {
        self.link_state = state;
    }

    /// Number of queued outbound bytes waiting for socket writability (e.g. during large pastes).
    #[must_use]
    pub fn pending_outbound_len(&self) -> usize {
        self.outbound_queue.len()
    }

    /// Appends outbound bytes into the lossless write queue without dropping data.
    pub fn enqueue_outbound(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.outbound_queue.extend(bytes);
        }
    }

    /// Drains as many queued outbound bytes as the non-blocking PTY socket accepts without
    /// ever dropping unwritten bytes on `WouldBlock`.
    pub fn flush_outbound(&mut self) -> Result<usize, TerminalError> {
        if self.stream.is_none() {
            return if self.outbound_queue.is_empty() {
                Ok(0)
            } else {
                Err(TerminalError::NotAttached)
            };
        }
        let mut flushed = 0usize;
        let mut disconnect = false;
        let mut write_err = None;
        if let Some(ref mut stream) = self.stream {
            while !self.outbound_queue.is_empty() {
                let (head, tail) = self.outbound_queue.as_slices();
                let slice = if head.is_empty() { tail } else { head };
                match stream.write(slice) {
                    Ok(0) => {
                        disconnect = true;
                        write_err = Some(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "PTY stream closed during write",
                        ));
                        break;
                    }
                    Ok(n) => {
                        self.outbound_queue.drain(..n);
                        flushed = flushed.saturating_add(n);
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) => {
                        if matches!(
                            err.kind(),
                            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                        ) {
                            disconnect = true;
                        }
                        write_err = Some(err);
                        break;
                    }
                }
            }
        }
        if disconnect {
            self.detach();
        }
        if let Some(err) = write_err {
            return Err(TerminalError::Io(err));
        }
        Ok(flushed)
    }

    /// Enqueues outbound bytes and flushes immediately while preserving any `WouldBlock` remainder.
    pub fn send(&mut self, bytes: &[u8]) -> Result<usize, TerminalError> {
        if self.stream.is_none() {
            return Err(TerminalError::NotAttached);
        }
        self.enqueue_outbound(bytes);
        let _ = self.flush_outbound()?;
        Ok(bytes.len())
    }

    /// Drains all currently readable bytes into `out` in a single coalesced burst (up to `max_bytes`),
    /// disconnecting cleanly on EOF. Any bytes read prior to an I/O error remain in `out`.
    pub fn drain_readable(
        &mut self,
        out: &mut Vec<u8>,
        max_bytes: usize,
    ) -> Result<usize, TerminalError> {
        if self.stream.is_none() {
            return Ok(0);
        }
        let mut total = 0usize;
        let mut eof = false;
        let mut read_err = None;
        let mut chunk = [0u8; PTY_READ_CHUNK_BYTES];
        if let Some(ref mut stream) = self.stream {
            while total < max_bytes {
                let to_read = (max_bytes - total).min(chunk.len());
                match stream.read(&mut chunk[..to_read]) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => {
                        out.extend_from_slice(&chunk[..n]);
                        total = total.saturating_add(n);
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) => {
                        if matches!(
                            err.kind(),
                            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                        ) {
                            eof = true;
                        }
                        read_err = Some(err);
                        break;
                    }
                }
            }
        }
        if eof {
            self.detach();
        }
        if let Some(err) = read_err {
            return Err(TerminalError::Io(err));
        }
        Ok(total)
    }
}
