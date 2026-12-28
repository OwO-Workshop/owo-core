import Darwin
import Foundation

/// Inbound event surfaced by [`OwoDaemonHost`].
public enum OwoDaemonHostEvent: Sendable, Equatable {
    case request(id: UInt64, method: String, params: [String: JSONValue])
    case notify(method: String, seq: UInt64?, tsMs: UInt64?, params: [String: JSONValue], sync: SyncStep)
    case ping(tsMs: UInt64)
    case exit(reason: String)
}

/// Full-duplex 0 Hz `owod.sock` control-plane host for Swift product daemons.
///
/// Owns `hello` + cold `launchd` re-verification, `service.register`, odd-ID outbound RPC
/// correlation interleaved with inbound `req`/`notify`/`ping`, `SyncCursor`, `hub.draining`,
/// `lifecycle.quit`, and indefinite `poll(2)` idle blocking on the socket plus an optional
/// `WakePipe`.
public final class OwoDaemonHost: @unchecked Sendable {
    public let client: OwoCtlClient<UnixSocketStream>
    public private(set) var hello: HelloResult
    public private(set) var registration: RegisterResult?
    public private(set) var cursor: SyncCursor
    public private(set) var wakeups: UInt64 = 0
    public private(set) var lastHubDrainingReconnectMs: UInt64 = defaultDrainReconnectMs

    private let ioLock = NSLock()
    private var pending: [OwoDaemonHostEvent] = []
    private var closed = false

    public init(client: OwoCtlClient<UnixSocketStream>, hello: HelloResult, cursor: SyncCursor) {
        self.client = client
        self.hello = hello
        self.cursor = cursor
        client.autoConsumeStreamFDs = true
    }

    /// Connects, completes `hello`, and optionally registers in one step.
    public static func connect(
        path: String,
        hello: HelloParams,
        register: RegisterParams? = nil,
        timeoutMs: UInt64 = HANDSHAKE_TIMEOUT_MS,
        policy: PeerAuthPolicy = .clientDefault,
        cursor: SyncCursor = SyncCursor()
    ) throws -> OwoDaemonHost {
        let client = try OwoCtlClient.connect(path: path, timeoutMs: timeoutMs, policy: policy)
        do {
            let helloRes = try client.handshake(hello)
            var nextCursor = cursor
            if nextCursor.hubEpoch == nil {
                nextCursor = SyncCursor.fromHello(helloRes.hubEpoch)
            } else if let advertised = helloRes.hubEpoch, advertised > 0, nextCursor.hubEpoch != advertised {
                nextCursor = SyncCursor.fromHello(advertised)
                _ = nextCursor.observeNotify(method: "hub.epoch", seq: nil, params: ["hub_epoch": .uint(advertised)])
            }
            let host = OwoDaemonHost(client: client, hello: helloRes, cursor: nextCursor)
            if let register {
                host.registration = try client.register(register)
            }
            return host
        } catch {
            client.close()
            throw error
        }
    }

    public var socketFileDescriptor: Int32 {
        client.socketFileDescriptor
    }

    public func close() {
        ioLock.withLock {
            closed = true
            client.close()
        }
    }

    /// Issues an outbound RPC, buffering interleaved inbound events for later [`waitForEvent`].
    @discardableResult
    public func call(method: String, params: [String: JSONValue]) throws -> [String: JSONValue] {
        try ioLock.withLock {
            let result = try client.sendRequest(method: method, params: params)
            drainClientBuffersLocked()
            return result
        }
    }

    public func sendEnvelope(_ envelope: WireEnvelope) throws {
        try ioLock.withLock {
            try client.sendEnvelope(envelope)
        }
    }

    public func replyOk(id: UInt64, result: [String: JSONValue]) throws {
        try sendEnvelope(.resOk(id: id, result: result))
    }

    public func replyErr(id: UInt64, error: ErrorObject) throws {
        try sendEnvelope(.resErr(id: id, error: error))
    }

    @discardableResult
    public func publishState(_ params: StatePublishParams) throws -> [String: JSONValue] {
        try ioLock.withLock {
            let result = try client.publishState(params)
            drainClientBuffersLocked()
            return result
        }
    }

    public func emitLog(_ params: LogEmitParams) throws {
        try ioLock.withLock {
            try client.emitLog(params)
        }
    }

    @discardableResult
    public func callService(_ params: ServiceCallParams) throws -> [String: JSONValue] {
        try ioLock.withLock {
            let result = try client.callService(params)
            drainClientBuffersLocked()
            return result
        }
    }

    public func discoverServices(
        _ params: ServiceDiscoverParams = ServiceDiscoverParams()
    ) throws -> ServiceDiscoverResult {
        try ioLock.withLock {
            let result = try client.discoverServices(params)
            drainClientBuffersLocked()
            return result
        }
    }

