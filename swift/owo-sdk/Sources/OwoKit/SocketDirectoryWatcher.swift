import Darwin
import Foundation
import OwoCtlSwift

/// Watches a socket's parent directory (or nearest existing ancestor) using a kernel `O_EVTONLY | O_CLOEXEC`
/// `DispatchSourceFileSystemObject` so reconnect loops wake immediately without polling or `fileExists` TOCTOU.
///
/// Behavior:
/// - Walks up from the target directory opening candidates directly with `O_EVTONLY | O_CLOEXEC` and verifying
///   each descriptor via `fstat` (`S_IFDIR`).
/// - Handles `.delete` and `.rename` events by reopening/walking up and upgrading back to the target directory
///   once it is recreated.
/// - Closes every watched descriptor exclusively inside `setCancelHandler`.
public final class SocketDirectoryWatcher: @unchecked Sendable {
    private static let maxWalkUpDepth = 128

    private let lock = NSLock()
    private let queue: DispatchQueue
    public let targetDirectoryPath: String
    private let onDirEvent: @Sendable () -> Void

    private var watchedPath: String?
    private var watchedFD: Int32?
    private var source: DispatchSourceFileSystemObject?
    private var stopped = false

    /// Initializes a watcher for the parent directory of `socketPath`. Call `start()` to begin watching.
    public convenience init(
        socketPath: String,
        queueLabel: String = "dev.owo.kit.socket-dir-watcher",
        onDirEvent: @escaping @Sendable () -> Void
    ) {
        let dirPath = URL(fileURLWithPath: socketPath)
            .deletingLastPathComponent()
            .standardizedFileURL
            .path
        self.init(directoryPath: dirPath, queueLabel: queueLabel, onDirEvent: onDirEvent)
    }

    /// Initializes a watcher targeting `directoryPath` directly. Call `start()` to begin watching.
    public init(
        directoryPath: String,
        queueLabel: String = "dev.owo.kit.socket-dir-watcher",
        onDirEvent: @escaping @Sendable () -> Void
    ) {
        self.targetDirectoryPath = URL(fileURLWithPath: directoryPath, isDirectory: true)
            .standardizedFileURL
            .path
        self.queue = DispatchQueue(label: queueLabel)
        self.onDirEvent = onDirEvent
    }

    deinit {
        stop()
    }

    /// Path of the directory currently being watched (either `targetDirectoryPath` or its nearest existing ancestor).
    public var currentWatchedPath: String? {
        lock.withLock { watchedPath }
    }

    internal var currentWatchedFileDescriptor: Int32? {
        lock.withLock { watchedFD }
    }

    /// Starts watching the target directory (or nearest existing ancestor). Idempotent once started; no-op after `stop()`.
    public func start() {
        lock.lock()
        guard !stopped else {
            lock.unlock()
            return
        }
        installWatchLocked(forceReopen: false)
        lock.unlock()
    }

    /// Cancels the active kernel watch so its `setCancelHandler` closes the watched descriptor cleanly.
    public func stop() {
        let srcToCancel: DispatchSourceFileSystemObject? = lock.withLock {
            stopped = true
            watchedPath = nil
            watchedFD = nil
            let current = source
            source = nil
            return current
        }
        srcToCancel?.cancel()
    }

    // MARK: - Private Helpers

    /// Direct-opens `path` with `O_EVTONLY | O_CLOEXEC` and verifies via `fstat` that it is a directory (`S_IFDIR`).
    private static func openDirectoryFD(at path: String) -> Int32? {
        let fd = Darwin.open(path, O_EVTONLY | O_CLOEXEC)
        guard fd >= 0 else { return nil }
        var st = Darwin.stat()
        if Darwin.fstat(fd, &st) == 0, (st.st_mode & S_IFMT) == S_IFDIR {
            return fd
        }
        _ = Darwin.close(fd)
        return nil
    }

    /// Walks up from `targetDirectoryPath` opening each candidate directly (zero `fileExists`/`access` TOCTOU).
    private func openWatchableDirectory() -> (path: String, fd: Int32)? {
        var current = URL(fileURLWithPath: targetDirectoryPath, isDirectory: true).standardizedFileURL
        for _ in 0..<Self.maxWalkUpDepth {
            if let fd = Self.openDirectoryFD(at: current.path) {
                return (current.path, fd)
            }
            let parent = current.deletingLastPathComponent()
            if parent.path == current.path {
                break
            }
            current = parent
        }
        return nil
    }

    private func installWatchLocked(forceReopen: Bool) {
        guard !stopped else { return }
        if !forceReopen, watchedPath == targetDirectoryPath, source != nil {
            return
        }
        guard let opened = openWatchableDirectory() else { return }
        if !forceReopen, watchedPath == opened.path, source != nil {
            _ = Darwin.close(opened.fd)
            return
        }

        attachSourceLocked(path: opened.path, fd: opened.fd)

        // Close the multi-level creation window where intermediate or target directories appeared
        // after falling back to an ancestor but before the ancestor watch resumed.
        for _ in 0..<Self.maxWalkUpDepth {
            guard !stopped, watchedPath != targetDirectoryPath else { break }
            guard let deeper = openWatchableDirectory() else { break }
            if deeper.path != watchedPath {
                attachSourceLocked(path: deeper.path, fd: deeper.fd)
            } else {
                _ = Darwin.close(deeper.fd)
                break
            }
        }
    }

    private func attachSourceLocked(path: String, fd: Int32) {
        let oldSource = source
        let src = DispatchSource.makeFileSystemObjectSource(
            fileDescriptor: fd,
            eventMask: [.write, .rename, .link, .delete],
            queue: queue
        )
        src.setEventHandler { [weak self, weak src] in
            guard let self else { return }
            let shouldNotify: Bool = self.lock.withLock {
                guard !self.stopped, let src, self.source === src else { return false }
                let eventData = src.data
                let mustReopen = eventData.contains(.rename) || eventData.contains(.delete)
                let needsUpgrade = self.watchedPath != self.targetDirectoryPath
                if mustReopen || needsUpgrade {
                    self.installWatchLocked(forceReopen: mustReopen)
                }
                return true
            }
            if shouldNotify {
                self.onDirEvent()
            }
        }
        src.setCancelHandler {
            _ = Darwin.close(fd)
        }
        self.source = src
        self.watchedPath = path
        self.watchedFD = fd
        src.resume()
        oldSource?.cancel()
    }
}

extension SocketDirectoryWatcher: OwoLifecycleWatchHandle {}

public extension SocketDirectoryWatcher {
    /// Returns an [`OwoDirectoryWatcherFactory`] backed by a started `SocketDirectoryWatcher`.
    static func factory(
        queueLabel: String = "dev.owo.kit.socket-dir-watcher"
    ) -> OwoDirectoryWatcherFactory {
        { socketPath, onEvent in
            let watcher = SocketDirectoryWatcher(
                socketPath: socketPath,
                queueLabel: queueLabel,
                onDirEvent: onEvent
            )
            watcher.start()
            return watcher
        }
    }
}
