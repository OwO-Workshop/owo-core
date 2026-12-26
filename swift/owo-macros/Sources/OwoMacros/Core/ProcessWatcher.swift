import Darwin
import Foundation
import OwoCtlSwift

/// Seam for observing target process exit (`EVFILT_PROC` / `NOTE_EXIT`) so `macro_layers[]`
/// auto-pop immediately when an owning daemon exits (`CHARTER.md` §6, §10.5).
public protocol ProcessExitWatcher: AnyObject {
    func watch(pid: Int32, onExit: @escaping @Sendable (Int32) -> Void) throws
    func unwatch(pid: Int32)
    func stop()
}

/// Real Darwin `kqueue` + `EVFILT_PROC` (`NOTE_EXIT`) watcher with zero polling, zero retain
/// cycles (safe to drop without calling `stop()`), serialized `kevent64` registration/deletion,
/// and deterministic shutdown (safe even when `stop()` is called re-entrantly from `onExit`).
public final class KqueueProcessWatcher: ProcessExitWatcher, @unchecked Sendable {
    private struct WatchedEntry: Sendable {
        let pidVersion: UInt64
        let callback: @Sendable (Int32) -> Void
    }

    private final class State: @unchecked Sendable {
        let lock = NSLock()
        let exitSemaphore = DispatchSemaphore(value: 0)
        var kqFd: Int32
        var wakeReadFd: Int32
        var wakeWriteFd: Int32
        var callbacks: [Int32: WatchedEntry] = [:]
        var stopped = false
        weak var workerThread: Thread?

        init(kqFd: Int32, wakeReadFd: Int32, wakeWriteFd: Int32) {
            self.kqFd = kqFd
            self.wakeReadFd = wakeReadFd
            self.wakeWriteFd = wakeWriteFd
        }
    }

    private let state: State

