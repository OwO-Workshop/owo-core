import Foundation
import OwoSpeakCore

/// Objective-C `NSXPCInterface` contract exported by `owo-core.xpc`.
@objc public protocol OwoSpeakXPCServiceProtocol {
    func transcribePCM(
        _ pcmFloat32Data: Data,
        sampleRateHz: Int,
        language: String,
        reply: @escaping (String?, String?, Double, String?) -> Void
    )
    func healthCheck(_ reply: @escaping (Bool, String) -> Void)
}

/// Concrete XPC worker implementation delegating to an injectable `ASREngine` (`CoreMLANEASREngine`).
public final class SpeakXPCWorker: NSObject, OwoSpeakXPCServiceProtocol, @unchecked Sendable {
    public static let maxPCMBytes = 32 * 1024 * 1024
    private let engine: any ASREngine

    public init(engine: any ASREngine) {
        self.engine = engine
        super.init()
    }

    public func transcribePCM(
        _ pcmFloat32Data: Data,
        sampleRateHz: Int,
        language: String,
        reply: @escaping (String?, String?, Double, String?) -> Void
    ) {
        guard (8_000...384_000).contains(sampleRateHz) else {
            reply(nil, engine.computeUnitsName, 0.0, "sampleRateHz \(sampleRateHz) outside 8000..=384000")
            return
        }
        guard pcmFloat32Data.count <= Self.maxPCMBytes else {
            reply(nil, engine.computeUnitsName, 0.0, "PCM buffer exceeds 32 MiB limit")
            return
        }
        guard pcmFloat32Data.count % MemoryLayout<Float>.size == 0 else {
            reply(nil, engine.computeUnitsName, 0.0, "PCM buffer byte length must be a multiple of 4")
            return
        }
        let sampleCount = pcmFloat32Data.count / MemoryLayout<Float>.size
        var samples = [Float](repeating: 0.0, count: sampleCount)
        _ = samples.withUnsafeMutableBytes { dst in
            pcmFloat32Data.copyBytes(to: dst)
        }
        do {
            let result = try engine.transcribe(samples: samples, sampleRateHz: sampleRateHz, language: language)
            reply(result.text, result.computeUnits, result.confidence, nil)
        } catch {
            reply(nil, engine.computeUnitsName, 0.0, String(describing: error))
        }
    }

    public func healthCheck(_ reply: @escaping (Bool, String) -> Void) {
        reply(true, engine.computeUnitsName)
    }
}

/// `NSXPCListenerDelegate` exporting `SpeakXPCWorker` over `NSXPCConnection`.
public final class SpeakXPCServiceDelegate: NSObject, NSXPCListenerDelegate, @unchecked Sendable {
    private let worker: SpeakXPCWorker

    public init(worker: SpeakXPCWorker) {
        self.worker = worker
        super.init()
    }

    public func listener(_ listener: NSXPCListener, shouldAcceptNewConnection newConnection: NSXPCConnection) -> Bool {
        newConnection.exportedInterface = NSXPCInterface(with: OwoSpeakXPCServiceProtocol.self)
        newConnection.exportedObject = worker
        newConnection.resume()
        return true
    }
}

/// Injectable XPC transport seam bridging `SpeakController` to either `owo-core.xpc` (`NSXPCConnection`),
/// an anonymous `NSXPCListenerEndpoint` (for real Mach IPC tests), or a deterministic in-process `SpeakXPCWorker`.
public final class SpeakXPCClient: ASREngine, @unchecked Sendable {
    public static let defaultServiceName = "dev.owo-workshop.owo-core-xpc"

    public enum Mode: @unchecked Sendable {
        case inProcess(SpeakXPCWorker)
        case liveXPC(serviceName: String)
        case anonymousEndpoint(NSXPCListenerEndpoint)
    }

    public enum XPCError: Error, Sendable, Equatable, CustomStringConvertible {
        case timeout
        case remoteFailure(String)

        public var description: String {
            switch self {
            case .timeout: return "owo-core.xpc request timed out"
            case .remoteFailure(let msg): return "owo-core.xpc failed: \(msg)"
            }
        }
    }

    private let lock = NSLock()
    public let mode: Mode
    private let timeoutSeconds: TimeInterval
    private var liveConnection: NSXPCConnection?
    public let computeUnitsName: String

    public var isLiveXPC: Bool {
        if case .liveXPC = mode { return true }
        return false
    }

    public var liveServiceName: String? {
        if case .liveXPC(let name) = mode { return name }
        return nil
    }

    public init(
        mode: Mode,
        computeUnitsName: String = "cpuAndNeuralEngine",
        timeoutSeconds: TimeInterval = 5.0
    ) {
        self.mode = mode
        self.computeUnitsName = computeUnitsName
        self.timeoutSeconds = timeoutSeconds
    }

    deinit {
        lock.withLock {
            liveConnection?.invalidate()
            liveConnection = nil
        }
    }

