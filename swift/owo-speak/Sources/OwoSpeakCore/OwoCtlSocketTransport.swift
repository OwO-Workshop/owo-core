import Darwin
import Foundation
import OwoCtlSwift
@_exported import OwoKit

/// Speak-specific path and `0700` directory helpers delegating `owod.sock` checks to `OwoCtlSwift`.
public enum SpeakPathPolicy {
    public static func resolveOWOHome(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        if let explicit = environment["OWO_HOME"], !explicit.isEmpty {
            return URL(fileURLWithPath: explicit, isDirectory: true)
        }
        if let home = environment["HOME"], !home.isEmpty {
            return URL(fileURLWithPath: home, isDirectory: true).appendingPathComponent(".owo", isDirectory: true)
        }
        return FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".owo", isDirectory: true)
    }

    public static func resolveSocketPath(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        darwinTempDir: String? = OwoCtlSwift.darwinUserTempDir()
    ) throws -> String {
        try OwoCtlSwift.resolveSocketPath(
            envCtlSock: environment["OWO_CTL_SOCK"],
            envRuntimeDir: environment["OWO_RUNTIME_DIR"],
            envOwoHome: environment["OWO_HOME"],
            homeDir: environment["HOME"],
            darwinTempDir: darwinTempDir
        )
    }

    public static func verifySocketFile(_ socketPath: String) throws {
        try refuseSymlinksOnAncestors(socketPath)
        try OwoCtlSwift.verifySocketFile(socketPath)
    }

    /// Refuses user/project symlinks on `path` and all existing ancestors (permitting standard macOS `/tmp` and `/var` root links).
    public static func refuseSymlinksOnAncestors(_ path: String) throws {
        try InstanceLock.refuseSymlinksOnAncestors(path)
    }

    /// Ensures `dirPath` exists as a user-owned, non-symlink `0700` directory via `OwoCtlSwift.ensureSocketDir`.
    public static func ensureSecureDirectory(_ dirPath: String) throws {
        try OwoCtlValidators.validateSafePath(dirPath)
        try refuseSymlinksOnAncestors(dirPath)
        try OwoCtlSwift.ensureSocketDir(dirPath)
    }

    public static func verifySecureDirectory(_ dirPath: String) throws {
        try refuseSymlinksOnAncestors(dirPath)
        try OwoCtlSwift.verifySocketDir(dirPath)
    }

    /// Writes all bytes to an open POSIX file descriptor (handling `EINTR` / short writes).
    public static func writeAllFD(_ fd: Int32, data: Data) throws {
        try data.withUnsafeBytes { rawBuf in
            guard let base = rawBuf.baseAddress else { return }
            var offset = 0
            while offset < rawBuf.count {
                let written = Darwin.write(fd, base.advanced(by: offset), rawBuf.count - offset)
                if written < 0 {
                    let code = errno
                    if code == EINTR { continue }
                    throw OwoCtlError.ioError(context: "write", code: code, message: String(cString: Darwin.strerror(code)))
                }
                if written == 0 {
                    throw OwoCtlError.ioError(context: "write EOF", code: EPIPE, message: "zero-byte write")
                }
                offset += written
            }
        }
    }
}

/// Injectable RPC seam for `owod.sock` control calls (`service.call`, `state.publish`, `config.get`).
public protocol OwoSpeakRPCTransport: Sendable {
    func sendRequest(method: String, params: [String: JSONValue]) throws -> [String: JSONValue]
}

public extension OwoSpeakRPCTransport {
    /// Fetches raw `config.get` response map so callers can distinguish explicit `owod` keys from defaults.
    func fetchRawConfig(file: String? = "config") throws -> [String: JSONValue] {
        var params: [String: JSONValue] = [:]
        if let file, !file.isEmpty {
            try OwoCtlValidators.validatePrintableField(file, field: "config.file", maxLen: 64)
            params["file"] = .string(file)
        }
        return try sendRequest(method: "config.get", params: params)
    }

    /// Fetches runtime product config from `owod` via `config.get`.
    func fetchConfig(file: String? = "config") throws -> SpeakRuntimeConfig {
        let result = try fetchRawConfig(file: file)
        return SpeakRuntimeConfig.parse(fromConfigResult: result)
    }

    /// Writes `speak.*` config entries to `owod` via `config.set` (must be called on a registered `role=product` session).
    @discardableResult
    func setConfigEntries(_ entries: [SpeakConfigEntry]) throws -> [String: JSONValue] {
        guard !entries.isEmpty else {
            throw OwoCtlError.invalidParams("config.set requires at least one speak.* entry")
        }
        for entry in entries {
            guard entry.key.hasPrefix("speak.") else {
                throw OwoCtlError.invalidParams("role=product may only write speak.* keys (refused '\(entry.key)')")
            }
        }
        let wireEntries: [JSONValue] = entries.map {
            .object(["key": .string($0.key), "value": $0.value])
        }
        return try sendRequest(method: "config.set", params: ["entries": .array(wireEntries)])
    }

