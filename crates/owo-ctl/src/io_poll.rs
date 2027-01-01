//! Full-duplex split `UnixStream`, persistent `FdPoller` (`kqueue` + `EVFILT_USER` on macOS,
//! `poll(2)` + wake-pipe elsewhere), zero-churn one-shot `poll(2)` [`wait_ready`], and
//! `EVFILT_VNODE` socket-directory watcher for zero-CPU reconnects.

#[cfg(target_os = "macos")]
use std::os::fd::{AsFd, BorrowedFd};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

use crate::error::CtlError;
use crate::stream::set_fd_cloexec;
use crate::transport::set_nosigpipe;

/// Full-duplex split pair of handles referencing the same `AF_UNIX` stream.
pub struct SplitStream {
    pub reader: UnixStream,
    pub writer: UnixStream,
}

impl SplitStream {
    /// Clones `stream` into independent reader and writer halves with `SO_NOSIGPIPE`.
    pub fn split(stream: UnixStream) -> Result<Self, CtlError> {
        Self::split_with(stream, set_nosigpipe)
    }

    fn split_with(
        stream: UnixStream,
        configure_nosigpipe: impl FnOnce(RawFd) -> Result<(), CtlError>,
    ) -> Result<Self, CtlError> {
        // Ignore EINVAL/ENOTCONN if the peer already closed the socket before split(); the socket
        // already has SO_NOSIGPIPE when created via connect_verified/accept_verified.
        if let Err(err) = configure_nosigpipe(stream.as_raw_fd()) {
            let is_peer_closed = matches!(
                err,
                CtlError::Io { ref source, .. }
                    if matches!(source.raw_os_error(), Some(libc::EINVAL | libc::ENOTCONN))
            );
            if !is_peer_closed {
                return Err(err);
            }
        }
        let writer = stream
            .try_clone()
            .map_err(|err| CtlError::io("UnixStream::try_clone", err))?;
        Ok(Self {
            reader: stream,
            writer,
        })
    }
}

/// Readiness interest bitmask for [`wait_ready`] and [`FdPoller`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollInterest {
    Readable,
    Writable,
    ReadWrite,
}

impl PollInterest {
    const fn wants_read(self) -> bool {
        matches!(self, Self::Readable | Self::ReadWrite)
    }

    const fn wants_write(self) -> bool {
        matches!(self, Self::Writable | Self::ReadWrite)
    }
}

/// Readiness result returned by [`wait_ready`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PollReady {
    pub readable: bool,
    pub writable: bool,
    pub hangup: bool,
}

/// Readiness, timer, or wake event returned by [`FdPoller::wait`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PollEvent {
    pub token: usize,
    pub readable: bool,
    pub writable: bool,
    pub hangup: bool,
    pub timer: bool,
    pub wake: bool,
}

/// Waits up to `timeout` for `fd` to become ready for `interest` using `poll(2)`.
///
/// Using `poll(2)` directly avoids per-wait `kqueue()`/`close()` fd churn on one-shot waits.
pub fn wait_ready(
    fd: RawFd,
    interest: PollInterest,
    timeout: Duration,
) -> Result<PollReady, CtlError> {
    if fd < 0 {
        return Err(CtlError::io(
            "poll",
            std::io::Error::from_raw_os_error(libc::EBADF),
        ));
    }
    let mut events: libc::c_short = 0;
    if interest.wants_read() {
        events |= libc::POLLIN;
    }
    if interest.wants_write() {
        events |= libc::POLLOUT;
    }
    let mut pfd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    let timeout_ms = if timeout.is_zero() {
        0
    } else {
        libc::c_int::try_from(timeout.as_millis())
            .unwrap_or(libc::c_int::MAX)
            .max(1)
    };
    // SAFETY: `pfd` points to 1 valid `pollfd` struct.
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            return Ok(PollReady::default());
        }
        return Err(CtlError::io("poll", err));
    }
    if rc == 0 {
        return Ok(PollReady::default());
    }
    if (pfd.revents & libc::POLLNVAL) != 0 {
        return Err(CtlError::io(
            "poll",
            std::io::Error::from_raw_os_error(libc::EBADF),
        ));
    }
    Ok(PollReady {
        readable: (pfd.revents & libc::POLLIN) != 0,
        writable: (pfd.revents & libc::POLLOUT) != 0,
        hangup: (pfd.revents & (libc::POLLHUP | libc::POLLERR)) != 0,
    })
}

/// Thread-safe handle that wakes a blocked [`FdPoller::wait`] call immediately.
///
/// Uses `EVFILT_USER` + `NOTE_TRIGGER` on macOS and a non-blocking wake pipe on other POSIX
/// platforms.
#[derive(Clone)]
pub struct FdPollerWaker {
    #[cfg(target_os = "macos")]
    inner: macos::KqueueWaker,
    #[cfg(not(target_os = "macos"))]
    inner: posix::PipeWaker,
}

impl FdPollerWaker {
    /// Wakes the owning [`FdPoller`] immediately (coalesced if already pending).
    pub fn wake(&self) -> Result<(), CtlError> {
        self.inner.wake()
    }
}

/// Persistent multi-FD event poller / reactor with zero per-wait descriptor churn and `0%` idle CPU.
///
/// - macOS: persistent `kqueue(2)` with `EVFILT_USER` (`NOTE_TRIGGER`), `EVFILT_READ`,
///   on-demand `EVFILT_WRITE`, and on-demand oneshot `EVFILT_TIMER`.
/// - Other POSIX: `poll(2)` with a non-blocking wake pipe and deadline timers.
///
/// Passing `None` to [`Self::wait`] (or calling [`Self::wait_indefinite`]) passes `NULL` to
/// `kevent(2)` / `-1` to `poll(2)`, guaranteeing **0 kernel timer wakeups** when idle.
///
/// Callers must call [`Self::deregister`] before closing any registered file descriptor.
pub struct FdPoller {
    #[cfg(target_os = "macos")]
    inner: macos::KqueuePoller,
    #[cfg(not(target_os = "macos"))]
    inner: posix::PollPoller,
    wakeups: u64,
}

impl FdPoller {
    /// Creates a new persistent [`FdPoller`].
    pub fn new() -> Result<Self, CtlError> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self {
                inner: macos::KqueuePoller::new()?,
                wakeups: 0,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(Self {
                inner: posix::PollPoller::new()?,
                wakeups: 0,
            })
        }
    }

    /// Returns a cloneable, thread-safe waker for this poller.
    #[must_use]
    pub fn waker(&self) -> FdPollerWaker {
        FdPollerWaker {
            inner: self.inner.waker(),
        }
    }

    /// Registers `fd` for readability with `token`.
    pub fn register_read(&mut self, fd: RawFd, token: usize) -> Result<(), CtlError> {
        self.register(fd, token, PollInterest::Readable)
    }

    /// Registers `fd` with `interest`, delivering `token` in subsequent [`PollEvent`]s.
    pub fn register(
        &mut self,
        fd: RawFd,
        token: usize,
        interest: PollInterest,
    ) -> Result<(), CtlError> {
        if fd < 0 {
            return Err(CtlError::io(
                "FdPoller::register",
                std::io::Error::from_raw_os_error(libc::EBADF),
            ));
        }
        self.inner.set_interest(fd, token, interest)
    }

    /// Updates the readiness `interest` (and `token`) for a previously registered `fd`.
    pub fn modify(
        &mut self,
        fd: RawFd,
        token: usize,
        interest: PollInterest,
    ) -> Result<(), CtlError> {
        if fd < 0 {
            return Err(CtlError::io(
                "FdPoller::modify",
                std::io::Error::from_raw_os_error(libc::EBADF),
            ));
        }
        self.inner.set_interest(fd, token, interest)
    }

    /// Deregisters `fd` from this poller. Must be called before closing `fd`.
    pub fn deregister(&mut self, fd: RawFd) -> Result<(), CtlError> {
        self.inner.deregister(fd)
    }

    /// Arms (or resets) a oneshot timer identified by `token` to fire after `after`.
    pub fn arm_timer(&mut self, token: usize, after: Duration) -> Result<(), CtlError> {
        self.inner.arm_timer(token, after)
    }

    /// Cancels a previously armed timer (no-op if already fired or not armed).
    pub fn disarm_timer(&mut self, token: usize) -> Result<(), CtlError> {
        self.inner.disarm_timer(token)
    }

    /// Blocks until at least one registered FD, timer, or [`FdPollerWaker::wake`] fires,
    /// or until `timeout` elapses (`None` blocks indefinitely for `0%` idle CPU).
    pub fn wait(
        &mut self,
        events: &mut Vec<PollEvent>,
        timeout: Option<Duration>,
    ) -> Result<usize, CtlError> {
        let count = self.inner.wait(events, timeout)?;
        self.wakeups = self.wakeups.saturating_add(1);
        Ok(count)
    }

    /// Blocks indefinitely until a registered FD, timer, or waker fires (`0 Hz` idle).
    pub fn wait_indefinite(&mut self, events: &mut Vec<PollEvent>) -> Result<usize, CtlError> {
        self.wait(events, None)
    }

    /// Total number of [`Self::wait`] returns observed by this poller.
    #[must_use]
    pub const fn wakeups(&self) -> u64 {
        self.wakeups
    }
}

/// Alias for [`FdPoller`] preserving source compatibility across daemon reactors.
pub type EventReactor = FdPoller;

fn set_fd_nonblocking(fd: RawFd) -> Result<(), CtlError> {
    // SAFETY: `F_GETFL` takes no extra arguments on an open file descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(CtlError::io(
            "fcntl(F_GETFL)",
            std::io::Error::last_os_error(),
        ));
    }
    // SAFETY: Sets `O_NONBLOCK` on the open file descriptor.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(CtlError::io(
            "fcntl(F_SETFL, O_NONBLOCK)",
            std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}

