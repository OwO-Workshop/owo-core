import Darwin
import Foundation
import OwoCtlSwift
import XCTest
@testable import OwoKit

private final class LockedResult<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var value: T?

    func set(_ newValue: T) {
        lock.withLock { value = newValue }
    }

    func get() -> T? {
        lock.withLock { value }
    }
}

private struct UncheckedBox<T>: @unchecked Sendable {
    let value: T
}

final class WakePipeTests: XCTestCase {
    func testPipeDescriptorFlagsAndCoalescedSignalDrain() throws {
        let pipe = try WakePipe()
        defer { pipe.close() }

        let rfd = pipe.readFileDescriptor
        let wfd = pipe.writeFileDescriptor
        XCTAssertGreaterThanOrEqual(rfd, 0)
        XCTAssertGreaterThanOrEqual(wfd, 0)

        XCTAssertNotEqual(Darwin.fcntl(rfd, F_GETFD) & FD_CLOEXEC, 0)
        XCTAssertNotEqual(Darwin.fcntl(wfd, F_GETFD) & FD_CLOEXEC, 0)
        XCTAssertNotEqual(Darwin.fcntl(rfd, F_GETFL) & O_NONBLOCK, 0)
        XCTAssertNotEqual(Darwin.fcntl(wfd, F_GETFL) & O_NONBLOCK, 0)

        // Coalesce many non-blocking signals and drain cleanly.
        for _ in 0..<100 {
            pipe.signal()
        }
        pipe.drain()

        // Subsequent 0 ms poll must report timedOut (completely drained).
        let outcome = try pollSocketOrWake(socketFD: nil, wakePipe: pipe, timeoutMs: 0)
        XCTAssertEqual(outcome, .timedOut)

        pipe.close()
        XCTAssertEqual(pipe.readFileDescriptor, -1)
        // Closing twice and signaling after close must be safe no-ops.
        pipe.signal()
        pipe.drain()
        pipe.close()
    }

    func testZeroHzIdleBlockingAndImmediateWakeDelivery() throws {
        let pipe = try WakePipe()
        defer { pipe.close() }

        let started = DispatchSemaphore(value: 0)
        let finished = DispatchSemaphore(value: 0)
        let outcomeBox = LockedResult<Result<WakePollOutcome, Error>>()

        let worker = Thread {
            started.signal()
            do {
                let outcome = try pollSocketOrWake(socketFD: nil, wakePipe: pipe, timeoutMs: -1)
                outcomeBox.set(.success(outcome))
            } catch {
                outcomeBox.set(.failure(error))
            }
            finished.signal()
        }
        worker.start()

        XCTAssertEqual(started.wait(timeout: .now() + 1.0), .success)

        // Verify true 0 Hz idle blocking: poll(timeoutMs: -1) must stay asleep while idle.
        XCTAssertEqual(
            finished.wait(timeout: .now() + 0.06),
            .timedOut,
            "pollSocketOrWake(timeoutMs: -1) must block indefinitely at 0 Hz while idle"
        )

        let wakeStart = Date()
        pipe.signal()
        XCTAssertEqual(
            finished.wait(timeout: .now() + 1.0),
            .success,
            "signal() must wake idle pollSocketOrWake immediately"
        )
        let wakeLatencyMs = Date().timeIntervalSince(wakeStart) * 1_000
        XCTAssertLessThan(wakeLatencyMs, 250.0, "wake delivery should complete promptly")

        let result = try XCTUnwrap(outcomeBox.get())
        XCTAssertEqual(try result.get(), .woken)

        // Default drainWakePipe == true must have drained the pipe so a 0 ms poll returns .timedOut.
        XCTAssertEqual(try pollSocketOrWake(socketFD: nil, wakePipe: pipe, timeoutMs: 0), .timedOut)
    }

    func testBoundedTimeoutReturnsTimedOut() throws {
        let pipe = try WakePipe()
        defer { pipe.close() }

        let start = Date()
        let outcome = try pollSocketOrWake(socketFD: nil, wakePipe: pipe, timeoutMs: 30)
        let elapsedMs = Date().timeIntervalSince(start) * 1_000
        XCTAssertEqual(outcome, .timedOut)
        XCTAssertGreaterThanOrEqual(elapsedMs, 20.0)
    }