    @discardableResult
    public func subscribeEvents(_ params: EventSubscribeParams) throws -> EventSubscribeResult {
        try ioLock.withLock {
            let result = try client.subscribeEvents(params)
            drainClientBuffersLocked()
            return result
        }
    }

    public func watchState(_ params: StateWatchParams) throws -> StateWatchResult {
        try ioLock.withLock {
            let result = try client.watchState(params)
            drainClientBuffersLocked()
            return result
        }
    }

    /// Waits for the next inbound event. `timeoutMs < 0` blocks indefinitely (0 Hz idle).
    /// `wakeFd` is an optional `WakePipe` read descriptor multiplexed into the same `poll(2)` set.
    public func waitForEvent(timeoutMs: Int32, wakeFd: Int32 = -1) throws -> OwoDaemonHostEvent? {
        if let queued = ioLock.withLock({ takePendingLocked() }) {
            return queued
        }

        let poll = try pollSocketOrWake(timeoutMs: timeoutMs, wakeFd: wakeFd)
        guard poll.socketReady || poll.wakeReady else { return nil }
        ioLock.withLock { wakeups &+= 1 }
        guard poll.socketReady else { return nil }

        return try ioLock.withLock {
            if let queued = takePendingLocked() {
                return queued
            }
            if closed {
                return .exit(reason: "closed")
            }
            let frame = try client.nextWireFrame()
            return classifyLocked(frame)
        }
    }

    private func takePendingLocked() -> OwoDaemonHostEvent? {
        guard !pending.isEmpty else { return nil }
        return pending.removeFirst()
    }

    private func drainClientBuffersLocked() {
        for frame in client.drainPendingIncoming() {
            if let event = classifyLocked(frame) {
                pending.append(event)
            }
        }
    }

    private func classifyLocked(_ frame: WireFrame) -> OwoDaemonHostEvent? {
        switch frame {
        case .inband:
            return nil
        case .control(.ping(let tsMs)):
            try? client.sendEnvelope(.pong(tsMs: tsMs))
            return .ping(tsMs: tsMs)
        case .control(.pong), .control(.resOk), .control(.resErr):
            return nil
        case .control(.req(let id, let method, let params)):
            return .request(id: id, method: method, params: params)
        case .control(.notify(let method, let seq, let tsMs, let params)):
            let sync = cursor.observeNotify(method: method, seq: seq, params: params)
            if method == "lifecycle.quit" {
                return .exit(reason: "lifecycle.quit")
            }
            if method == "hub.draining" {
                lastHubDrainingReconnectMs = parseHubDrainingReconnectMs(params)
                return .exit(reason: "hub.draining")
            }
            return .notify(method: method, seq: seq, tsMs: tsMs, params: params, sync: sync)
        }
    }

    private struct PollOutcome {
        let socketReady: Bool
        let wakeReady: Bool
    }

    private func pollSocketOrWake(timeoutMs: Int32, wakeFd: Int32) throws -> PollOutcome {
        let sockFD = client.socketFileDescriptor
        guard sockFD >= 0 else {
            throw OwoCtlError.ioError(context: "OwoDaemonHost.poll", code: EBADF, message: "socket is closed")
        }
        var fds: [pollfd] = [pollfd(fd: sockFD, events: Int16(POLLIN), revents: 0)]
        if wakeFd >= 0 {
            fds.append(pollfd(fd: wakeFd, events: Int16(POLLIN), revents: 0))
        }
        while true {
            let rc = fds.withUnsafeMutableBufferPointer { buf in
                Darwin.poll(buf.baseAddress, nfds_t(buf.count), timeoutMs)
            }
            if rc > 0 {
                if wakeFd >= 0, fds.count > 1, (fds[1].revents & Int16(POLLIN)) != 0 {
                    var buf = [UInt8](repeating: 0, count: 64)
                    _ = buf.withUnsafeMutableBytes { raw in
                        Darwin.read(wakeFd, raw.baseAddress, raw.count)
                    }
                }
                let sockReady = (fds[0].revents & Int16(POLLIN | POLLHUP | POLLERR)) != 0
                let wakeReady = wakeFd >= 0 && fds.count > 1 && (fds[1].revents & Int16(POLLIN)) != 0
                return PollOutcome(socketReady: sockReady, wakeReady: wakeReady)
            }
            if rc == 0 {
                return PollOutcome(socketReady: false, wakeReady: false)
            }
            let code = errno
            if code == EINTR { continue }
            throw OwoCtlError.ioError(
                context: "poll(OwoDaemonHost)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
    }
}