/// Async-signal-safe 1-byte wake on a non-blocking [`WakePipe`] write descriptor.
///
/// Safe to invoke from POSIX `SIGINT`/`SIGTERM` handlers: uses no heap allocation or locks,
/// and preserves thread-local `errno` across `libc::write(2)`. No-op when `fd < 0`.
pub fn wake_raw_fd(fd: RawFd) {
    if fd < 0 {
        return;
    }
    #[cfg(target_os = "macos")]
    let saved_errno = unsafe { *libc::__error() };
    #[cfg(target_os = "linux")]
    let saved_errno = unsafe { *libc::__errno_location() };

    let byte: u8 = 1;
    // SAFETY: `byte` is valid stack memory; a non-blocking 1-byte `write(2)` is async-signal-safe.
    let _ = unsafe { libc::write(fd, (&raw const byte).cast::<libc::c_void>(), 1) };

    #[cfg(target_os = "macos")]
    unsafe {
        *libc::__error() = saved_errno;
    }
    #[cfg(target_os = "linux")]
    unsafe {
        *libc::__errno_location() = saved_errno;
    }
}

/// Drains all pending bytes from a non-blocking [`WakePipe`] read descriptor.
///
/// Returns `true` if at least one wake byte was drained.
pub fn drain_wake_fd(fd: RawFd) -> bool {
    if fd < 0 {
        return false;
    }
    let mut buf = [0u8; 64];
    let mut drained = false;
    loop {
        // SAFETY: `buf` is valid stack memory; non-blocking read stops on `EAGAIN` or `0`.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n > 0 {
            drained = true;
            continue;
        }
        if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        break;
    }
    drained
}

/// Cloneable, thread-safe write handle for a [`WakePipe`].
#[derive(Clone, Debug)]
pub struct WakePipeWaker {
    write_fd: Arc<OwnedFd>,
}

impl WakePipeWaker {
    /// Writes a coalesced wake byte to the pipe (`WouldBlock` treated as already pending).
    pub fn wake(&self) -> Result<(), CtlError> {
        let byte: u8 = 1;
        loop {
            // SAFETY: `self.write_fd` is an open non-blocking pipe write end and `byte` is valid.
            let rc = unsafe {
                libc::write(
                    self.write_fd.as_raw_fd(),
                    (&raw const byte).cast::<libc::c_void>(),
                    1,
                )
            };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    return Ok(());
                }
                return Err(CtlError::io("WakePipe::wake", err));
            }
            return Ok(());
        }
    }

    /// Returns the raw write descriptor for async-signal-safe signal handlers.
    #[must_use]
    pub fn raw_fd(&self) -> RawFd {
        self.write_fd.as_raw_fd()
    }
}

/// Non-blocking `FD_CLOEXEC` self-pipe for async-signal-safe and cross-thread wakeups of an
/// [`EventReactor`] blocked in an indefinite `kqueue` / `poll(2)` wait.
#[derive(Debug)]
pub struct WakePipe {
    read_fd: OwnedFd,
    write_fd: Arc<OwnedFd>,
}

impl WakePipe {
    /// Creates a new `FD_CLOEXEC | O_NONBLOCK` self-pipe.
    pub fn new() -> Result<Self, CtlError> {
        let mut fds: [libc::c_int; 2] = [-1, -1];
        // SAFETY: `fds` points to 2 writable `c_int` slots for `pipe(2)`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
            return Err(CtlError::io("pipe", std::io::Error::last_os_error()));
        }
        // SAFETY: Both descriptors returned by `pipe(2)` are freshly opened and exclusively owned.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        set_fd_cloexec(read_fd.as_raw_fd())?;
        set_fd_cloexec(write_fd.as_raw_fd())?;
        set_fd_nonblocking(read_fd.as_raw_fd())?;
        set_fd_nonblocking(write_fd.as_raw_fd())?;
        #[cfg(target_os = "macos")]
        {
            // Prevent SIGPIPE if a background thread wakes after the reader end closes.
            // SAFETY: `write_fd` is a valid newly opened pipe descriptor.
            let _ = unsafe { libc::fcntl(write_fd.as_raw_fd(), libc::F_SETNOSIGPIPE, 1) };
        }
        Ok(Self {
            read_fd,
            write_fd: Arc::new(write_fd),
        })
    }

    /// Returns the raw read descriptor to register in [`EventReactor::register_read`].
    #[must_use]
    pub fn read_fd(&self) -> RawFd {
        self.read_fd.as_raw_fd()
    }

    /// Returns the raw write descriptor for async-signal-safe `SIGINT`/`SIGTERM` handlers.
    #[must_use]
    pub fn raw_write_fd(&self) -> RawFd {
        self.write_fd.as_raw_fd()
    }

    /// Returns a cloneable, thread-safe waker for this pipe.
    #[must_use]
    pub fn waker(&self) -> WakePipeWaker {
        WakePipeWaker {
            write_fd: Arc::clone(&self.write_fd),
        }
    }

    /// Triggers a coalesced wake on this pipe.
    pub fn wake(&self) -> Result<(), CtlError> {
        self.waker().wake()
    }

    /// Drains all pending wake bytes without blocking.
    pub fn drain(&self) -> bool {
        drain_wake_fd(self.read_fd.as_raw_fd())
    }
}

impl AsRawFd for WakePipe {
    fn as_raw_fd(&self) -> RawFd {
        self.read_fd.as_raw_fd()
    }
}

static SIGNAL_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static SIGNAL_WAKE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_process_termination_signal(_sig: libc::c_int) {
    SIGNAL_STOP_REQUESTED.store(true, Ordering::SeqCst);
    wake_raw_fd(SIGNAL_WAKE_WRITE_FD.load(Ordering::Acquire));
}

/// Process-wide async-signal-safe `SIGINT`/`SIGTERM` wake guard backed by a [`WakePipe`].
///
/// The signal handler touches only lock-free atomics and `errno`-preserving [`wake_raw_fd`],
/// allowing daemons to park indefinitely on [`FdPoller::wait_indefinite`] (`0 Hz` idle) and
/// still wake within `< 50 ms` on `SIGINT`/`SIGTERM`. Dropping [`SignalWake`] disarms the
/// global descriptor and restores `SIG_DFL` before closing the self-pipe.
pub struct SignalWake {
    pipe: WakePipe,
    restore_sighup: bool,
}

impl SignalWake {
    /// Installs async-signal-safe `SIGINT` and `SIGTERM` handlers wired to a fresh [`WakePipe`].
    pub fn install() -> Result<Self, CtlError> {
        Self::install_inner(false)
    }

    /// Installs `SIGINT`/`SIGTERM` handlers and sets `SIGHUP` to `SIG_IGN` (used by `owo-ptyd`
    /// so terminal-parent restarts never kill live headless PTYs).
    pub fn install_ignoring_sighup() -> Result<Self, CtlError> {
        Self::install_inner(true)
    }

    fn install_inner(ignore_sighup: bool) -> Result<Self, CtlError> {
        let pipe = WakePipe::new()?;
        SIGNAL_STOP_REQUESTED.store(false, Ordering::SeqCst);
        SIGNAL_WAKE_WRITE_FD.store(pipe.raw_write_fd(), Ordering::Release);
        // SAFETY: `handle_process_termination_signal` touches only lock-free atomics and
        // `errno`-preserving async-signal-safe `wake_raw_fd`.
        unsafe {
            if ignore_sighup {
                let _ = libc::signal(libc::SIGHUP, libc::SIG_IGN);
            }
            let _ = libc::signal(
                libc::SIGTERM,
                handle_process_termination_signal as *const () as libc::sighandler_t,
            );
            let _ = libc::signal(
                libc::SIGINT,
                handle_process_termination_signal as *const () as libc::sighandler_t,
            );
        }
        if SIGNAL_STOP_REQUESTED.load(Ordering::SeqCst) {
            let _ = pipe.wake();
        }
        Ok(Self {
            pipe,
            restore_sighup: ignore_sighup,
        })
    }

    /// Returns the process-wide shutdown flag set by `SIGINT`/`SIGTERM` or [`Self::request_stop`].
    #[must_use]
    pub fn stop_flag(&self) -> &'static AtomicBool {
        &SIGNAL_STOP_REQUESTED
    }

    /// Returns `true` if a termination signal or [`Self::request_stop`] has been observed.
    #[must_use]
    pub fn is_stop_requested(&self) -> bool {
        SIGNAL_STOP_REQUESTED.load(Ordering::Acquire)
    }

    /// Programmatically triggers shutdown and wakes the pipe (useful for tests and internal stops).
    pub fn request_stop(&self) {
        SIGNAL_STOP_REQUESTED.store(true, Ordering::SeqCst);
        let _ = self.pipe.wake();
    }

    /// Returns the read descriptor to register in [`FdPoller::register_read`].
    #[must_use]
    pub fn read_fd(&self) -> RawFd {
        self.pipe.read_fd()
    }

    /// Returns the raw write descriptor (useful for passing to legacy wake hooks).
    #[must_use]
    pub fn raw_write_fd(&self) -> RawFd {
        self.pipe.raw_write_fd()
    }

    /// Returns a cloneable, thread-safe waker sharing the same self-pipe.
    #[must_use]
    pub fn waker(&self) -> WakePipeWaker {
        self.pipe.waker()
    }

    /// Drains all pending bytes from the wake pipe without blocking.
    pub fn drain(&self) -> bool {
        self.pipe.drain()
    }
}

impl Drop for SignalWake {
    fn drop(&mut self) {
        SIGNAL_WAKE_WRITE_FD.store(-1, Ordering::Release);
        // SAFETY: Restoring `SIG_DFL` before closing the self-pipe prevents stale writes.
        unsafe {
            let _ = libc::signal(libc::SIGTERM, libc::SIG_DFL);
            let _ = libc::signal(libc::SIGINT, libc::SIG_DFL);
            if self.restore_sighup {
                let _ = libc::signal(libc::SIGHUP, libc::SIG_DFL);
            }
        }
    }
}

