//! Persistent zero-idle-CPU event reactor for `owod` (`kqueue` on macOS with `EVFILT_READ`,
//! on-demand `EVFILT_WRITE`, `EVFILT_USER` cross-thread wake, and one-shot `EVFILT_TIMER`;
//! POSIX `poll(2)` + wake-pipe fallback elsewhere).

use std::os::fd::RawFd;
use std::time::Duration;

use owo_ctl::CtlError;

/// Reactor token reserved for cross-thread wakeups (`EVFILT_USER` on macOS).
pub const TOKEN_WAKE: usize = 0;

/// Reactor token reserved for the listening `AF_UNIX` socket.
pub const TOKEN_LISTENER: usize = 1;

/// Reactor token reserved for the nested `ProcExitWatcher` `kqueue` descriptor (`EVFILT_PROC`).
pub const TOKEN_PROC_WATCHER: usize = 2;

/// Reactor token reserved for on-demand one-shot `EVFILT_TIMER` deadline wakeups.
pub const TOKEN_TIMER: usize = 3;

/// First token value allocated to connected peer sockets.
pub const TOKEN_PEER_BASE: usize = 16;

/// Event surfaced by [`Reactor::wait`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReactorEvent {
    Wake,
    ListenerReadable,
    ProcWatcherReadable,
    TimerExpired,
    Peer {
        token: usize,
        readable: bool,
        writable: bool,
        eof: bool,
    },
}

/// Thread-safe handle that wakes a sleeping [`Reactor`] immediately without polling.
#[derive(Clone)]
pub struct ReactorWaker {
    #[cfg(target_os = "macos")]
    inner: macos::KqueueWaker,
    #[cfg(not(target_os = "macos"))]
    inner: posix::PollWaker,
}

impl ReactorWaker {
    /// Signals the reactor to wake immediately from [`Reactor::wait`].
    pub fn wake(&self) {
        self.inner.wake();
    }
}

/// Persistent single-threaded I/O and deadline reactor.
pub struct Reactor {
    #[cfg(target_os = "macos")]
    inner: macos::KqueueReactor,
    #[cfg(not(target_os = "macos"))]
    inner: posix::PollReactor,
}

impl Reactor {
    /// Creates a persistent reactor watching `listener_fd` and optional `proc_watcher_fd`.
    pub fn new(
        listener_fd: RawFd,
        proc_watcher_fd: Option<RawFd>,
    ) -> Result<(Self, ReactorWaker), CtlError> {
        #[cfg(target_os = "macos")]
        {
            let (inner, waker) = macos::KqueueReactor::new(listener_fd, proc_watcher_fd)?;
            Ok((Self { inner }, ReactorWaker { inner: waker }))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let (inner, waker) = posix::PollReactor::new(listener_fd, proc_watcher_fd)?;
            Ok((Self { inner }, ReactorWaker { inner: waker }))
        }
    }

    /// Registers a non-blocking peer socket for `EVFILT_READ` readiness.
    pub fn register_peer(&mut self, fd: RawFd, token: usize) -> Result<(), CtlError> {
        self.inner.register_peer(fd, token)
    }

    /// Arms or disarms `EVFILT_WRITE` readiness for a registered peer socket.
    pub fn set_peer_writable(
        &mut self,
        fd: RawFd,
        token: usize,
        writable: bool,
    ) -> Result<(), CtlError> {
        self.inner.set_peer_writable(fd, token, writable)
    }

    /// Deregisters a peer socket prior to closing it.
    pub fn deregister_peer(&mut self, fd: RawFd, write_armed: bool) {
        self.inner.deregister_peer(fd, write_armed);
    }