    public func healthCheck() throws -> (ok: Bool, computeUnits: String) {
        let sem = DispatchSemaphore(value: 0)
        let box = LockedBox<Result<(Bool, String), XPCError>?>(nil)

        switch mode {
        case .inProcess(let worker):
            worker.healthCheck { ok, units in
                if box.setOnce(.success((ok, units))) { sem.signal() }
            }
        case .liveXPC(let serviceName):
            let proxy = try makeLiveProxy(label: serviceName, makeConnection: { NSXPCConnection(serviceName: serviceName) }) { err in
                if box.setOnce(.failure(.remoteFailure(err.localizedDescription))) { sem.signal() }
            }
            proxy.healthCheck { ok, units in
                if box.setOnce(.success((ok, units))) { sem.signal() }
            }
        case .anonymousEndpoint(let endpoint):
            let proxy = try makeLiveProxy(label: "anonymous-xpc", makeConnection: { NSXPCConnection(listenerEndpoint: endpoint) }) { err in
                if box.setOnce(.failure(.remoteFailure(err.localizedDescription))) { sem.signal() }
            }
            proxy.healthCheck { ok, units in
                if box.setOnce(.success((ok, units))) { sem.signal() }
            }
        }

        return try awaitResult(sem: sem, box: box, emptyMessage: "XPC healthCheck returned no response")
    }

    public func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        var pcmData = Data(capacity: samples.count * MemoryLayout<Float>.size)
        samples.withUnsafeBytes { pcmData.append(contentsOf: $0) }

        let sem = DispatchSemaphore(value: 0)
        let box = LockedBox<Result<TranscriptionResult, XPCError>?>(nil)

        let completion: @Sendable (String?, String?, Double, String?) -> Void = { text, units, confidence, errMsg in
            let outcome: Result<TranscriptionResult, XPCError>
            if let errMsg {
                outcome = .failure(.remoteFailure(errMsg))
            } else {
                outcome = .success(TranscriptionResult(
                    text: text ?? "",
                    language: language,
                    computeUnits: units ?? self.computeUnitsName,
                    confidence: confidence
                ))
            }
            if box.setOnce(outcome) { sem.signal() }
        }

        switch mode {
        case .inProcess(let worker):
            worker.transcribePCM(pcmData, sampleRateHz: sampleRateHz, language: language, reply: completion)
        case .liveXPC(let serviceName):
            let proxy = try makeLiveProxy(label: serviceName, makeConnection: { NSXPCConnection(serviceName: serviceName) }) { err in
                if box.setOnce(.failure(.remoteFailure(err.localizedDescription))) { sem.signal() }
            }
            proxy.transcribePCM(pcmData, sampleRateHz: sampleRateHz, language: language, reply: completion)
        case .anonymousEndpoint(let endpoint):
            let proxy = try makeLiveProxy(label: "anonymous-xpc", makeConnection: { NSXPCConnection(listenerEndpoint: endpoint) }) { err in
                if box.setOnce(.failure(.remoteFailure(err.localizedDescription))) { sem.signal() }
            }
            proxy.transcribePCM(pcmData, sampleRateHz: sampleRateHz, language: language, reply: completion)
        }

        return try awaitResult(sem: sem, box: box, emptyMessage: "empty XPC transcription result")
    }

    private func makeLiveProxy(
        label: String,
        makeConnection: () -> NSXPCConnection,
        onError: @escaping @Sendable (Error) -> Void
    ) throws -> any OwoSpeakXPCServiceProtocol {
        let conn: NSXPCConnection = lock.withLock {
            if let existing = liveConnection {
                return existing
            }
            let created = makeConnection()
            created.remoteObjectInterface = NSXPCInterface(with: OwoSpeakXPCServiceProtocol.self)
            created.invalidationHandler = { [weak self] in
                self?.lock.withLock { self?.liveConnection = nil }
            }
            created.resume()
            liveConnection = created
            return created
        }
        guard let proxy = conn.remoteObjectProxyWithErrorHandler(onError) as? any OwoSpeakXPCServiceProtocol else {
            throw XPCError.remoteFailure("failed to create NSXPC proxy for \(label)")
        }
        return proxy
    }

    private func awaitResult<T>(
        sem: DispatchSemaphore,
        box: LockedBox<Result<T, XPCError>?>,
        emptyMessage: String
    ) throws -> T {
        if sem.wait(timeout: .now() + timeoutSeconds) == .timedOut {
            throw XPCError.timeout
        }
        guard let outcome = box.get() else {
            throw XPCError.remoteFailure(emptyMessage)
        }
        return try outcome.get()
    }
}

private final class LockedBox<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var value: T

    private var isSet = false

    init(_ value: T) {
        self.value = value
    }

    @discardableResult
    func setOnce(_ newValue: T) -> Bool {
        lock.withLock {
            guard !isSet else { return false }
            isSet = true
            value = newValue
            return true
        }
    }

    func get() -> T {
        lock.withLock { value }
    }
}