/// Vnode event reported by [`DirWatcher::wait_file_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VnodeEvent {
    /// Watched file was written or extended in place on the same inode.
    Modified,
    /// Watched file was replaced (new inode via atomic rename, or recreated after unlink) and the
    /// watcher has automatically re-armed onto the new file descriptor.
    Replaced,
    /// Watched file was deleted; the parent directory remains watched so recreation will re-arm.
    Deleted,
}

/// Watches a directory or file + parent directory for changes (`EVFILT_VNODE` on macOS, polling
/// fallback on Linux) so reconnecting clients and file-backed tabs wake up without busy-looping.
pub struct DirWatcher {
    #[cfg(target_os = "macos")]
    inner: macos::KqueueDirWatcher,
    #[cfg(not(target_os = "macos"))]
    inner: posix::FallbackDirWatcher,
}

impl DirWatcher {
    /// Opens a watcher on `dir` (must be an existing non-symlink directory).
    pub fn new(dir: &Path) -> Result<Self, CtlError> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self {
                inner: macos::KqueueDirWatcher::new(dir)?,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(Self {
                inner: posix::FallbackDirWatcher::new(dir)?,
            })
        }
    }

    /// Opens an `EVFILT_VNODE` watcher on regular non-symlink `file_path` AND its parent directory.
    ///
    /// Handles in-place writes (`NOTE_WRITE | NOTE_EXTEND`) and automatically re-arms on atomic
    /// temp-rename replacements (`NOTE_RENAME | NOTE_DELETE`) or unlink+recreate via the parent
    /// directory descriptor. Refuses symlinks fail-closed (`O_NOFOLLOW`).
    pub fn watch_file(file_path: &Path) -> Result<Self, CtlError> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self {
                inner: macos::KqueueDirWatcher::watch_file(file_path)?,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(Self {
                inner: posix::FallbackDirWatcher::watch_file(file_path)?,
            })
        }
    }

    /// Waits up to `timeout` for a directory mutation event.
    ///
    /// Returns `Ok(true)` if the directory changed, or `Ok(false)` on timeout.
    pub fn wait_change(&mut self, timeout: Duration) -> Result<bool, CtlError> {
        self.inner.wait_change(timeout)
    }

    /// Waits up to `timeout` for a file mutation, atomic replacement (auto-rearmed), or deletion
    /// on a watcher opened with [`Self::watch_file`].
    ///
    /// Filters out unrelated sibling-file mutations in the parent directory and fails closed with
    /// [`CtlError::SymlinkRefused`] if the target becomes a symlink.
    pub fn wait_file_event(&mut self, timeout: Duration) -> Result<Option<VnodeEvent>, CtlError> {
        self.inner.wait_file_event(timeout)
    }

    /// Re-probes the watched file path and re-arms the file vnode descriptor if its inode changed
    /// or was previously deleted. Returns `Ok(true)` when armed on a live regular file, `Ok(false)`
    /// if the file is currently absent, or `Err(CtlError::SymlinkRefused)` on symlink replacement.
    pub fn rearm(&mut self) -> Result<bool, CtlError> {
        self.inner.rearm()
    }

    /// Returns the currently tracked `(dev, ino)` identity of the watched file, if armed.
    #[must_use]
    pub fn watched_inode(&self) -> Option<(u64, u64)> {
        self.inner.watched_inode()
    }
}

#[cfg(target_os = "macos")]
impl AsRawFd for DirWatcher {
    fn as_raw_fd(&self) -> RawFd {
        self.inner.kq_raw_fd()
    }
}

#[cfg(target_os = "macos")]
impl AsFd for DirWatcher {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.inner.kq_fd()
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::collections::HashMap;
    use std::ffi::CString;
    use std::fs;
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::{PollEvent, PollInterest, VnodeEvent};
    use crate::error::CtlError;
    use crate::stream::set_fd_cloexec;

    const WAKE_IDENT: usize = 0;
    const KEVENT_BATCH_CAP: usize = 64;

    const fn empty_kevent() -> libc::kevent {
        libc::kevent {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        }
    }

    fn to_timespec(timeout: Duration) -> libc::timespec {
        libc::timespec {
            tv_sec: i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(timeout.subsec_nanos()),
        }
    }