    func testWaitForFrameOrWakeDeliversWakesAndFramesOverUnixSocket() throws {
        let baseDir = "/tmp/owokit-wake-\(UUID().uuidString.prefix(8))"
        let sockPath = "\(baseDir)/owod.sock"
        defer { try? FileManager.default.removeItem(atPath: baseDir) }

        let listener = try UnixSocketListener.bind(path: sockPath)
        defer { listener.close() }

        let testPolicy = PeerAuthPolicy(verifyCodeSigning: false)
        let serverStreamBox = LockedResult<Result<UnixSocketStream, Error>>()
        let accepted = DispatchSemaphore(value: 0)
        let acceptThread = Thread {
            do {
                let stream = try listener.acceptVerified(timeoutMs: 2_000, policy: testPolicy)
                serverStreamBox.set(.success(stream))
            } catch {
                serverStreamBox.set(.failure(error))
            }
            accepted.signal()
        }
        acceptThread.start()

        let client = try OwoCtlClient.connect(path: sockPath, timeoutMs: 2_000, policy: testPolicy)
        defer { client.close() }
        let clientBox = UncheckedBox(value: client)

        XCTAssertEqual(accepted.wait(timeout: .now() + 2.0), .success)
        let serverStream = try XCTUnwrap(serverStreamBox.get()).get()
        defer { serverStream.close() }

        let wakePipe = try WakePipe()
        defer { wakePipe.close() }

        // 1. Idle 0 Hz waitForFrameOrWake returns nil immediately on wakePipe.signal().
        let wakeFinished = DispatchSemaphore(value: 0)
        let wakeFrameBox = LockedResult<Result<WireFrame?, Error>>()
        let wakeThread = Thread {
            do {
                let frame = try waitForFrameOrWake(client: clientBox.value, wakePipe: wakePipe, timeoutMs: -1)
                wakeFrameBox.set(.success(frame))
            } catch {
                wakeFrameBox.set(.failure(error))
            }
            wakeFinished.signal()
        }
        wakeThread.start()

        XCTAssertEqual(wakeFinished.wait(timeout: .now() + 0.05), .timedOut, "must block at 0 Hz while idle")
        wakePipe.signal()
        XCTAssertEqual(wakeFinished.wait(timeout: .now() + 1.0), .success)
        XCTAssertNil(try XCTUnwrap(wakeFrameBox.get()).get())

        // 2. Incoming frame over the Unix socket wakes waitForFrameOrWake and returns the decoded WireFrame.
        let frameFinished = DispatchSemaphore(value: 0)
        let receivedFrameBox = LockedResult<Result<WireFrame?, Error>>()
        let frameThread = Thread {
            do {
                let frame = try waitForFrameOrWake(client: clientBox.value, wakePipe: wakePipe, timeoutMs: -1)
                receivedFrameBox.set(.success(frame))
            } catch {
                receivedFrameBox.set(.failure(error))
            }
            frameFinished.signal()
        }
        frameThread.start()

        XCTAssertEqual(frameFinished.wait(timeout: .now() + 0.05), .timedOut)
        let pingBytes = try WireCodec.encodeEnvelope(.ping(tsMs: 123_456))
        try serverStream.writeAll(pingBytes)

        XCTAssertEqual(frameFinished.wait(timeout: .now() + 1.0), .success)
        let received = try XCTUnwrap(receivedFrameBox.get()).get()
        XCTAssertEqual(received, .control(.ping(tsMs: 123_456)))

        // 3. Simultaneous frame + wakePipe.signal() must return the frame AND preserve the wake signal
        //    so the caller's next 0 Hz loop iteration wakes immediately without losing the wakeup.
        let ping2Bytes = try WireCodec.encodeEnvelope(.ping(tsMs: 789_012))
        try serverStream.writeAll(ping2Bytes)
        wakePipe.signal()

        let simultaneousFrame = try waitForFrameOrWake(client: client, wakePipe: wakePipe, timeoutMs: 200)
        XCTAssertEqual(simultaneousFrame, .control(.ping(tsMs: 789_012)))

        // Next call must observe the preserved wake signal immediately (returning nil) and drain it.
        let preservedWake = try waitForFrameOrWake(client: client, wakePipe: wakePipe, timeoutMs: 0)
        XCTAssertNil(preservedWake)
        XCTAssertEqual(try pollSocketOrWake(socketFD: nil, wakePipe: wakePipe, timeoutMs: 0), .timedOut)

        // 4. Optional wakePipe == nil works cleanly for socket-only polling (Wave 3 parity).
        let ping3Bytes = try WireCodec.encodeEnvelope(.ping(tsMs: 333_444))
        try serverStream.writeAll(ping3Bytes)
        let sockOnlyOutcome = try pollSocketOrWake(
            socketFD: client.socketFileDescriptor,
            wakePipe: nil,
            timeoutMs: 200
        )
        XCTAssertEqual(sockOnlyOutcome, .socketReadable)
        XCTAssertEqual(try client.nextWireFrame(), .control(.ping(tsMs: 333_444)))
    }

