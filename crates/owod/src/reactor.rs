//! Persistent zero-idle-CPU event reactor for `owod`, backed directly by [`owo_ctl::FdPoller`]
//! (`kqueue` + `EVFILT_USER` + oneshot `EVFILT_TIMER` on macOS, POSIX `poll(2)` elsewhere).

use std::os::fd::RawFd;
use std::time::Duration;

use owo_ctl::{CtlError, FdPoller, FdPollerWaker, PollEvent, PollInterest};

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
    inner: FdPollerWaker,
}

impl ReactorWaker {
    /// Signals the reactor to wake immediately from [`Reactor::wait`].
    pub fn wake(&self) {
        let _ = self.inner.wake();
    }
}

/// Persistent single-threaded I/O and deadline reactor built over [`owo_ctl::FdPoller`].
pub struct Reactor {
    poller: FdPoller,
    timer_armed: bool,
    scratch: Vec<PollEvent>,
}

impl Reactor {
    /// Creates a persistent reactor watching `listener_fd` and optional `proc_watcher_fd`.
    pub fn new(
        listener_fd: RawFd,
        proc_watcher_fd: Option<RawFd>,
    ) -> Result<(Self, ReactorWaker), CtlError> {
        let mut poller = FdPoller::new()?;
        poller.register_read(listener_fd, TOKEN_LISTENER)?;
        if let Some(proc_fd) = proc_watcher_fd {
            poller.register_read(proc_fd, TOKEN_PROC_WATCHER)?;
        }
        let waker = ReactorWaker {
            inner: poller.waker(),
        };
        Ok((
            Self {
                poller,
                timer_armed: false,
                scratch: Vec::with_capacity(64),
            },
            waker,
        ))
    }

    /// Registers a non-blocking peer socket for `EVFILT_READ` readiness.
    pub fn register_peer(&mut self, fd: RawFd, token: usize) -> Result<(), CtlError> {
        self.poller.register_read(fd, token)
    }

    /// Arms or disarms `EVFILT_WRITE` readiness for a registered peer socket.
    pub fn set_peer_writable(
        &mut self,
        fd: RawFd,
        token: usize,
        writable: bool,
    ) -> Result<(), CtlError> {
        let interest = if writable {
            PollInterest::ReadWrite
        } else {
            PollInterest::Readable
        };
        self.poller.modify(fd, token, interest)
    }

    /// Deregisters a peer socket prior to closing it.
    pub fn deregister_peer(&mut self, fd: RawFd, _write_armed: bool) {
        let _ = self.poller.deregister(fd);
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
        out.clear();

        let wait_timeout = match timeout {
            Some(dur) if dur.is_zero() => {
                if self.timer_armed {
                    self.poller.disarm_timer(TOKEN_TIMER)?;
                    self.timer_armed = false;
                }
                Some(Duration::ZERO)
            }
            Some(dur) => {
                self.poller.arm_timer(TOKEN_TIMER, dur)?;
                self.timer_armed = true;
                None
            }
            None => {
                if self.timer_armed {
                    self.poller.disarm_timer(TOKEN_TIMER)?;
                    self.timer_armed = false;
                }
                None
            }
        };

        let _ = self.poller.wait(&mut self.scratch, wait_timeout)?;
        for ev in &self.scratch {
            if ev.wake {
                out.push(ReactorEvent::Wake);
            } else if ev.timer && ev.token == TOKEN_TIMER {
                self.timer_armed = false;
                out.push(ReactorEvent::TimerExpired);
            } else if ev.token == TOKEN_LISTENER {
                out.push(ReactorEvent::ListenerReadable);
            } else if ev.token == TOKEN_PROC_WATCHER {
                out.push(ReactorEvent::ProcWatcherReadable);
            } else if ev.readable || ev.writable || ev.hangup {
                out.push(ReactorEvent::Peer {
                    token: ev.token,
                    readable: ev.readable,
                    writable: ev.writable,
                    eof: ev.hangup,
                });
            }
        }
        Ok(out.len())
    }
}