    /// Writes `speak.*` or global `display.biome` / `display.color_scheme` / `display.custom_palette`
    /// config entries via `config.set` on a `role=client` session.
    @discardableResult
    func setGlobalConfigEntries(_ entries: [SpeakConfigEntry]) throws -> [String: JSONValue] {
        guard !entries.isEmpty else {
            throw OwoCtlError.invalidParams("config.set requires at least one entry")
        }
        for entry in entries {
            guard entry.key.hasPrefix("speak.")
                || entry.key == "display.biome"
                || entry.key == "display.color_scheme"
                || entry.key == "display.custom_palette"
            else {
                throw OwoCtlError.invalidParams("unsupported global config.set key '\(entry.key)'")
            }
        }
        let wireEntries: [JSONValue] = entries.map {
            .object(["key": .string($0.key), "value": $0.value])
        }
        return try sendRequest(method: "config.set", params: ["entries": .array(wireEntries)])
    }

    /// Publishes a `StateTable` entry via `state.publish`.
    func publishState(_ params: StatePublishParams) throws {
        try params.validate()
        try OwoCtlValidators.validateOptionalConcreteHostID(params.hostId)
        _ = try sendRequest(method: "state.publish", params: try JSONValue.fromEncodable(params))
    }
}

/// Thread-safe Speak adapter wrapping shared `OwoCtlSwift.OwoCtlClient<Transport>`.
///
/// Delegates `hello` handshake (including cold `launchd` `pid == 1` post-handshake `LOCAL_PEERTOKEN`
/// re-verification, `protocol_version`, `max_frame_bytes`, and `features[]` validation), `service.register`,
/// `events.subscribe`, `service.call`, and `WireCodec` framing directly to `OwoCtlSwift`.
public final class OwoSpeakCtlSession<Transport: OwoCtlTransport>: OwoSpeakRPCTransport, @unchecked Sendable {
    private let ioLock = NSLock()
    private let client: OwoCtlClient<Transport>
    private let rawTransport: Transport
    private var bufferedFrames: [WireFrame] = []
    private var isClosed = false
    private var onPoisoned: (@Sendable () -> Void)?
    private var didNotifyPoisoned = false
    private let closeWakePipe: WakePipe?

    public init(
        transport: Transport,
        peer: VerifiedPeer,
        authPolicy: PeerAuthPolicy = .clientDefault,
        reverifyPeer: OwoCtlClient<Transport>.PeerReverifyHandler? = nil
    ) {
        self.rawTransport = transport
        self.client = OwoCtlClient(
            transport: transport,
            peer: peer,
            authPolicy: authPolicy,
            reverifyPeer: reverifyPeer
        )
        self.closeWakePipe = Self.makeCloseWakePipeIfUnix()
    }

    public init(client: OwoCtlClient<Transport>, transport: Transport) {
        self.client = client
        self.rawTransport = transport
        self.closeWakePipe = Self.makeCloseWakePipeIfUnix()
    }

    fileprivate init(client: OwoCtlClient<Transport>, transport: Transport, closeWakePipe: WakePipe?) {
        self.client = client
        self.rawTransport = transport
        self.closeWakePipe = closeWakePipe
    }

    private static func makeCloseWakePipeIfUnix() -> WakePipe? {
        guard Transport.self == UnixSocketStream.self else { return nil }
        do {
            return try WakePipe()
        } catch {
            FileHandle.standardError.write(Data("Warning: OwoSpeakCtlSession failed to create close WakePipe: \(error)\n".utf8))
            return nil
        }
    }

    public var peer: VerifiedPeer {
        ioLock.withLock { client.peer }
    }

    public var isHandshaken: Bool {
        ioLock.withLock { client.isHandshaken }
    }

    public var maxFrameBytes: Int {
        ioLock.withLock { client.maxFrameBytes }
    }

    public var negotiatedFeatures: [String] {
        ioLock.withLock { client.negotiatedFeatures }
    }

    public var isPoisoned: Bool {
        ioLock.withLock { client.isPoisoned }
    }

    public var abandonedRequestCount: Int {
        ioLock.withLock { client.abandonedRequestCount }
    }