    public init() throws {
        let kq = Darwin.kqueue()
        if kq < 0 {
            let code = errno
            throw OwoCtlError.ioError(
                context: "kqueue()",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
        _ = Darwin.fcntl(kq, F_SETFD, FD_CLOEXEC)

        var pipeFds: [Int32] = [-1, -1]
        if Darwin.pipe(&pipeFds) != 0 {
            let code = errno
            Darwin.close(kq)
            throw OwoCtlError.ioError(
                context: "pipe() for kqueue wakeup",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
        _ = Darwin.fcntl(pipeFds[0], F_SETFD, FD_CLOEXEC)
        _ = Darwin.fcntl(pipeFds[1], F_SETFD, FD_CLOEXEC)
        _ = Darwin.fcntl(pipeFds[1], F_SETNOSIGPIPE, 1)
        let writeFlags = Darwin.fcntl(pipeFds[1], F_GETFL)
        if writeFlags >= 0 {
            _ = Darwin.fcntl(pipeFds[1], F_SETFL, writeFlags | O_NONBLOCK)
        }

        var wakeEvent = kevent64_s(
            ident: UInt64(pipeFds[0]),
            filter: Int16(EVFILT_READ),
            flags: UInt16(EV_ADD | EV_ENABLE),
            fflags: 0,
            data: 0,
            udata: 0,
            ext: (0, 0)
        )
        let rc = Darwin.kevent64(kq, &wakeEvent, 1, nil, 0, 0, nil)
        if rc < 0 {
            let code = errno
            Darwin.close(pipeFds[0])
            Darwin.close(pipeFds[1])
            Darwin.close(kq)
            throw OwoCtlError.ioError(
                context: "kevent64(EVFILT_READ wakeup)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }

        let sharedState = State(kqFd: kq, wakeReadFd: pipeFds[0], wakeWriteFd: pipeFds[1])
        self.state = sharedState

        // Worker thread captures ONLY `sharedState` (never `self`) so `deinit` always runs.
        let thread = Thread {
            Self.runLoop(state: sharedState)
        }
        thread.name = "owo-macros.kqueue-proc-watcher"
        sharedState.workerThread = thread
        thread.start()
    }

    deinit {
        stop()
    }

    public func watch(pid: Int32, onExit: @escaping @Sendable (Int32) -> Void) throws {
        guard pid > 0 else {
            throw OwoCtlError.invalidParams("EVFILT_PROC pid must be > 0, got \(pid)")
        }

        let pidVersion = Self.queryPidVersion(pid: pid)
        var fireImmediately: (@Sendable (Int32) -> Void)?

        state.lock.lock()
        guard !state.stopped && state.kqFd >= 0 else {
            state.lock.unlock()
            return
        }
        state.callbacks[pid] = WatchedEntry(pidVersion: pidVersion, callback: onExit)

        var procEvent = kevent64_s(
            ident: UInt64(pid),
            filter: Int16(EVFILT_PROC),
            flags: UInt16(EV_ADD | EV_ENABLE | EV_ONESHOT),
            fflags: UInt32(NOTE_EXIT),
            data: 0,
            udata: pidVersion,
            ext: (0, 0)
        )
        // Non-blocking registration (`nevents == 0`) under lock prevents FD-close and EV_ADD/EV_DELETE races.
        let rc = Darwin.kevent64(state.kqFd, &procEvent, 1, nil, 0, 0, nil)
        if rc < 0 {
            let code = errno
            if code == ESRCH {
                fireImmediately = state.callbacks.removeValue(forKey: pid)?.callback
                state.lock.unlock()
                fireImmediately?(pid)
                return
            }
            state.callbacks.removeValue(forKey: pid)
            state.lock.unlock()
            throw OwoCtlError.ioError(
                context: "kevent64(EVFILT_PROC pid=\(pid))",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
        state.lock.unlock()
    }

    public func unwatch(pid: Int32) {
        state.lock.lock()
        let existed = state.callbacks.removeValue(forKey: pid) != nil
        if existed && !state.stopped && state.kqFd >= 0 {
            var delEvent = kevent64_s(
                ident: UInt64(pid),
                filter: Int16(EVFILT_PROC),
                flags: UInt16(EV_DELETE),
                fflags: 0,
                data: 0,
                udata: 0,
                ext: (0, 0)
            )
            _ = Darwin.kevent64(state.kqFd, &delEvent, 1, nil, 0, 0, nil)
        }
        state.lock.unlock()
    }

    public func stop() {
        state.lock.lock()
        if state.stopped {
            state.lock.unlock()
            return
        }
        state.stopped = true
        state.callbacks.removeAll()
        let isOnWorker = (Thread.current === state.workerThread)
        // Write under lock (non-blocking + F_SETNOSIGPIPE) so runLoop's defer cannot close
        // wakeReadFd/wakeWriteFd concurrently and trigger SIGPIPE or EBADF.
        if state.wakeWriteFd >= 0 {
            var byte: UInt8 = 1
            _ = Darwin.write(state.wakeWriteFd, &byte, 1)
        }
        state.lock.unlock()

        // Wait deterministically for runLoop to exit and close FDs unless called re-entrantly from onExit.
        if !isOnWorker {
            state.exitSemaphore.wait()
        }
    }

    private static func runLoop(state: State) {
        let kqFd = state.kqFd
        let wakeReadFd = state.wakeReadFd
        var events = [kevent64_s](repeating: kevent64_s(), count: 16)

        defer {
            // Only the worker thread closes the descriptors right as it terminates, guaranteeing zero FD reuse races.
            state.lock.lock()
            let wFd = state.wakeWriteFd
            let rFd = state.wakeReadFd
            let kFd = state.kqFd
            state.wakeWriteFd = -1
            state.wakeReadFd = -1
            state.kqFd = -1
            state.stopped = true
            state.callbacks.removeAll()
            state.lock.unlock()

            if wFd >= 0 { Darwin.close(wFd) }
            if rFd >= 0 { Darwin.close(rFd) }
            if kFd >= 0 { Darwin.close(kFd) }
            state.exitSemaphore.signal()
        }

        while true {
            state.lock.lock()
            let alreadyStopped = state.stopped
            state.lock.unlock()
            if alreadyStopped { return }

            let count = Darwin.kevent64(kqFd, nil, 0, &events, Int32(events.count), 0, nil)
            if count < 0 {
                if errno == EINTR { continue }
                return
            }
            for idx in 0..<Int(count) {
                let ev = events[idx]
                if ev.filter == Int16(EVFILT_READ) && Int32(ev.ident) == wakeReadFd {
                    return
                }
                if ev.filter == Int16(EVFILT_PROC) && (ev.fflags & UInt32(NOTE_EXIT)) != 0 {
                    let exitedPid = Int32(ev.ident)
                    let cb = Self.takeMatchingCallback(
                        state: state,
                        pid: exitedPid,
                        eventPidVersion: ev.udata
                    )
                    cb?(exitedPid)
                }
            }
        }
    }

    /// Removes and returns the registered callback for `pid` iff `ev.udata` matches the stored
    /// `pidVersion`, ignoring stale `NOTE_EXIT` events after PID reuse.
    private static func takeMatchingCallback(
        state: State,
        pid: Int32,
        eventPidVersion: UInt64
    ) -> (@Sendable (Int32) -> Void)? {
        state.lock.lock()
        defer { state.lock.unlock() }
        guard let entry = state.callbacks[pid], entry.pidVersion == eventPidVersion else {
            return nil
        }
        state.callbacks.removeValue(forKey: pid)
        return entry.callback
    }

    /// Test seam: inserts a watched `(pid, pidVersion)` entry without touching kernel `kevent64`.
    internal func registerWatchedEntryForTesting(
        pid: Int32,
        pidVersion: UInt64,
        onExit: @escaping @Sendable (Int32) -> Void
    ) {
        state.lock.lock()
        state.callbacks[pid] = WatchedEntry(pidVersion: pidVersion, callback: onExit)
        state.lock.unlock()
    }

    /// Test seam: dispatches a synthetic `NOTE_EXIT` `(pid, udata)` pair through the exact
    /// `pidVersion` verification path used by `runLoop(state:)`.
    @discardableResult
    internal func handleNoteExitForTesting(pid: Int32, eventPidVersion: UInt64) -> Bool {
        guard let cb = Self.takeMatchingCallback(
            state: state,
            pid: pid,
            eventPidVersion: eventPidVersion
        ) else {
            return false
        }
        cb(pid)
        return true
    }

    /// Queries Darwin `PROC_PIDTBSDINFO` to stamp process start timestamp into kqueue `udata`.
    private static func queryPidVersion(pid: Int32) -> UInt64 {
        var info = proc_bsdinfo()
        let size = Int32(MemoryLayout<proc_bsdinfo>.size)
        let rc = Darwin.proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, size)
        guard rc == size else { return 0 }
        return (info.pbi_start_tvsec &<< 20) ^ info.pbi_start_tvusec
    }
}