    func testClosedWakePipeCloseFDNegativeAndConcurrentCloseWakeBlockedPoller() throws {
        let pipe = try WakePipe()
        pipe.close()

        XCTAssertThrowsError(try pollSocketOrWake(socketFD: nil, wakePipe: pipe, timeoutMs: 0)) { error in
            guard case OwoCtlError.ioError(_, let code, _) = error else {
                XCTFail("Expected OwoCtlError.ioError(EBADF), got \(error)")
                return
            }
            XCTAssertEqual(code, EBADF)
        }

        // Passing both socketFD == nil and wakePipe == nil must fail closed with EINVAL.
        XCTAssertThrowsError(try pollSocketOrWake(socketFD: nil, wakePipe: nil, timeoutMs: 0)) { error in
            guard case OwoCtlError.ioError(_, let code, _) = error else {
                XCTFail("Expected OwoCtlError.ioError(EINVAL), got \(error)")
                return
            }
            XCTAssertEqual(code, EINVAL)
        }

        let livePipe = try WakePipe()
        defer { livePipe.close() }

        // Passing an already-closed closeFD (-1) must fail closed with EBADF (never block indefinitely).
        XCTAssertThrowsError(
            try pollSocketOrWake(socketFD: nil, wakePipe: livePipe, closeFD: -1, timeoutMs: 100)
        ) { error in
            guard case OwoCtlError.ioError(_, let code, _) = error else {
                XCTFail("Expected OwoCtlError.ioError(EBADF) for closeFD == -1, got \(error)")
                return
            }
            XCTAssertEqual(code, EBADF)
        }

        let closePipe = try WakePipe()
        defer { closePipe.close() }
        closePipe.signal()

        XCTAssertThrowsError(
            try pollSocketOrWake(
                socketFD: nil,
                wakePipe: livePipe,
                closeFD: closePipe.readFileDescriptor,
                timeoutMs: 100
            )
        ) { error in
            guard case OwoCtlError.ioError(_, let code, _) = error else {
                XCTFail("Expected OwoCtlError.ioError(EBADF) on closeFD signal, got \(error)")
                return
            }
            XCTAssertEqual(code, EBADF)
        }

        // Concurrent WakePipe.close() must wake an active 0 Hz pollSocketOrWake with EBADF cleanly.
        let closingPipe = try WakePipe()
        let started = DispatchSemaphore(value: 0)
        let finished = DispatchSemaphore(value: 0)
        let closeResult = LockedResult<Result<WakePollOutcome, Error>>()
        let thread = Thread {
            started.signal()
            do {
                let res = try pollSocketOrWake(socketFD: nil, wakePipe: closingPipe, timeoutMs: -1)
                closeResult.set(.success(res))
            } catch {
                closeResult.set(.failure(error))
            }
            finished.signal()
        }
        thread.start()
        XCTAssertEqual(started.wait(timeout: .now() + 1.0), .success)
        XCTAssertEqual(finished.wait(timeout: .now() + 0.04), .timedOut)

        closingPipe.close()
        XCTAssertEqual(finished.wait(timeout: .now() + 1.0), .success)
        let result = try XCTUnwrap(closeResult.get())
        switch result {
        case .success(let outcome):
            XCTFail("Expected EBADF on concurrent WakePipe.close(), got \(outcome)")
        case .failure(let error):
            guard case OwoCtlError.ioError(_, let code, _) = error else {
                XCTFail("Expected OwoCtlError.ioError(EBADF), got \(error)")
                return
            }
            XCTAssertEqual(code, EBADF)
        }
    }
}