    /// Registers a one-shot callback invoked outside `ioLock` when the underlying transport
    /// poisons/closes due to a fatal framing, response-ID correlation, or I/O failure.
    public func setOnPoisoned(_ handler: (@Sendable () -> Void)?) {
        let fireImmediately: Bool = ioLock.withLock {
            if client.isPoisoned {
                guard !didNotifyPoisoned, handler != nil else {
                    onPoisoned = nil
                    return false
                }
                didNotifyPoisoned = true
                onPoisoned = nil
                return true
            }
            onPoisoned = handler
            return false
        }
        if fireImmediately {
            handler?()
        }
    }

    private func runLocked<T>(_ body: () throws -> T) throws -> T {
        var poisonedHandler: (@Sendable () -> Void)?
        let result: Result<T, Error> = ioLock.withLock {
            defer {
                let pending = client.drainPendingIncoming()
                if !pending.isEmpty {
                    bufferedFrames.append(contentsOf: pending)
                }
                if client.isPoisoned {
                    isClosed = true
                    closeWakePipe?.signal()
                    if !didNotifyPoisoned {
                        didNotifyPoisoned = true
                        poisonedHandler = onPoisoned
                        onPoisoned = nil
                    }
                }
            }
            return Result { try body() }
        }
        poisonedHandler?()
        return try result.get()
    }

    public func handshake(_ params: HelloParams = .speakDefault()) throws -> HelloResult {
        try runLocked {
            try client.handshake(params)
        }
    }

    public func register(_ params: RegisterParams) throws -> RegisterResult {
        try runLocked {
            try client.register(params)
        }
    }

    @discardableResult
    public func subscribeEvents(_ params: EventSubscribeParams) throws -> EventSubscribeResult {
        try runLocked {
            try client.subscribeEvents(params)
        }
    }

    public func callService(_ params: ServiceCallParams) throws -> [String: JSONValue] {
        try runLocked {
            try client.callService(params)
        }
    }

    public func sendRequest(method: String, params: [String: JSONValue]) throws -> [String: JSONValue] {
        try runLocked {
            try client.sendRequest(method: method, params: params)
        }
    }

    public func sendEnvelope(_ envelope: WireEnvelope) throws {
        try runLocked {
            try client.sendEnvelope(envelope)
        }
    }

    public var hasBufferedIncoming: Bool {
        ioLock.withLock { !bufferedFrames.isEmpty || client.hasBufferedIncoming }
    }

    /// Polls for readability without blocking other threads when `timeoutMs != 0` by checking
    /// buffered frames first and polling the underlying transport safely (`timeoutMs < 0` blocks infinitely on Unix sockets).
    public func waitForNextFrame(timeoutMs: Int32) throws -> WireFrame? {
        if let queued = ioLock.withLock({ () -> WireFrame? in
            if !bufferedFrames.isEmpty {
                return bufferedFrames.removeFirst()
            }
            let clientPending = client.drainPendingIncoming()
            if !clientPending.isEmpty {
                bufferedFrames.append(contentsOf: clientPending)
                return bufferedFrames.removeFirst()
            }
            return nil
        }) {
            return queued
        }

        // Wait for socket readability outside ioLock when blocking so concurrent outbound RPCs never stall.
        // For `timeoutMs == 0`, skip unlocked pollReadable and check under ioLock directly to avoid racing `close()`.
        if timeoutMs != 0 {
            let readable: Bool
            if let unix = rawTransport as? UnixSocketStream {
                readable = try pollUnix(unix, timeoutMs: timeoutMs, wakePipe: nil)
            } else {
                readable = try rawTransport.pollReadable(timeoutMs: timeoutMs)
            }
            if !readable {
                return nil
            }
        }

        return try runLocked {
            if isClosed {
                throw OwoCtlError.ioError(context: "poll", code: EBADF, message: "socket is closed")
            }
            if !bufferedFrames.isEmpty {
                return bufferedFrames.removeFirst()
            }
            let clientPending = client.drainPendingIncoming()
            if !clientPending.isEmpty {
                bufferedFrames.append(contentsOf: clientPending)
                return bufferedFrames.removeFirst()
            }
            // Re-poll with 0 ms under ioLock in case a concurrent sendRequest already consumed the bytes.
            guard try rawTransport.pollReadable(timeoutMs: 0) else {
                return nil
            }
            return try client.nextWireFrame()
        }
    }