    fn apply_changes_with_receipts(
        kq_fd: RawFd,
        changes: &[libc::kevent],
        ignore_delete_missing: bool,
    ) -> Result<[i32; 2], CtlError> {
        let mut results = [0i32; 2];
        if changes.is_empty() {
            return Ok(results);
        }
        let mut receipts = [empty_kevent(); 2];
        let count = changes.len().min(receipts.len());
        let n = loop {
            // SAFETY: `changes` and `receipts` have at least `count` initialized `kevent` slots.
            let rc = unsafe {
                libc::kevent(
                    kq_fd,
                    changes.as_ptr(),
                    count as libc::c_int,
                    receipts.as_mut_ptr(),
                    count as libc::c_int,
                    std::ptr::null(),
                )
            };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(CtlError::io("kevent", err));
            }
            break rc as usize;
        };
        for (idx, ev) in receipts[..n.min(count)].iter().enumerate() {
            if (ev.flags & libc::EV_ERROR) != 0 && ev.data != 0 {
                let errno = i32::try_from(ev.data).unwrap_or(libc::EINVAL);
                let is_delete = changes
                    .get(idx)
                    .is_some_and(|c| (c.flags & libc::EV_DELETE) != 0);
                if ignore_delete_missing && is_delete && matches!(errno, libc::ENOENT | libc::EBADF)
                {
                    continue;
                }
                results[idx] = errno;
            }
        }
        Ok(results)
    }

    fn apply_changes(
        kq_fd: RawFd,
        changes: &[libc::kevent],
        ignore_delete_missing: bool,
    ) -> Result<(), CtlError> {
        let results = apply_changes_with_receipts(kq_fd, changes, ignore_delete_missing)?;
        for errno in results.into_iter().take(changes.len()) {
            if errno != 0 {
                return Err(CtlError::io(
                    "kevent(EV_ERROR)",
                    std::io::Error::from_raw_os_error(errno),
                ));
            }
        }
        Ok(())
    }

    #[derive(Clone)]
    pub(super) struct KqueueWaker {
        kq: Arc<OwnedFd>,
    }

    impl KqueueWaker {
        pub(super) fn wake(&self) -> Result<(), CtlError> {
            let trigger = libc::kevent {
                ident: WAKE_IDENT,
                filter: libc::EVFILT_USER,
                flags: 0,
                fflags: libc::NOTE_TRIGGER,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            loop {
                // SAFETY: `self.kq` is a live kqueue descriptor and `trigger` is a valid stack kevent.
                let rc = unsafe {
                    libc::kevent(
                        self.kq.as_raw_fd(),
                        &trigger,
                        1,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null(),
                    )
                };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(CtlError::io("kevent(EVFILT_USER, NOTE_TRIGGER)", err));
                }
                return Ok(());
            }
        }
    }

    pub(super) struct KqueuePoller {
        kq: Arc<OwnedFd>,
        registered: HashMap<RawFd, PollInterest>,
    }

    impl KqueuePoller {
        pub(super) fn new() -> Result<Self, CtlError> {
            // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
            let kq_raw = unsafe { libc::kqueue() };
            if kq_raw < 0 {
                return Err(CtlError::io("kqueue", std::io::Error::last_os_error()));
            }
            // SAFETY: `kq_raw` is a newly created valid kqueue descriptor.
            let kq = unsafe { OwnedFd::from_raw_fd(kq_raw) };
            set_fd_cloexec(kq.as_raw_fd())?;

            let wake_reg = libc::kevent {
                ident: WAKE_IDENT,
                filter: libc::EVFILT_USER,
                flags: libc::EV_ADD | libc::EV_CLEAR | libc::EV_RECEIPT,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            apply_changes(kq.as_raw_fd(), &[wake_reg], false)?;

            Ok(Self {
                kq: Arc::new(kq),
                registered: HashMap::new(),
            })
        }

        pub(super) fn waker(&self) -> KqueueWaker {
            KqueueWaker {
                kq: Arc::clone(&self.kq),
            }
        }

        pub(super) fn set_interest(
            &mut self,
            fd: RawFd,
            token: usize,
            interest: PollInterest,
        ) -> Result<(), CtlError> {
            self.update_filters(fd, token, Some(interest))
        }

        pub(super) fn deregister(&mut self, fd: RawFd) -> Result<(), CtlError> {
            if !self.registered.contains_key(&fd) {
                return Ok(());
            }
            self.update_filters(fd, 0, None)
        }

        fn update_filters(
            &mut self,
            fd: RawFd,
            token: usize,
            next: Option<PollInterest>,
        ) -> Result<(), CtlError> {
            let prev = self.registered.get(&fd).copied();
            let had_r = prev.is_some_and(PollInterest::wants_read);
            let had_w = prev.is_some_and(PollInterest::wants_write);
            let want_r = next.is_some_and(PollInterest::wants_read);
            let want_w = next.is_some_and(PollInterest::wants_write);

            let mut changes = [empty_kevent(); 2];
            let mut is_read_slot = [false; 2];
            let mut is_add_slot = [false; 2];
            let mut n = 0;

            for (filter, is_read, want, had) in [
                (libc::EVFILT_READ, true, want_r, had_r),
                (libc::EVFILT_WRITE, false, want_w, had_w),
            ] {
                if want {
                    changes[n] = libc::kevent {
                        ident: fd as usize,
                        filter,
                        flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_RECEIPT,
                        fflags: 0,
                        data: 0,
                        udata: token as *mut libc::c_void,
                    };
                    is_read_slot[n] = is_read;
                    is_add_slot[n] = true;
                    n += 1;
                } else if had {
                    changes[n] = libc::kevent {
                        ident: fd as usize,
                        filter,
                        flags: libc::EV_DELETE | libc::EV_RECEIPT,
                        fflags: 0,
                        data: 0,
                        udata: std::ptr::null_mut(),
                    };
                    is_read_slot[n] = is_read;
                    is_add_slot[n] = false;
                    n += 1;
                }
            }

            let receipts = apply_changes_with_receipts(self.kq.as_raw_fd(), &changes[..n], true)?;
            let mut now_r = had_r;
            let mut now_w = had_w;
            let mut first_errno = 0i32;
            for idx in 0..n {
                if receipts[idx] == 0 {
                    if is_read_slot[idx] {
                        now_r = is_add_slot[idx];
                    } else {
                        now_w = is_add_slot[idx];
                    }
                } else if first_errno == 0 {
                    first_errno = receipts[idx];
                }
            }
            match (now_r, now_w) {
                (true, true) => {
                    self.registered.insert(fd, PollInterest::ReadWrite);
                }
                (true, false) => {
                    self.registered.insert(fd, PollInterest::Readable);
                }
                (false, true) => {
                    self.registered.insert(fd, PollInterest::Writable);
                }
                (false, false) => {
                    self.registered.remove(&fd);
                }
            }
            if first_errno != 0 {
                return Err(CtlError::io(
                    "kevent(EV_ERROR)",
                    std::io::Error::from_raw_os_error(first_errno),
                ));
            }
            Ok(())
        }

        pub(super) fn arm_timer(&mut self, token: usize, after: Duration) -> Result<(), CtlError> {
            let ms = isize::try_from(after.as_millis())
                .unwrap_or(isize::MAX)
                .max(1);
            let change = libc::kevent {
                ident: token,
                filter: libc::EVFILT_TIMER,
                flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT | libc::EV_RECEIPT,
                fflags: 0,
                data: ms,
                udata: token as *mut libc::c_void,
            };
            apply_changes(self.kq.as_raw_fd(), &[change], false)
        }

        pub(super) fn disarm_timer(&mut self, token: usize) -> Result<(), CtlError> {
            let change = libc::kevent {
                ident: token,
                filter: libc::EVFILT_TIMER,
                flags: libc::EV_DELETE | libc::EV_RECEIPT,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            apply_changes(self.kq.as_raw_fd(), &[change], true)
        }

        pub(super) fn wait(
            &mut self,
            events: &mut Vec<PollEvent>,
            timeout: Option<Duration>,
        ) -> Result<usize, CtlError> {
            events.clear();
            let mut raw_events = [empty_kevent(); KEVENT_BATCH_CAP];
            let ts = timeout.map(to_timespec);
            let ts_ptr = ts.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
            // SAFETY: `raw_events` is valid stack memory for `KEVENT_BATCH_CAP` items
            // and `ts_ptr` is either null or points to a valid `timespec`.
            let n = unsafe {
                libc::kevent(
                    self.kq.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    raw_events.as_mut_ptr(),
                    raw_events.len() as libc::c_int,
                    ts_ptr,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    return Ok(0);
                }
                return Err(CtlError::io("kevent(wait)", err));
            }
            for ev in &raw_events[..(n as usize)] {
                if (ev.flags & libc::EV_ERROR) != 0 {
                    if ev.data != 0 {
                        events.push(PollEvent {
                            token: ev.udata as usize,
                            hangup: true,
                            ..PollEvent::default()
                        });
                    }
                    continue;
                }
                match ev.filter {
                    libc::EVFILT_USER => events.push(PollEvent {
                        wake: true,
                        ..PollEvent::default()
                    }),
                    libc::EVFILT_TIMER => events.push(PollEvent {
                        token: ev.udata as usize,
                        timer: true,
                        ..PollEvent::default()
                    }),
                    libc::EVFILT_READ => events.push(PollEvent {
                        token: ev.udata as usize,
                        readable: true,
                        hangup: (ev.flags & libc::EV_EOF) != 0,
                        ..PollEvent::default()
                    }),
                    libc::EVFILT_WRITE => events.push(PollEvent {
                        token: ev.udata as usize,
                        writable: true,
                        hangup: (ev.flags & libc::EV_EOF) != 0,
                        ..PollEvent::default()
                    }),
                    _ => {}
                }
            }
            Ok(events.len())
        }
    }

    const VNODE_PARENT_TAG: usize = 1;
    const VNODE_FILE_TAG: usize = 2;
    const DIR_VNODE_FFLAGS: u32 = libc::NOTE_WRITE
        | libc::NOTE_RENAME
        | libc::NOTE_DELETE
        | libc::NOTE_ATTRIB
        | libc::NOTE_EXTEND
        | libc::NOTE_LINK
        | libc::NOTE_REVOKE;
    const FILE_VNODE_FFLAGS: u32 = libc::NOTE_WRITE
        | libc::NOTE_EXTEND
        | libc::NOTE_ATTRIB
        | libc::NOTE_RENAME
        | libc::NOTE_DELETE
        | libc::NOTE_REVOKE;

    fn open_dir_evtonly(dir: &Path) -> Result<OwnedFd, CtlError> {
        let clean = crate::capture::strip_trailing_slashes(dir);
        let c_path =
            CString::new(clean.as_os_str().as_bytes()).map_err(|_| CtlError::InvalidPath {
                path: clean.display().to_string(),
                reason: "directory path contains NUL byte".into(),
            })?;
        // SAFETY: `O_EVTONLY | O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC` opens a non-symlink dir for kqueue only.
        let dir_raw = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_EVTONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if dir_raw < 0 {
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ELOOP) => return Err(CtlError::SymlinkRefused(clean)),
                // macOS returns ENOTDIR (not ELOOP) when O_DIRECTORY | O_NOFOLLOW hits a symlink.
                Some(libc::ENOTDIR)
                    if fs::symlink_metadata(&clean)
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false) =>
                {
                    return Err(CtlError::SymlinkRefused(clean));
                }
                _ => {
                    return Err(CtlError::io(
                        format!("open dir for EVFILT_VNODE {}", clean.display()),
                        err,
                    ));
                }
            }
        }
        // SAFETY: `dir_raw` is a valid newly opened descriptor.
        Ok(unsafe { OwnedFd::from_raw_fd(dir_raw) })
    }

    struct OpenedVnode {
        fd: OwnedFd,
        inode: (u64, u64),
    }

    fn open_file_evtonly(path: &Path) -> Result<Option<OpenedVnode>, CtlError> {
        let clean = crate::capture::strip_trailing_slashes(path);
        let c_path =
            CString::new(clean.as_os_str().as_bytes()).map_err(|_| CtlError::InvalidPath {
                path: clean.display().to_string(),
                reason: "file path contains NUL byte".into(),
            })?;
        // SAFETY: `O_EVTONLY | O_NOFOLLOW | O_CLOEXEC` opens a non-symlink file for kqueue only.
        let raw = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_EVTONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ELOOP) {
                return Err(CtlError::SymlinkRefused(clean));
            }
            if err.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(CtlError::io(
                format!("open file for EVFILT_VNODE {}", clean.display()),
                err,
            ));
        }
        // SAFETY: `raw` is a valid newly opened descriptor owned exclusively here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `fd` is open and `st` points to writable `libc::stat` storage.
        let stat_rc = unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) };
        if stat_rc < 0 {
            return Err(CtlError::io(
                format!("fstat watched file {}", path.display()),
                std::io::Error::last_os_error(),
            ));
        }
        // SAFETY: `fstat` succeeded and initialized `st`.
        let st = unsafe { st.assume_init() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(CtlError::InvalidPath {
                path: path.display().to_string(),
                reason: "watched target is not a regular file".into(),
            });
        }
        let dev = u64::try_from(st.st_dev).unwrap_or(0);
        let ino = st.st_ino;
        Ok(Some(OpenedVnode {
            fd,
            inode: (dev, ino),
        }))
    }

    fn register_vnode_filter(
        kq_fd: RawFd,
        vnode_fd: RawFd,
        fflags: u32,
        tag: usize,
    ) -> Result<(), CtlError> {
        let change = libc::kevent {
            ident: vnode_fd as usize,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR | libc::EV_RECEIPT,
            fflags,
            data: 0,
            udata: tag as *mut libc::c_void,
        };
        apply_changes(kq_fd, &[change], false)
    }

    pub(super) struct KqueueDirWatcher {
        kq: OwnedFd,
        dir_path: PathBuf,
        dir_fd: OwnedFd,
        target_path: Option<PathBuf>,
        file_fd: Option<OwnedFd>,
        tracked_inode: Option<(u64, u64)>,
    }

    impl KqueueDirWatcher {
        pub(super) fn kq_raw_fd(&self) -> RawFd {
            self.kq.as_raw_fd()
        }

        pub(super) fn kq_fd(&self) -> std::os::fd::BorrowedFd<'_> {
            self.kq.as_fd()
        }

        pub(super) fn new(dir: &Path) -> Result<Self, CtlError> {
            let clean_dir = crate::capture::strip_trailing_slashes(dir);
            let dir_fd = open_dir_evtonly(&clean_dir)?;

            // SAFETY: `kqueue()` returns a new fd or -1.
            let kq_raw = unsafe { libc::kqueue() };
            if kq_raw < 0 {
                return Err(CtlError::io("kqueue", std::io::Error::last_os_error()));
            }
            // SAFETY: `kq_raw` is a valid newly opened descriptor.
            let kq = unsafe { OwnedFd::from_raw_fd(kq_raw) };
            set_fd_cloexec(kq.as_raw_fd())?;

            register_vnode_filter(
                kq.as_raw_fd(),
                dir_fd.as_raw_fd(),
                DIR_VNODE_FFLAGS,
                VNODE_PARENT_TAG,
            )?;

            Ok(Self {
                kq,
                dir_path: clean_dir,
                dir_fd,
                target_path: None,
                file_fd: None,
                tracked_inode: None,
            })
        }

        pub(super) fn watch_file(file_path: &Path) -> Result<Self, CtlError> {
            let parent = file_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .ok_or_else(|| CtlError::InvalidPath {
                    path: file_path.display().to_string(),
                    reason: "watched file has no parent directory".into(),
                })?;
            let mut watcher = Self::new(parent)?;
            let Some(OpenedVnode {
                fd: file_fd,
                inode,
            }) = open_file_evtonly(file_path)?
            else {
                return Err(CtlError::io(
                    format!("watch file {}", file_path.display()),
                    std::io::Error::from_raw_os_error(libc::ENOENT),
                ));
            };
            register_vnode_filter(
                watcher.kq.as_raw_fd(),
                file_fd.as_raw_fd(),
                FILE_VNODE_FFLAGS,
                VNODE_FILE_TAG,
            )?;
            watcher.target_path = Some(file_path.to_path_buf());
            watcher.file_fd = Some(file_fd);
            watcher.tracked_inode = Some(inode);
            Ok(watcher)
        }

        pub(super) fn watched_inode(&self) -> Option<(u64, u64)> {
            self.tracked_inode
        }

        pub(super) fn rearm(&mut self) -> Result<bool, CtlError> {
            let Some(ref target) = self.target_path else {
                return Ok(false);
            };
            let target = target.clone();
            // Re-verify parent directory is still a real non-symlink directory before opening leaf.
            match open_dir_evtonly(&self.dir_path) {
                Ok(new_dir_fd) => {
                    register_vnode_filter(
                        self.kq.as_raw_fd(),
                        new_dir_fd.as_raw_fd(),
                        DIR_VNODE_FFLAGS,
                        VNODE_PARENT_TAG,
                    )?;
                    self.dir_fd = new_dir_fd;
                }
                Err(err) => {
                    self.file_fd = None;
                    self.tracked_inode = None;
                    return Err(err);
                }
            }
            match open_file_evtonly(&target) {
                Ok(Some(OpenedVnode {
                    fd: new_fd,
                    inode: new_inode,
                })) => {
                    if self.file_fd.is_some() && self.tracked_inode == Some(new_inode) {
                        return Ok(true);
                    }
                    // Close old descriptor and clear tracked inode first so failure never leaves stale state.
                    self.file_fd = None;
                    self.tracked_inode = None;
                    register_vnode_filter(
                        self.kq.as_raw_fd(),
                        new_fd.as_raw_fd(),
                        FILE_VNODE_FFLAGS,
                        VNODE_FILE_TAG,
                    )?;
                    self.file_fd = Some(new_fd);
                    self.tracked_inode = Some(new_inode);
                    Ok(true)
                }
                Ok(None) => {
                    self.file_fd = None;
                    self.tracked_inode = None;
                    Ok(false)
                }
                Err(err) => {
                    self.file_fd = None;
                    self.tracked_inode = None;
                    Err(err)
                }
            }
        }

        pub(super) fn wait_change(&mut self, timeout: Duration) -> Result<bool, CtlError> {
            let mut ev = empty_kevent();
            let ts = to_timespec(timeout);
            // SAFETY: `ev` and `ts` are valid stack pointers.
            let n =
                unsafe { libc::kevent(self.kq.as_raw_fd(), std::ptr::null(), 0, &mut ev, 1, &ts) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    return Ok(false);
                }
                return Err(CtlError::io("kevent wait_change", err));
            }
            Ok(n > 0)
        }

        pub(super) fn wait_file_event(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<VnodeEvent>, CtlError> {
            let Some(target) = self.target_path.clone() else {
                return Err(CtlError::InvalidParams(
                    "wait_file_event requires a watcher created with DirWatcher::watch_file".into(),
                ));
            };
            let deadline = Instant::now().checked_add(timeout);
            let mut raw_events = [empty_kevent(); 8];

            loop {
                let remaining = match deadline {
                    Some(dl) => dl.saturating_duration_since(Instant::now()),
                    None => timeout,
                };
                let ts = to_timespec(remaining);
                // SAFETY: `raw_events` and `ts` are valid stack buffers.
                let n = unsafe {
                    libc::kevent(
                        self.kq.as_raw_fd(),
                        std::ptr::null(),
                        0,
                        raw_events.as_mut_ptr(),
                        raw_events.len() as libc::c_int,
                        &ts,
                    )
                };
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        if deadline.is_some_and(|dl| Instant::now() >= dl) {
                            return Ok(None);
                        }
                        continue;
                    }
                    return Err(CtlError::io("kevent wait_file_event", err));
                }
                if n == 0 {
                    return Ok(None);
                }

                let mut file_replaced = false;
                let mut file_written = false;
                let mut parent_changed = false;
                let mut parent_replaced = false;
                for ev in &raw_events[..(n as usize)] {
                    let tag = ev.udata as usize;
                    if tag == VNODE_FILE_TAG {
                        if (ev.fflags & (libc::NOTE_RENAME | libc::NOTE_DELETE | libc::NOTE_REVOKE))
                            != 0
                        {
                            file_replaced = true;
                        }
                        if (ev.fflags & (libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_ATTRIB))
                            != 0
                        {
                            file_written = true;
                        }
                    } else if tag == VNODE_PARENT_TAG {
                        if (ev.fflags & (libc::NOTE_RENAME | libc::NOTE_DELETE | libc::NOTE_REVOKE))
                            != 0
                        {
                            parent_replaced = true;
                        }
                        if (ev.fflags
                            & (libc::NOTE_WRITE
                                | libc::NOTE_EXTEND
                                | libc::NOTE_LINK
                                | libc::NOTE_ATTRIB))
                            != 0
                        {
                            parent_changed = true;
                        }
                    }
                }

                if parent_replaced {
                    match open_dir_evtonly(&self.dir_path) {
                        Ok(new_dir_fd) => {
                            register_vnode_filter(
                                self.kq.as_raw_fd(),
                                new_dir_fd.as_raw_fd(),
                                DIR_VNODE_FFLAGS,
                                VNODE_PARENT_TAG,
                            )?;
                            self.dir_fd = new_dir_fd;
                        }
                        Err(err @ CtlError::SymlinkRefused(_)) => {
                            self.file_fd = None;
                            self.tracked_inode = None;
                            return Err(err);
                        }
                        Err(CtlError::Io { ref source, .. })
                            if source.kind() == std::io::ErrorKind::NotFound =>
                        {
                            self.file_fd = None;
                            self.tracked_inode = None;
                            return Ok(Some(VnodeEvent::Deleted));
                        }
                        Err(err) => {
                            self.file_fd = None;
                            self.tracked_inode = None;
                            return Err(err);
                        }
                    }
                }

                if file_replaced || parent_changed || parent_replaced || self.file_fd.is_none() {
                    match open_file_evtonly(&target) {
                        Ok(Some(OpenedVnode {
                            fd: new_fd,
                            inode: new_inode,
                        })) => {
                            let inode_changed = self.tracked_inode != Some(new_inode);
                            if inode_changed || file_replaced || self.file_fd.is_none() {
                                self.file_fd = None;
                                self.tracked_inode = None;
                                register_vnode_filter(
                                    self.kq.as_raw_fd(),
                                    new_fd.as_raw_fd(),
                                    FILE_VNODE_FFLAGS,
                                    VNODE_FILE_TAG,
                                )?;
                                self.file_fd = Some(new_fd);
                                self.tracked_inode = Some(new_inode);
                                return Ok(Some(VnodeEvent::Replaced));
                            }
                            drop(new_fd);
                            if file_written {
                                return Ok(Some(VnodeEvent::Modified));
                            }
                        }
                        Ok(None) => {
                            let was_present = self.tracked_inode.take().is_some();
                            self.file_fd = None;
                            if was_present || file_replaced {
                                return Ok(Some(VnodeEvent::Deleted));
                            }
                        }
                        Err(err) => {
                            self.file_fd = None;
                            self.tracked_inode = None;
                            return Err(err);
                        }
                    }
                } else if file_written {
                    return Ok(Some(VnodeEvent::Modified));
                }

                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Ok(None);
                }
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod posix {
    use std::collections::HashMap;
    use std::fs;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime};

    use super::{PollEvent, PollInterest, VnodeEvent};
    use crate::error::CtlError;
    use crate::stream::set_fd_cloexec;

    fn set_nonblocking(fd: RawFd) -> Result<(), CtlError> {
        // SAFETY: `F_GETFL` takes no extra args on an open descriptor.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(CtlError::io(
                "fcntl(F_GETFL)",
                std::io::Error::last_os_error(),
            ));
        }
        // SAFETY: sets `O_NONBLOCK` on the open descriptor.
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(CtlError::io(
                "fcntl(F_SETFL, O_NONBLOCK)",
                std::io::Error::last_os_error(),
            ));
        }
        Ok(())
    }

    #[derive(Clone)]
    pub(super) struct PipeWaker {
        write_fd: Arc<OwnedFd>,
    }

    impl PipeWaker {
        pub(super) fn wake(&self) -> Result<(), CtlError> {
            let byte: u8 = 1;
            loop {
                // SAFETY: `write_fd` is a valid non-blocking pipe write end and `&byte` is 1 readable byte.
                let rc = unsafe {
                    libc::write(
                        self.write_fd.as_raw_fd(),
                        (&byte as *const u8).cast::<libc::c_void>(),
                        1,
                    )
                };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    if err.kind() == std::io::ErrorKind::WouldBlock {
                        return Ok(());
                    }
                    return Err(CtlError::io("wake pipe write", err));
                }
                return Ok(());
            }
        }
    }

    pub(super) struct PollPoller {
        wake_read: OwnedFd,
        wake_write: Arc<OwnedFd>,
        entries: HashMap<RawFd, (usize, PollInterest)>,
        timers: HashMap<usize, Instant>,
        pollfds: Vec<libc::pollfd>,
        tokens: Vec<usize>,
    }

    impl PollPoller {
        pub(super) fn new() -> Result<Self, CtlError> {
            let mut fds = [-1 as libc::c_int; 2];
            // SAFETY: `fds` points to 2 writable `c_int` slots for `pipe(2)`.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
                return Err(CtlError::io("pipe", std::io::Error::last_os_error()));
            }
            // SAFETY: both ends returned by `pipe(2)` are valid new descriptors.
            let (wake_read, wake_write) =
                unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
            set_fd_cloexec(wake_read.as_raw_fd())?;
            set_fd_cloexec(wake_write.as_raw_fd())?;
            set_nonblocking(wake_read.as_raw_fd())?;
            set_nonblocking(wake_write.as_raw_fd())?;

            Ok(Self {
                wake_read,
                wake_write: Arc::new(wake_write),
                entries: HashMap::new(),
                timers: HashMap::new(),
                pollfds: Vec::new(),
                tokens: Vec::new(),
            })
        }

        pub(super) fn waker(&self) -> PipeWaker {
            PipeWaker {
                write_fd: Arc::clone(&self.wake_write),
            }
        }

        pub(super) fn set_interest(
            &mut self,
            fd: RawFd,
            token: usize,
            interest: PollInterest,
        ) -> Result<(), CtlError> {
            self.entries.insert(fd, (token, interest));
            Ok(())
        }

        pub(super) fn deregister(&mut self, fd: RawFd) -> Result<(), CtlError> {
            self.entries.remove(&fd);
            Ok(())
        }

        pub(super) fn arm_timer(&mut self, token: usize, after: Duration) -> Result<(), CtlError> {
            let deadline = Instant::now() + after.max(Duration::from_millis(1));
            self.timers.insert(token, deadline);
            Ok(())
        }

        pub(super) fn disarm_timer(&mut self, token: usize) -> Result<(), CtlError> {
            self.timers.remove(&token);
            Ok(())
        }

        pub(super) fn wait(
            &mut self,
            events: &mut Vec<PollEvent>,
            timeout: Option<Duration>,
        ) -> Result<usize, CtlError> {
            events.clear();
            let now = Instant::now();
            let next_timer = self.timers.values().copied().min();
            let eff_timeout = match (timeout, next_timer) {
                (Some(t), Some(dl)) => Some(t.min(dl.saturating_duration_since(now))),
                (Some(t), None) => Some(t),
                (None, Some(dl)) => Some(dl.saturating_duration_since(now)),
                (None, None) => None,
            };
            let timeout_ms: libc::c_int = match eff_timeout {
                None => -1,
                Some(d) if d.is_zero() => 0,
                Some(d) => libc::c_int::try_from(d.as_millis())
                    .unwrap_or(libc::c_int::MAX)
                    .max(1),
            };

            self.pollfds.clear();
            self.tokens.clear();
            self.pollfds.push(libc::pollfd {
                fd: self.wake_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            self.tokens.push(0);
            for (&fd, &(token, interest)) in &self.entries {
                let mut ev: libc::c_short = 0;
                if interest.wants_read() {
                    ev |= libc::POLLIN;
                }
                if interest.wants_write() {
                    ev |= libc::POLLOUT;
                }
                self.pollfds.push(libc::pollfd {
                    fd,
                    events: ev,
                    revents: 0,
                });
                self.tokens.push(token);
            }

            // SAFETY: `self.pollfds` is a valid contiguous buffer of `nfds` `pollfd` entries.
            let rc = unsafe {
                libc::poll(
                    self.pollfds.as_mut_ptr(),
                    self.pollfds.len() as libc::nfds_t,
                    timeout_ms,
                )
            };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted {
                    return Err(CtlError::io("poll", err));
                }
            } else if rc > 0 {
                if (self.pollfds[0].revents & libc::POLLIN) != 0 {
                    let mut drain = [0u8; 64];
                    loop {
                        // SAFETY: `wake_read` is non-blocking and `drain` is writable.
                        let r = unsafe {
                            libc::read(
                                self.wake_read.as_raw_fd(),
                                drain.as_mut_ptr().cast::<libc::c_void>(),
                                drain.len(),
                            )
                        };
                        if r <= 0 {
                            break;
                        }
                    }
                    events.push(PollEvent {
                        wake: true,
                        ..PollEvent::default()
                    });
                }
                for (pfd, &token) in self.pollfds.iter().skip(1).zip(self.tokens.iter().skip(1)) {
                    if pfd.revents == 0 {
                        continue;
                    }
                    let readable = (pfd.revents & libc::POLLIN) != 0;
                    let writable = (pfd.revents & libc::POLLOUT) != 0;
                    let hangup =
                        (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0;
                    events.push(PollEvent {
                        token,
                        readable,
                        writable,
                        hangup,
                        ..PollEvent::default()
                    });
                }
            }

            let after = Instant::now();
            self.timers.retain(|&token, &mut dl| {
                if dl <= after {
                    events.push(PollEvent {
                        token,
                        timer: true,
                        ..PollEvent::default()
                    });
                    false
                } else {
                    true
                }
            });

            Ok(events.len())
        }
    }

    type FallbackFileStamp = (i64, i64, i64, i64, u64);

    fn file_stamp(meta: &fs::Metadata) -> FallbackFileStamp {
        (
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
            meta.len(),
        )
    }

    pub(super) struct FallbackDirWatcher {
        dir: PathBuf,
        last_modified: Option<SystemTime>,
        target_path: Option<PathBuf>,
        tracked_inode: Option<(u64, u64)>,
        tracked_file_stamp: Option<FallbackFileStamp>,
    }

    impl FallbackDirWatcher {
        pub(super) fn new(dir: &Path) -> Result<Self, CtlError> {
            let clean = crate::capture::strip_trailing_slashes(dir);
            let meta = fs::symlink_metadata(&clean)
                .map_err(|err| CtlError::io(format!("lstat {}", clean.display()), err))?;
            if meta.file_type().is_symlink() {
                return Err(CtlError::SymlinkRefused(clean));
            }
            if !meta.is_dir() {
                return Err(CtlError::InvalidPath {
                    path: clean.display().to_string(),
                    reason: "watched path is not a directory".into(),
                });
            }
            Ok(Self {
                dir: clean,
                last_modified: meta.modified().ok(),
                target_path: None,
                tracked_inode: None,
                tracked_file_stamp: None,
            })
        }

        pub(super) fn watch_file(file_path: &Path) -> Result<Self, CtlError> {
            let clean = crate::capture::strip_trailing_slashes(file_path);
            let parent = clean
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .ok_or_else(|| CtlError::InvalidPath {
                    path: clean.display().to_string(),
                    reason: "watched file has no parent directory".into(),
                })?;
            let mut watcher = Self::new(parent)?;
            let meta = fs::symlink_metadata(&clean)
                .map_err(|err| CtlError::io(format!("lstat {}", clean.display()), err))?;
            if meta.file_type().is_symlink() {
                return Err(CtlError::SymlinkRefused(clean));
            }
            if !meta.is_file() {
                return Err(CtlError::InvalidPath {
                    path: clean.display().to_string(),
                    reason: "watched target is not a regular file".into(),
                });
            }
            watcher.target_path = Some(clean);
            watcher.tracked_inode = Some((meta.dev(), meta.ino()));
            watcher.tracked_file_stamp = Some(file_stamp(&meta));
            Ok(watcher)
        }

        pub(super) fn watched_inode(&self) -> Option<(u64, u64)> {
            self.tracked_inode
        }

        fn verify_parent_dir(&self) -> Result<(), CtlError> {
            let dir_meta = fs::symlink_metadata(&self.dir)
                .map_err(|err| CtlError::io(format!("lstat {}", self.dir.display()), err))?;
            if dir_meta.file_type().is_symlink() {
                return Err(CtlError::SymlinkRefused(self.dir.clone()));
            }
            if !dir_meta.is_dir() {
                return Err(CtlError::InvalidPath {
                    path: self.dir.display().to_string(),
                    reason: "watched parent is not a directory".into(),
                });
            }
            Ok(())
        }

        pub(super) fn rearm(&mut self) -> Result<bool, CtlError> {
            let Some(ref target) = self.target_path else {
                return Ok(false);
            };
            if let Err(err) = self.verify_parent_dir() {
                self.tracked_inode = None;
                self.tracked_file_stamp = None;
                return Err(err);
            }
            match fs::symlink_metadata(target) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        self.tracked_inode = None;
                        self.tracked_file_stamp = None;
                        return Err(CtlError::SymlinkRefused(target.clone()));
                    }
                    if !meta.is_file() {
                        self.tracked_inode = None;
                        self.tracked_file_stamp = None;
                        return Err(CtlError::InvalidPath {
                            path: target.display().to_string(),
                            reason: "watched target is not a regular file".into(),
                        });
                    }
                    self.tracked_inode = Some((meta.dev(), meta.ino()));
                    self.tracked_file_stamp = Some(file_stamp(&meta));
                    Ok(true)
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    self.tracked_inode = None;
                    self.tracked_file_stamp = None;
                    Ok(false)
                }
                Err(err) => Err(CtlError::io(format!("lstat {}", target.display()), err)),
            }
        }

        pub(super) fn wait_change(&mut self, timeout: Duration) -> Result<bool, CtlError> {
            let deadline = Instant::now().checked_add(timeout);
            let step = Duration::from_millis(25);
            loop {
                if let Ok(meta) = fs::symlink_metadata(&self.dir) {
                    let cur = meta.modified().ok();
                    if cur != self.last_modified {
                        self.last_modified = cur;
                        return Ok(true);
                    }
                }
                let sleep_for = match deadline {
                    Some(dl) => {
                        let now = Instant::now();
                        if now >= dl {
                            return Ok(false);
                        }
                        dl.saturating_duration_since(now).min(step)
                    }
                    None => step,
                };
                std::thread::sleep(sleep_for);
            }
        }

        pub(super) fn wait_file_event(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<VnodeEvent>, CtlError> {
            let Some(target) = self.target_path.clone() else {
                return Err(CtlError::InvalidParams(
                    "wait_file_event requires a watcher created with DirWatcher::watch_file".into(),
                ));
            };
            let deadline = Instant::now().checked_add(timeout);
            let step = Duration::from_millis(20);
            loop {
                if let Err(err) = self.verify_parent_dir() {
                    self.tracked_inode = None;
                    self.tracked_file_stamp = None;
                    return Err(err);
                }
                match fs::symlink_metadata(&target) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            self.tracked_inode = None;
                            self.tracked_file_stamp = None;
                            return Err(CtlError::SymlinkRefused(target));
                        }
                        if !meta.is_file() {
                            self.tracked_inode = None;
                            self.tracked_file_stamp = None;
                            return Err(CtlError::InvalidPath {
                                path: target.display().to_string(),
                                reason: "watched target is not a regular file".into(),
                            });
                        }
                        let cur_inode = (meta.dev(), meta.ino());
                        let cur_stamp = file_stamp(&meta);
                        if self.tracked_inode != Some(cur_inode) {
                            self.tracked_inode = Some(cur_inode);
                            self.tracked_file_stamp = Some(cur_stamp);
                            return Ok(Some(VnodeEvent::Replaced));
                        }
                        if self.tracked_file_stamp != Some(cur_stamp) {
                            self.tracked_file_stamp = Some(cur_stamp);
                            return Ok(Some(VnodeEvent::Modified));
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        if self.tracked_inode.take().is_some() {
                            self.tracked_file_stamp = None;
                            return Ok(Some(VnodeEvent::Deleted));
                        }
                    }
                    Err(err) => return Err(CtlError::io(format!("lstat {}", target.display()), err)),
                }
                let sleep_for = match deadline {
                    Some(dl) => {
                        let now = Instant::now();
                        if now >= dl {
                            return Ok(None);
                        }
                        dl.saturating_duration_since(now).min(step)
                    }
                    None => step,
                };
                std::thread::sleep(sleep_for);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    use super::{
        EventReactor, FdPoller, PollEvent, PollInterest, SplitStream, WakePipe, drain_wake_fd,
        wait_ready, wake_raw_fd,
    };
    use crate::error::CtlError;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn split_tolerates_peer_closed_errnos_and_drains_buffered_bytes() -> TestResult {
        for errno in [libc::ENOTCONN, libc::EINVAL] {
            let (local, mut peer) = UnixStream::pair()?;
            peer.write_all(b"buffered")?;
            drop(peer);

            let mut split = SplitStream::split_with(local, |_| {
                Err(CtlError::io(
                    "setsockopt(SO_NOSIGPIPE)",
                    std::io::Error::from_raw_os_error(errno),
                ))
            })?;
            let mut buf = [0u8; 8];
            split.reader.read_exact(&mut buf)?;
            assert_eq!(&buf, b"buffered");
        }
        Ok(())
    }

    #[test]
    fn split_rejects_non_peer_closed_nosigpipe_errors() -> TestResult {
        let (local, _peer) = UnixStream::pair()?;
        let err = match SplitStream::split_with(local, |_| {
            Err(CtlError::io(
                "setsockopt(SO_NOSIGPIPE)",
                std::io::Error::from_raw_os_error(libc::EBADF),
            ))
        }) {
            Ok(_) => return Err("expected EBADF from set_nosigpipe to fail closed".into()),
            Err(err) => err,
        };
        assert!(matches!(
            err,
            CtlError::Io { ref context, ref source }
                if context == "setsockopt(SO_NOSIGPIPE)"
                    && source.raw_os_error() == Some(libc::EBADF)
        ));
        Ok(())
    }

    #[test]
    fn wait_ready_poll_detects_readable_writable_hangup_timeout_and_ebadf() -> TestResult {
        let (a, mut b) = UnixStream::pair()?;

        // Sub-millisecond non-zero timeout does not error and returns idle cleanly.
        let sub_ms = wait_ready(
            a.as_raw_fd(),
            PollInterest::Readable,
            Duration::from_micros(100),
        )?;
        assert!(!sub_ms.readable && !sub_ms.hangup);

        // Timeout when nothing is readable.
        let idle = wait_ready(
            a.as_raw_fd(),
            PollInterest::Readable,
            Duration::from_millis(10),
        )?;
        assert!(!idle.readable && !idle.hangup);

        // Writable immediately on fresh socketpair.
        let writable = wait_ready(
            a.as_raw_fd(),
            PollInterest::Writable,
            Duration::from_millis(50),
        )?;
        assert!(writable.writable);

        // Readable after peer writes.
        b.write_all(b"ping")?;
        let readable = wait_ready(
            a.as_raw_fd(),
            PollInterest::Readable,
            Duration::from_millis(50),
        )?;
        assert!(readable.readable);

        // Hangup after peer drops.
        drop(b);
        let mut drain = [0u8; 4];
        (&a).read_exact(&mut drain)?;
        let hup = wait_ready(
            a.as_raw_fd(),
            PollInterest::Readable,
            Duration::from_millis(50),
        )?;
        assert!(hup.hangup || hup.readable);

        // Invalid negative fd and closed fd both fail closed with EBADF.
        let err_neg = wait_ready(-1, PollInterest::Readable, Duration::from_millis(10));
        assert!(matches!(
            err_neg,
            Err(CtlError::Io { ref source, .. }) if source.raw_os_error() == Some(libc::EBADF)
        ));
        let closed_fd = a.as_raw_fd();
        drop(a);
        let err_closed = wait_ready(closed_fd, PollInterest::Readable, Duration::from_millis(10));
        assert!(matches!(
            err_closed,
            Err(CtlError::Io { ref source, .. }) if source.raw_os_error() == Some(libc::EBADF)
        ));
        Ok(())
    }

    #[test]
    fn fd_poller_wakes_immediately_on_user_waker_read_write_and_timer() -> TestResult {
        let mut poller = FdPoller::new()?;
        let waker = poller.waker();
        let (mut a, mut b) = UnixStream::pair()?;
        a.set_nonblocking(true)?;
        b.set_nonblocking(true)?;

        // 1. Cross-thread EVFILT_USER / wake-pipe wakeup from indefinite wait (`None` timeout).
        let waker_clone = waker.clone();
        let wake_thread = std::thread::spawn(move || -> Result<(), String> {
            std::thread::sleep(Duration::from_millis(20));
            waker_clone.wake().map_err(|e| e.to_string())
        });
        let mut events: Vec<PollEvent> = Vec::new();
        let started = Instant::now();
        let n = poller.wait(&mut events, None)?;
        assert!(n >= 1);
        assert!(events.iter().any(|e| e.wake));
        assert!(started.elapsed() < Duration::from_secs(2));
        wake_thread.join().map_err(|_| "wake thread panicked")??;

        // 2. Register EVFILT_READ and verify delivery + token.
        const TOK_A: usize = 42;
        poller.register(a.as_raw_fd(), TOK_A, PollInterest::Readable)?;
        assert_eq!(
            poller.wait(&mut events, Some(Duration::from_millis(10)))?,
            0
        );

        b.write_all(b"hello")?;
        let n = poller.wait(&mut events, Some(Duration::from_millis(200)))?;
        assert!(n >= 1);
        assert!(events.iter().any(|e| e.token == TOK_A && e.readable));
        let mut buf = [0u8; 5];
        a.read_exact(&mut buf)?;
        assert_eq!(&buf, b"hello");

        // 3. On-demand EVFILT_WRITE arm + disarm, plus re-register narrowing removes stale write filter.
        poller.modify(a.as_raw_fd(), TOK_A, PollInterest::ReadWrite)?;
        let n = poller.wait(&mut events, Some(Duration::from_millis(200)))?;
        assert!(n >= 1);
        assert!(events.iter().any(|e| e.token == TOK_A && e.writable));

        poller.register(a.as_raw_fd(), TOK_A, PollInterest::Readable)?;
        assert_eq!(
            poller.wait(&mut events, Some(Duration::from_millis(15)))?,
            0,
            "re-registering with narrowed Readable interest must remove EVFILT_WRITE"
        );

        // 4. Oneshot EVFILT_TIMER arm, reset/extend, fire once, and disarm.
        const TIMER_TOK: usize = 9900;
        poller.arm_timer(TIMER_TOK, Duration::from_millis(25))?;
        // Resetting the same timer extends its deadline cleanly.
        poller.arm_timer(TIMER_TOK, Duration::from_millis(35))?;
        let n = poller.wait(&mut events, Some(Duration::from_millis(500)))?;
        assert!(n >= 1);
        assert!(events.iter().any(|e| e.token == TIMER_TOK && e.timer));
        // Oneshot: must not fire a second time when idle.
        assert_eq!(
            poller.wait(&mut events, Some(Duration::from_millis(40)))?,
            0
        );

        // Armed then disarmed timer must not fire.
        poller.arm_timer(TIMER_TOK, Duration::from_millis(20))?;
        poller.disarm_timer(TIMER_TOK)?;
        assert_eq!(
            poller.wait(&mut events, Some(Duration::from_millis(50)))?,
            0
        );

        // 5. Negative fd rejected fail-closed with EBADF on both register and modify.
        assert!(matches!(
            poller.register(-1, 1, PollInterest::Readable),
            Err(CtlError::Io { ref source, .. }) if source.raw_os_error() == Some(libc::EBADF)
        ));
        assert!(matches!(
            poller.modify(-1, 1, PollInterest::Readable),
            Err(CtlError::Io { ref source, .. }) if source.raw_os_error() == Some(libc::EBADF)
        ));

        // 6. Hangup delivery on peer close, then clean deregister before close.
        drop(b);
        let n = poller.wait(&mut events, Some(Duration::from_millis(200)))?;
        assert!(n >= 1);
        assert!(
            events
                .iter()
                .any(|e| e.token == TOK_A && (e.hangup || e.readable))
        );
        poller.deregister(a.as_raw_fd())?;
        drop(a);

        // Disarming an already-absent timer and deregistering an already-absent fd are no-ops.
        poller.disarm_timer(TIMER_TOK)?;
        poller.deregister(-1)?;
        Ok(())
    }

    #[test]
    fn event_reactor_and_wake_pipe_support_indefinite_wait_and_nested_kqueue() -> TestResult {
        let mut reactor = EventReactor::new()?;
        let wake_pipe = WakePipe::new()?;
        const TOK_WAKE_PIPE: usize = 101;
        reactor.register_read(wake_pipe.read_fd(), TOK_WAKE_PIPE)?;

        // Async-signal-safe `wake_raw_fd` wakes an indefinite reactor wait immediately.
        let raw_w = wake_pipe.raw_write_fd();
        let waker_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            wake_raw_fd(raw_w);
        });
        let mut events = Vec::new();
        let started = Instant::now();
        let n = reactor.wait_indefinite(&mut events)?;
        assert!(n >= 1);
        assert!(
            events
                .iter()
                .any(|e| e.token == TOK_WAKE_PIPE && e.readable)
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(reactor.wakeups(), 1);
        assert!(wake_pipe.drain());
        assert!(!drain_wake_fd(wake_pipe.read_fd()));
        waker_thread.join().map_err(|_| "wake thread panicked")?;

        // Negative fds are safe no-ops for raw wake/drain helpers, and wake_raw_fd preserves errno.
        #[cfg(target_os = "macos")]
        {
            unsafe {
                *libc::__error() = libc::EACCES;
            }
            wake_raw_fd(999_999);
            assert_eq!(
                unsafe { *libc::__error() },
                libc::EACCES,
                "wake_raw_fd must preserve thread-local errno in signal handlers"
            );
        }
        wake_raw_fd(-1);
        assert!(!drain_wake_fd(-1));

        // On macOS, registering an inner `kqueue` fd (e.g. `EVFILT_PROC`) in `EventReactor`
        // wakes an indefinite wait immediately when the watched process exits.
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::{FromRawFd, OwnedFd};
            use std::process::Stdio;
            let raw_inner = unsafe { libc::kqueue() };
            assert!(raw_inner >= 0);
            let inner_kq = unsafe { OwnedFd::from_raw_fd(raw_inner) };
            const TOK_INNER_KQ: usize = 202;
            reactor.register_read(inner_kq.as_raw_fd(), TOK_INNER_KQ)?;

            // Use `/bin/cat` with piped stdin so the child stays alive deterministically until
            // stdin is dropped (zero `ESRCH` race).
            let mut child = std::process::Command::new("/bin/cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            let child_stdin = child.stdin.take();
            let child_pid = child.id() as usize;
            let mut change: libc::kevent = unsafe { std::mem::zeroed() };
            change.ident = child_pid;
            change.filter = libc::EVFILT_PROC;
            change.flags = libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT;
            change.fflags = libc::NOTE_EXIT;
            let rc = unsafe {
                libc::kevent(
                    inner_kq.as_raw_fd(),
                    &change,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
            assert!(
                rc >= 0,
                "EVFILT_PROC registration on live /bin/cat must succeed"
            );
            drop(child_stdin);
            let n = reactor.wait(&mut events, Some(Duration::from_secs(2)))?;
            assert!(n >= 1);
            assert!(events.iter().any(|e| e.token == TOK_INNER_KQ && e.readable));
            let _ = child.wait();
            reactor.deregister(inner_kq.as_raw_fd())?;
        }

        reactor.deregister(wake_pipe.read_fd())?;
        Ok(())
    }

    #[test]
    fn signal_wake_wakes_indefinite_fd_poller_under_50ms_and_resets_on_drop() -> TestResult {
        use std::sync::atomic::Ordering;

        let signal_wake = super::SignalWake::install()?;
        assert!(!signal_wake.is_stop_requested());

        let mut poller = FdPoller::new()?;
        const TOK_SIG: usize = 77;
        poller.register_read(signal_wake.read_fd(), TOK_SIG)?;

        let waker = signal_wake.waker();
        let stop_flag = signal_wake.stop_flag();
        let trigger_at = std::sync::Arc::new(std::sync::Mutex::new(None::<Instant>));
        let trigger_writer = std::sync::Arc::clone(&trigger_at);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            if let Ok(mut slot) = trigger_writer.lock() {
                *slot = Some(Instant::now());
            }
            stop_flag.store(true, Ordering::SeqCst);
            let _ = waker.wake();
        });

        let mut events = Vec::new();
        let n = poller.wait_indefinite(&mut events)?;
        let elapsed = trigger_at
            .lock()
            .ok()
            .and_then(|g| *g)
            .map(|t| t.elapsed())
            .ok_or("missing trigger time")?;
        assert!(n >= 1);
        assert!(events.iter().any(|e| e.token == TOK_SIG && e.readable));
        assert!(signal_wake.is_stop_requested());
        assert_eq!(poller.wakeups(), 1);
        assert!(
            elapsed < Duration::from_millis(50),
            "SignalWake wake latency {elapsed:?} exceeded 50ms"
        );
        assert!(signal_wake.drain());

        handle.join().map_err(|_| "trigger thread panicked")?;
        poller.deregister(signal_wake.read_fd())?;
        drop(signal_wake);
        assert_eq!(super::SIGNAL_WAKE_WRITE_FD.load(Ordering::Acquire), -1);
        Ok(())
    }

    #[test]
    fn dir_watcher_watch_file_rearms_across_atomic_rename_delete_and_refuses_symlinks()
    -> TestResult {
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!(
            "owo-ctl-vnode-watch-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;

        let target = dir.join("sheet.mmd");
        fs::write(&target, "a = 1\n")?;

        let mut watcher = super::DirWatcher::watch_file(&target)?;
        let inode1 = watcher.watched_inode().ok_or("missing initial inode")?;

        // Sibling file write must not spuriously trigger wait_file_event.
        fs::write(dir.join("unrelated.txt"), "noise")?;
        assert_eq!(watcher.wait_file_event(Duration::from_millis(35))?, None);

        // In-place write triggers Modified on same inode.
        fs::write(&target, "a = 2\n")?;
        assert_eq!(
            watcher.wait_file_event(Duration::from_secs(1))?,
            Some(super::VnodeEvent::Modified)
        );
        assert_eq!(watcher.watched_inode(), Some(inode1));

        // Atomic temp-rename triggers Replaced and re-arms onto NEW inode.
        let tmp = dir.join(".sheet.mmd.tmp");
        fs::write(&tmp, "a = 3\n")?;
        fs::rename(&tmp, &target)?;
        assert_eq!(
            watcher.wait_file_event(Duration::from_secs(1))?,
            Some(super::VnodeEvent::Replaced)
        );
        let inode2 = watcher.watched_inode().ok_or("missing rearmed inode")?;
        assert_ne!(inode2, inode1);

        // Subsequent in-place write on NEW inode still fires!
        fs::write(&target, "a = 4\n")?;
        assert_eq!(
            watcher.wait_file_event(Duration::from_secs(1))?,
            Some(super::VnodeEvent::Modified)
        );

        // Delete followed by recreate fires Deleted then Replaced.
        fs::remove_file(&target)?;
        assert_eq!(
            watcher.wait_file_event(Duration::from_secs(1))?,
            Some(super::VnodeEvent::Deleted)
        );
        assert_eq!(watcher.watched_inode(), None);
        fs::write(&target, "a = 5\n")?;
        assert_eq!(
            watcher.wait_file_event(Duration::from_secs(1))?,
            Some(super::VnodeEvent::Replaced)
        );
        assert!(watcher.watched_inode().is_some());

        // Symlink replacement fails closed with SymlinkRefused.
        let victim = dir.join("victim.txt");
        fs::write(&victim, "secret")?;
        fs::remove_file(&target)?;
        symlink(&victim, &target)?;
        let sym_err = watcher.wait_file_event(Duration::from_secs(1));
        assert!(matches!(sym_err, Err(CtlError::SymlinkRefused(_))));

        // Direct watch_file on symlink, directory, and missing file all fail closed.
        let direct_sym = super::DirWatcher::watch_file(&target);
        assert!(matches!(direct_sym, Err(CtlError::SymlinkRefused(_))));
        let watch_dir_err = super::DirWatcher::watch_file(&dir);
        assert!(matches!(watch_dir_err, Err(CtlError::InvalidPath { .. })));
        let watch_missing = super::DirWatcher::watch_file(&dir.join("absent.mmd"));
        assert!(watch_missing.is_err());

        // Dir-only watcher refuses wait_file_event cleanly with InvalidParams.
        let mut dir_only = super::DirWatcher::new(&dir)?;
        assert!(matches!(
            dir_only.wait_file_event(Duration::from_millis(5)),
            Err(CtlError::InvalidParams(_))
        ));

        // Parent directory replaced by symlink fails closed on BOTH wait_file_event and rearm.
        let sub = dir.join("sub");
        let evil = dir.join("evil");
        fs::create_dir_all(&sub)?;
        fs::create_dir_all(&evil)?;
        let sub_file = sub.join("sheet.mmd");
        fs::write(&sub_file, "ok = 1\n")?;
        fs::write(evil.join("sheet.mmd"), "evil = 2\n")?;

        let mut parent_watcher = super::DirWatcher::watch_file(&sub_file)?;
        assert!(parent_watcher.rearm()?);
        let moved_sub = dir.join("sub_old");
        fs::rename(&sub, &moved_sub)?;
        symlink(&evil, &sub)?;
        let parent_sym_err = parent_watcher.wait_file_event(Duration::from_secs(1));
        assert!(
            matches!(parent_sym_err, Err(CtlError::SymlinkRefused(_))),
            "parent dir symlink swap must fail closed, got {parent_sym_err:?}"
        );
        let rearm_sym_err = parent_watcher.rearm();
        assert!(
            matches!(rearm_sym_err, Err(CtlError::SymlinkRefused(_))),
            "rearm after parent dir symlink swap must fail closed, got {rearm_sym_err:?}"
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