    /// Blocks until at least one I/O, wakeup, process-exit, or deadline event fires.
    ///
    /// When `timeout` is `None`, disarms any pending timer and sleeps indefinitely (`timeout = NULL`)
    /// so idle `owod` executes zero syscalls and consumes `0.0%` CPU.
    pub fn wait(
        &mut self,
        timeout: Option<Duration>,
        out: &mut Vec<ReactorEvent>,
    ) -> Result<usize, CtlError> {
        self.inner.wait(timeout, out)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::sync::Arc;
    use std::time::Duration;

    use owo_ctl::{set_fd_cloexec, CtlError};

    use super::{ReactorEvent, TOKEN_LISTENER, TOKEN_PROC_WATCHER, TOKEN_TIMER, TOKEN_WAKE};

    #[derive(Clone)]
    pub(super) struct KqueueWaker {
        kq: Arc<OwnedFd>,
    }

    impl KqueueWaker {
        pub(super) fn wake(&self) {
            let mut change = zero_kevent();
            change.ident = TOKEN_WAKE;
            change.filter = libc::EVFILT_USER;
            change.fflags = libc::NOTE_TRIGGER;
            // SAFETY: `self.kq` is a valid open kqueue FD; `change` is stack-allocated for 1 entry.
            let _ = unsafe {
                libc::kevent(
                    self.kq.as_raw_fd(),
                    &change,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
        }
    }

    pub(super) struct KqueueReactor {
        kq: Arc<OwnedFd>,
        timer_armed: bool,
    }

    impl KqueueReactor {
        pub(super) fn new(
            listener_fd: RawFd,
            proc_watcher_fd: Option<RawFd>,
        ) -> Result<(Self, KqueueWaker), CtlError> {
            // SAFETY: `kqueue()` takes no arguments and returns a new FD or -1.
            let raw = unsafe { libc::kqueue() };
            if raw < 0 {
                return Err(CtlError::io("kqueue()", io::Error::last_os_error()));
            }
            // SAFETY: `raw` is a fresh non-negative kqueue descriptor.
            let owned = unsafe { OwnedFd::from_raw_fd(raw) };
            set_fd_cloexec(owned.as_raw_fd())?;
            let kq = Arc::new(owned);

            let mut changes = [zero_kevent(); 3];
            let mut count = 0usize;

            changes[count].ident = TOKEN_WAKE;
            changes[count].filter = libc::EVFILT_USER;
            changes[count].flags = libc::EV_ADD | libc::EV_CLEAR;
            changes[count].udata = TOKEN_WAKE as *mut libc::c_void;
            count += 1;

            changes[count].ident = listener_fd as libc::uintptr_t;
            changes[count].filter = libc::EVFILT_READ;
            changes[count].flags = libc::EV_ADD | libc::EV_ENABLE;
            changes[count].udata = TOKEN_LISTENER as *mut libc::c_void;
            count += 1;

            if let Some(proc_fd) = proc_watcher_fd {
                changes[count].ident = proc_fd as libc::uintptr_t;
                changes[count].filter = libc::EVFILT_READ;
                changes[count].flags = libc::EV_ADD | libc::EV_ENABLE;
                changes[count].udata = TOKEN_PROC_WATCHER as *mut libc::c_void;
                count += 1;
            }

            apply_changes(kq.as_raw_fd(), &changes[..count], "reactor init")?;

            let waker = KqueueWaker {
                kq: Arc::clone(&kq),
            };
            Ok((
                Self {
                    kq,
                    timer_armed: false,
                },
                waker,
            ))
        }

        pub(super) fn register_peer(&mut self, fd: RawFd, token: usize) -> Result<(), CtlError> {
            let mut ev = zero_kevent();
            ev.ident = fd as libc::uintptr_t;
            ev.filter = libc::EVFILT_READ;
            ev.flags = libc::EV_ADD | libc::EV_ENABLE;
            ev.udata = token as *mut libc::c_void;
            apply_changes(self.kq.as_raw_fd(), &[ev], "register peer EVFILT_READ")
        }

        pub(super) fn set_peer_writable(
            &mut self,
            fd: RawFd,
            token: usize,
            writable: bool,
        ) -> Result<(), CtlError> {
            let mut ev = zero_kevent();
            ev.ident = fd as libc::uintptr_t;
            ev.filter = libc::EVFILT_WRITE;
            if writable {
                ev.flags = libc::EV_ADD | libc::EV_ENABLE;
                ev.udata = token as *mut libc::c_void;
                apply_changes(self.kq.as_raw_fd(), &[ev], "arm peer EVFILT_WRITE")
            } else {
                ev.flags = libc::EV_DELETE;
                apply_delete_best_effort(self.kq.as_raw_fd(), &[ev]);
                Ok(())
            }
        }

        pub(super) fn deregister_peer(&mut self, fd: RawFd, write_armed: bool) {
            let mut changes = [zero_kevent(); 2];
            changes[0].ident = fd as libc::uintptr_t;
            changes[0].filter = libc::EVFILT_READ;
            changes[0].flags = libc::EV_DELETE;
            let n = if write_armed {
                changes[1].ident = fd as libc::uintptr_t;
                changes[1].filter = libc::EVFILT_WRITE;
                changes[1].flags = libc::EV_DELETE;
                2
            } else {
                1
            };
            apply_delete_best_effort(self.kq.as_raw_fd(), &changes[..n]);
        }

        pub(super) fn wait(
            &mut self,
            timeout: Option<Duration>,
            out: &mut Vec<ReactorEvent>,
        ) -> Result<usize, CtlError> {
            out.clear();

            let mut changes = [zero_kevent(); 1];
            let mut nchanges: libc::c_int = 0;
            let zero_ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            let mut use_zero_timeout = false;

            match timeout {
                Some(dur) if dur.is_zero() => {
                    if self.timer_armed {
                        changes[0].ident = TOKEN_TIMER;
                        changes[0].filter = libc::EVFILT_TIMER;
                        changes[0].flags = libc::EV_DELETE;
                        nchanges = 1;
                        self.timer_armed = false;
                    }
                    use_zero_timeout = true;
                }
                Some(dur) => {
                    let delay_ms =
                        dur.as_millis().clamp(1, libc::intptr_t::MAX as u128) as libc::intptr_t;
                    changes[0].ident = TOKEN_TIMER;
                    changes[0].filter = libc::EVFILT_TIMER;
                    changes[0].flags = libc::EV_ADD | libc::EV_ONESHOT;
                    changes[0].fflags = 0; // milliseconds
                    changes[0].data = delay_ms;
                    changes[0].udata = TOKEN_TIMER as *mut libc::c_void;
                    nchanges = 1;
                    self.timer_armed = true;
                }
                None => {
                    if self.timer_armed {
                        changes[0].ident = TOKEN_TIMER;
                        changes[0].filter = libc::EVFILT_TIMER;
                        changes[0].flags = libc::EV_DELETE;
                        nchanges = 1;
                        self.timer_armed = false;
                    }
                }
            }

            let mut events = [zero_kevent(); 64];
            let ts_ptr = if use_zero_timeout {
                &zero_ts as *const libc::timespec
            } else {
                std::ptr::null()
            };

            loop {
                // SAFETY: `changes` has `nchanges` entries, `events` has 64 entries, and `ts_ptr`
                // is either null (infinite sleep) or points to stack-allocated `zero_ts`.
                let rc = unsafe {
                    libc::kevent(
                        self.kq.as_raw_fd(),
                        changes.as_ptr(),
                        nchanges,
                        events.as_mut_ptr(),
                        events.len() as libc::c_int,
                        ts_ptr,
                    )
                };

                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(CtlError::io("kevent(reactor wait)", err));
                }

                let count = (rc as usize).min(events.len());
                for ev in &events[..count] {
                    if (ev.flags & libc::EV_ERROR) != 0 {
                        // Benign ENOENT when deleting an already-fired EV_ONESHOT timer.
                        if ev.data == libc::ENOENT as libc::intptr_t {
                            continue;
                        }
                        if ev.data != 0 {
                            let errno = i32::try_from(ev.data).unwrap_or(libc::EINVAL);
                            return Err(CtlError::io(
                                "kevent(EV_ERROR)",
                                io::Error::from_raw_os_error(errno),
                            ));
                        }
                        continue;
                    }

                    let token = ev.udata as usize;
                    if ev.filter == libc::EVFILT_USER && token == TOKEN_WAKE {
                        out.push(ReactorEvent::Wake);
                    } else if ev.filter == libc::EVFILT_TIMER && token == TOKEN_TIMER {
                        self.timer_armed = false;
                        out.push(ReactorEvent::TimerExpired);
                    } else if ev.filter == libc::EVFILT_READ && token == TOKEN_LISTENER {
                        out.push(ReactorEvent::ListenerReadable);
                    } else if ev.filter == libc::EVFILT_READ && token == TOKEN_PROC_WATCHER {
                        out.push(ReactorEvent::ProcWatcherReadable);
                    } else if ev.filter == libc::EVFILT_READ || ev.filter == libc::EVFILT_WRITE {
                        out.push(ReactorEvent::Peer {
                            token,
                            readable: ev.filter == libc::EVFILT_READ,
                            writable: ev.filter == libc::EVFILT_WRITE,
                            eof: (ev.flags & libc::EV_EOF) != 0,
                        });
                    }
                }
                return Ok(out.len());
            }
        }
    }

    fn zero_kevent() -> libc::kevent {
        // SAFETY: `libc::kevent` is a plain C POD struct where all-zero initialization is valid.
        unsafe { std::mem::zeroed() }
    }

    fn apply_changes(kq_fd: RawFd, changes: &[libc::kevent], what: &str) -> Result<(), CtlError> {
        let zero_ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let n = libc::c_int::try_from(changes.len()).unwrap_or(0);
        loop {
            // SAFETY: `changes` has length `n`, output list is null/0, and `zero_ts` is valid.
            let rc = unsafe {
                libc::kevent(
                    kq_fd,
                    changes.as_ptr(),
                    n,
                    std::ptr::null_mut(),
                    0,
                    &zero_ts,
                )
            };
            if rc >= 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(CtlError::io(what, err));
        }
    }

    fn apply_delete_best_effort(kq_fd: RawFd, changes: &[libc::kevent]) {
        let zero_ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let n = libc::c_int::try_from(changes.len()).unwrap_or(0);
        // SAFETY: Deleting filters on a peer FD ignores ENOENT/EBADF safely.
        let _ = unsafe {
            libc::kevent(
                kq_fd,
                changes.as_ptr(),
                n,
                std::ptr::null_mut(),
                0,
                &zero_ts,
            )
        };
    }
}

#[cfg(not(target_os = "macos"))]
mod posix {
    use std::collections::HashMap;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::sync::Arc;
    use std::time::Duration;

    use owo_ctl::{set_fd_cloexec, CtlError};

    use super::ReactorEvent;

    #[derive(Clone)]
    pub(super) struct PollWaker {
        write_fd: Arc<OwnedFd>,
    }

    impl PollWaker {
        pub(super) fn wake(&self) {
            let byte: [u8; 1] = [1];
            // SAFETY: `self.write_fd` is a valid non-blocking pipe write end.
            let _ = unsafe {
                libc::write(
                    self.write_fd.as_raw_fd(),
                    byte.as_ptr().cast::<libc::c_void>(),
                    1,
                )
            };
        }
    }

    pub(super) struct PollReactor {
        wake_read: OwnedFd,
        listener_fd: RawFd,
        proc_watcher_fd: Option<RawFd>,
        peers: HashMap<RawFd, (usize, bool)>,
    }

    impl PollReactor {
        pub(super) fn new(
            listener_fd: RawFd,
            proc_watcher_fd: Option<RawFd>,
        ) -> Result<(Self, PollWaker), CtlError> {
            let mut fds = [-1 as RawFd; 2];
            // SAFETY: `fds` is a writable 2-element array for `pipe(2)`.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(CtlError::io("pipe()", io::Error::last_os_error()));
            }
            // SAFETY: Both descriptors are freshly opened by `pipe(2)`.
            let wake_read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            // SAFETY: Distinct second descriptor opened by `pipe(2)`.
            let wake_write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
            set_fd_cloexec(wake_read.as_raw_fd())?;
            set_fd_cloexec(wake_write.as_raw_fd())?;
            set_nonblocking_fd(wake_read.as_raw_fd())?;
            set_nonblocking_fd(wake_write.as_raw_fd())?;

            let waker = PollWaker {
                write_fd: Arc::new(wake_write),
            };
            Ok((
                Self {
                    wake_read,
                    listener_fd,
                    proc_watcher_fd,
                    peers: HashMap::new(),
                },
                waker,
            ))
        }

        pub(super) fn register_peer(&mut self, fd: RawFd, token: usize) -> Result<(), CtlError> {
            self.peers.insert(fd, (token, false));
            Ok(())
        }

        pub(super) fn set_peer_writable(
            &mut self,
            fd: RawFd,
            token: usize,
            writable: bool,
        ) -> Result<(), CtlError> {
            self.peers.insert(fd, (token, writable));
            Ok(())
        }

        pub(super) fn deregister_peer(&mut self, fd: RawFd, _write_armed: bool) {
            self.peers.remove(&fd);
        }

        pub(super) fn wait(
            &mut self,
            timeout: Option<Duration>,
            out: &mut Vec<ReactorEvent>,
        ) -> Result<usize, CtlError> {
            out.clear();
            let mut pfds = Vec::with_capacity(self.peers.len() + 3);
            let mut peer_tokens = Vec::with_capacity(self.peers.len());

            pfds.push(libc::pollfd {
                fd: self.wake_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            pfds.push(libc::pollfd {
                fd: self.listener_fd,
                events: libc::POLLIN,
                revents: 0,
            });
            let proc_idx = if let Some(pfd) = self.proc_watcher_fd {
                let idx = pfds.len();
                pfds.push(libc::pollfd {
                    fd: pfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                Some(idx)
            } else {
                None
            };
            let peer_start = pfds.len();
            for (&fd, &(token, writable)) in &self.peers {
                let mut events = libc::POLLIN;
                if writable {
                    events |= libc::POLLOUT;
                }
                pfds.push(libc::pollfd {
                    fd,
                    events,
                    revents: 0,
                });
                peer_tokens.push(token);
            }

            let timeout_ms: libc::c_int = match timeout {
                None => -1,
                Some(d) if d.is_zero() => 0,
                Some(d) => {
                    i32::try_from(d.as_millis().clamp(1, i32::MAX as u128)).unwrap_or(i32::MAX)
                }
            };

            loop {
                // SAFETY: `pfds` points to `pfds.len()` valid `pollfd` entries.
                let rc = unsafe {
                    libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms)
                };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(CtlError::io("poll(reactor wait)", err));
                }
                if rc == 0 {
                    if timeout.is_some() {
                        out.push(ReactorEvent::TimerExpired);
                    }
                    return Ok(out.len());
                }
                if (pfds[0].revents & libc::POLLIN) != 0 {
                    drain_pipe(self.wake_read.as_raw_fd());
                    out.push(ReactorEvent::Wake);
                }
                if (pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                    out.push(ReactorEvent::ListenerReadable);
                }
                if let Some(idx) = proc_idx {
                    if (pfds[idx].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                        out.push(ReactorEvent::ProcWatcherReadable);
                    }
                }
                for (i, pfd) in pfds[peer_start..].iter().enumerate() {
                    if pfd.revents == 0 {
                        continue;
                    }
                    let token = peer_tokens[i];
                    let readable =
                        (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0;
                    let writable = (pfd.revents & libc::POLLOUT) != 0;
                    let eof = (pfd.revents & (libc::POLLHUP | libc::POLLERR)) != 0;
                    out.push(ReactorEvent::Peer {
                        token,
                        readable,
                        writable,
                        eof,
                    });
                }
                return Ok(out.len());
            }
        }
    }

    fn set_nonblocking_fd(fd: RawFd) -> Result<(), CtlError> {
        // SAFETY: `F_GETFL` queries file status flags on a valid FD.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(CtlError::io("fcntl(F_GETFL)", io::Error::last_os_error()));
        }
        // SAFETY: `F_SETFL` sets `O_NONBLOCK` on a valid FD.
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(CtlError::io(
                "fcntl(F_SETFL, O_NONBLOCK)",
                io::Error::last_os_error(),
            ));
        }
        Ok(())
    }

    fn drain_pipe(fd: RawFd) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `buf` is a valid 64-byte stack buffer for non-blocking drain.
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}