    /// Delegates `0 Hz` `Darwin.poll(2)` waiting to `OwoKit.pollSocketOrWake`.
    /// Returns `true` when the socket is readable/hung up, or `false` on timeout or `WakePipe` wakeup.
    fileprivate func pollUnix(_ unix: UnixSocketStream, timeoutMs: Int32, wakePipe: WakePipe?) throws -> Bool {
        let (sockFD, closed) = ioLock.withLock { (unix.fd, isClosed) }
        guard !closed, sockFD >= 0 else {
            throw OwoCtlError.ioError(context: "poll", code: EBADF, message: "socket is closed")
        }
        let outcome = try pollSocketOrWake(
            socketFD: sockFD,
            wakePipe: wakePipe,
            closeFD: closeWakePipe?.readFileDescriptor,
            timeoutMs: timeoutMs
        )
        switch outcome {
        case .socketReadable:
            return true
        case .socketReadableAndWoken:
            // Preserve the wake signal (matching `OwoKit.waitForFrameOrWake`) so callers that only drain on `nil` never stall.
            wakePipe?.signal()
            return true
        case .woken, .timedOut:
            return false
        }
    }

    public func close() {
        // Wake any thread blocked inside `ioLock` (e.g. an in-flight outbound RPC) before taking `ioLock`.
        if let unix = rawTransport as? UnixSocketStream {
            unix.shutdown()
        }
        ioLock.withLock {
            isClosed = true
            onPoisoned = nil
            didNotifyPoisoned = true
            // Signal without closing so any in-flight `pollSocketOrWake` wakes with POLLIN without FD reuse; `WakePipe.deinit` closes FDs.
            closeWakePipe?.signal()
            if let unix = rawTransport as? UnixSocketStream {
                unix.shutdown()
            }
            client.close()
        }
    }
}

public extension OwoSpeakCtlSession where Transport == UnixSocketStream {
    /// Connects to a verified `0600` `AF_UNIX` `owod.sock` via `OwoCtlSwift` with automatic
    /// post-handshake `LOCAL_PEERTOKEN` re-verification on cold `launchd` (`pid == 1`) activation.
    static func connect(
        path: String? = nil,
        timeoutMs: UInt64 = HANDSHAKE_TIMEOUT_MS,
        policy: PeerAuthPolicy = .clientDefault
    ) throws -> OwoSpeakCtlSession<UnixSocketStream> {
        let resolvedPath = try path ?? SpeakPathPolicy.resolveSocketPath()
        try SpeakPathPolicy.refuseSymlinksOnAncestors(resolvedPath)
        let stream = try UnixSocketStream.connect(path: resolvedPath, timeoutMs: timeoutMs, policy: policy)
        let closeWakePipe: WakePipe
        do {
            closeWakePipe = try WakePipe()
        } catch {
            stream.close()
            throw error
        }
        let client = OwoCtlClient(
            transport: stream,
            peer: stream.peer,
            authPolicy: policy,
            reverifyPeer: { transport, authPolicy in
                try transport.reverifyPeer(policy: authPolicy)
            }
        )
        return OwoSpeakCtlSession(client: client, transport: stream, closeWakePipe: closeWakePipe)
    }

    /// Polls the Unix socket and an optional `OwoKit.WakePipe` (`timeoutMs < 0` blocks infinitely at 0 Hz)
    /// so queued outbound publishes or shutdown wake the `serve` thread in <1ms without concurrent socket sharing.
    func waitForNextFrameOrWake(timeoutMs: Int32, wakePipe: WakePipe?) throws -> WireFrame? {
        if hasBufferedIncoming {
            return try waitForNextFrame(timeoutMs: 0)
        }
        guard try pollUnix(rawTransport, timeoutMs: timeoutMs, wakePipe: wakePipe) else {
            return nil
        }
        return try waitForNextFrame(timeoutMs: 0)
    }

    /// Sends one verified FD with its 4-byte BE `stream_id` tag via Darwin `SCM_RIGHTS`.
    func sendStreamFD(streamID: UInt32, fd: Int32) throws {
        try ioLock.withLock {
            guard rawTransport.fd >= 0 else {
                throw OwoCtlError.ioError(context: "sendStreamFD", code: EBADF, message: "socket is closed")
            }
            try StreamFDTransfer.send(sockFD: rawTransport.fd, streamID: streamID, fd: fd)
        }
    }

    /// Receives one verified FD with its 4-byte BE `stream_id` tag via Darwin `SCM_RIGHTS`.
    func recvStreamFD(expectedKind: SpeakStreamFdKind = .shm) throws -> (streamID: UInt32, fd: OwnedFileDescriptor) {
        try ioLock.withLock {
            guard rawTransport.fd >= 0 else {
                throw OwoCtlError.ioError(context: "recvStreamFD", code: EBADF, message: "socket is closed")
            }
            return try StreamFDTransfer.recv(sockFD: rawTransport.fd, expectedKind: expectedKind)
        }
    }
}
