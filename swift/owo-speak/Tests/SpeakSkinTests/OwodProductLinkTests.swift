import Darwin
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
@testable import SpeakSkin
import XCTest

final class OwodProductLinkTests: XCTestCase {
    func testDeletionTestRemovesShallowSessionLayers() throws {
        let root = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let sources = root.appendingPathComponent("Sources")
        let files = try FileManager.default.subpathsOfDirectory(atPath: sources.path)
            .filter { $0.hasSuffix(".swift") }
        var blob = ""
        for rel in files {
            blob += try String(contentsOf: sources.appendingPathComponent(rel), encoding: .utf8)
            blob += "\n"
        }
        XCTAssertFalse(blob.contains("SpeakSessionBridge"), "SpeakSessionBridge must be deleted")
        XCTAssertFalse(blob.contains("InboundQueuedStateTransport"), "InboundQueuedStateTransport must be deleted")
        XCTAssertFalse(blob.contains("InboundPublishQueue"), "InboundPublishQueue must be deleted")
        XCTAssertFalse(blob.contains("_configRefresher"), "config refresher closure bridge must be deleted")
        XCTAssertFalse(blob.contains("_configWriter"), "config writer closure bridge must be deleted")
        XCTAssertFalse(blob.contains("_globalConfigWriter"), "global config writer closure bridge must be deleted")
        XCTAssertFalse(blob.contains("_authPermReporter"), "auth perm reporter closure bridge must be deleted")
        for removedShadow in [
            "StreamFDTransfer",
            "OwoSpeakCtlSession",
            "SpeakPathPolicy",
            "SpeakConfigEntry",
            "SpeakInjectEvent",
            "SpeakInjectBatchParams",
            "SpeakDaemonBootstrap",
            "SpeakDaemonStack",
            "OwoCtlConstants",
            "OwoCtlValidators",
            "SpeakStreamFdKind",
            "handleEnvelope",
            "handleIncomingStreamOpenNotify",
            "handleIncomingStreamOpen",
            "autoConsumeStreamFDs = false",
            "authPermLatch",
        ] {
            XCTAssertFalse(blob.contains(removedShadow), "\(removedShadow) shadow layer must stay deleted (#690)")
        }
        XCTAssertFalse(
            blob.contains("method: \"config.set\""),
            "Speak must use typed OwoDaemonHost.setConfig(ConfigSetParams) instead of hand-encoded config.set (#690)"
        )
        let appMain = try String(
            contentsOf: sources.appendingPathComponent("OwoSpeakApp/main.swift"),
            encoding: .utf8
        )
        XCTAssertFalse(appMain.contains("runOwodReconnectLoop"), "reconnect loop must leave OwoSpeakApp")
        XCTAssertFalse(appMain.contains("DaemonShutdownGate"), "DaemonShutdownGate must leave OwoSpeakApp")
        XCTAssertFalse(
            appMain.contains("inboundSession?.close()"),
            "OwoSpeakApp/main.swift must rely on stack.signalStop() shutdownTransport() instead of cross-thread close() (#695)"
        )
        XCTAssertFalse(blob.contains("class DaemonShutdownGate"), "DaemonShutdownGate shadow gate must stay deleted (#695)")
        XCTAssertFalse(blob.contains("func ensureRoleClient"), "bespoke ensureRoleClient must stay deleted (#695)")
        XCTAssertTrue(blob.contains("OwodProductLink"), "OwodProductLink must own the Speak owod link")
        XCTAssertTrue(blob.contains("OwoDaemonHost"), "OwodProductLink must use OwoDaemonHost")
        XCTAssertTrue(blob.contains("UnixOwoDaemonLifecycle"), "OwodProductLink must use shared OwoDaemonLifecycle (#695)")
        XCTAssertTrue(blob.contains("OwoRoleClientPool"), "OwodProductLink must use shared OwoRoleClientPool (#695)")
    }

    func testMainSwiftHasNoReconnectLoop() throws {
        let root = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let main = try String(
            contentsOf: root.appendingPathComponent("Sources/OwoSpeakApp/main.swift"),
            encoding: .utf8
        )
        XCTAssertFalse(main.contains("runOwodReconnectLoop"))
        XCTAssertFalse(main.contains("DaemonShutdownGate"))
        XCTAssertTrue(main.contains("stack.run(modeLabel:"))
    }

    func testSequencedPublisherReportsGapInsteadOfSilentEviction() {
        var publisher = SpeakSequencedPublisher(capacity: 64)
        for i in 1...70 {
            publisher.enqueue(key: "speak.status", payload: ["n": JSONValue.int(Int64(i))])
        }
        XCTAssertGreaterThan(publisher.droppedCount, 0)
        XCTAssertTrue(publisher.hasGap)
        let dropped = publisher.droppedCount
        let drained = publisher.drain()
        XCTAssertLessThanOrEqual(drained.items.count, 64)
        XCTAssertNotNil(drained.gap)
        XCTAssertEqual(drained.gap?.droppedCount, dropped)
        XCTAssertEqual(drained.items.last?.sequence, 70)
        XCTAssertEqual(drained.items.map { $0.sequence }, drained.items.map { $0.sequence }.sorted())
    }

    func testSpeakUIActionsAssignsIdempotencyKey() throws {
        let tmp = try makeTempDir("owo-idem")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let vault = try SpeakVault(
            rootDirectory: tmp.appendingPathComponent("vault"),
            encrypt: false,
            keyStore: InMemoryKeyStore()
        )
        let clock = ManualSpeakClock(initialMs: 1_000)
        let controller = SpeakController(
            vault: vault,
            hardMute: HardMuteCoordinator(
                broker: StandaloneHardwareOverlayBroker(),
                clock: clock,
                config: try OverlayLeaseConfig()
            ),
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: SpeakSkinRegistry(initialSkin: "native-minimal"),
            injector: SpeakInputInjector(
                coordinator: SpeakInteractionCoordinator(controller: controller),
                skinRegistry: SpeakSkinRegistry(initialSkin: "native-minimal"),
                fixtureAudio: FixtureAudioCaptureSource()
            )
        )
        SpeakTestPlanes.bind(dispatcher, SpeakFakeControlPlane(standalone: false))
        let seen = LockedStringList()
        let actions = SpeakUIActions(dispatcher: dispatcher) { request in
            if let key = request.idempotencyKey {
                seen.append(key)
            }
            return try dispatcher.dispatchRequest(
                method: "service.call",
                params: try encodeToJSONObject(request)
            )
        }
        let first = try actions.call("snippet_upsert", [
            "trigger": .string("owotest"),
            "expansion": .string("hello"),
        ])
        XCTAssertEqual(seen.items.count, 1)
        XCTAssertFalse(seen.items[0].isEmpty)
        let retry = try actions.call(
            "snippet_upsert",
            [
                "trigger": .string("owotest"),
                "expansion": .string("hello"),
            ],
            idempotencyKey: seen.items[0]
        )
        XCTAssertEqual(first["id"]?.stringValue, retry["id"]?.stringValue)
        XCTAssertEqual(try vault.listSnippets().count, 1)
    }

    func testSignalStopExitsIdleWaitUnder100ms() throws {
        let tmp = try makeTempDir("owo-stop")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let sockPath = tmp.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let serverDone = expectation(description: "mock owod parked after register")
        DispatchQueue.global().async {
            do {
                let conn = try server.acceptVerified(timeoutMs: 5_000)
                defer { conn.close() }
                try Self.completeSpeakHandshake(on: conn)
                while true {
                    let env = try Self.readEnvelope(from: conn)
                    switch env {
                    case .req(let id, _, _):
                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: conn)
                    case .ping(let ts):
                        try Self.writeEnvelope(.pong(tsMs: ts), to: conn)
                    default:
                        break
                    }
                }
            } catch {
                // The stop path closes the socket; a read error is expected.
            }
            serverDone.fulfill()
        }

        let link = try OwodProductLink.assemble(
            options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
            socketPath: sockPath,
            vaultRoot: tmp.appendingPathComponent("vault"),
            lkgConfigURL: tmp.appendingPathComponent("lkg.json"),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmp.path]
        )
        defer { link.close() }

        let finished = LockedUInt64()
        DispatchQueue.global().async {
            link.run(modeLabel: "headless")
            finished.set(1)
        }
        let idleDeadline = Date().addingTimeInterval(2.0)
        while link.inboundSession == nil && Date() < idleDeadline {
            Thread.sleep(forTimeInterval: 0.01)
        }
        XCTAssertNotNil(link.inboundSession)
        Thread.sleep(forTimeInterval: 0.05)
        let t0 = Date()
        link.signalStop()
        let stopDeadline = Date().addingTimeInterval(0.2)
        while finished.get() == 0 && Date() < stopDeadline {
            Thread.sleep(forTimeInterval: 0.001)
        }
        XCTAssertEqual(finished.get(), 1)
        XCTAssertLessThan(Date().timeIntervalSince(t0), 0.100)
        wait(for: [serverDone], timeout: 3.0)
    }

    func testAdvertisedEventsAreEmittedWithSequence() throws {
        let tmp = try makeTempDir("owo-events")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let sockPath = tmp.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let sawState = expectation(description: "speak.state.changed emitted")
        sawState.assertForOverFulfill = false
        let serverDone = expectation(description: "mock owod exited")
        let runDone = expectation(description: "link.run exited")
        let sawSeq = LockedUInt64()
        let sawParams = LockedStringList()
        DispatchQueue.global().async {
            defer { serverDone.fulfill() }
            do {
                let conn = try server.acceptVerified(timeoutMs: 5_000)
                defer { conn.close() }
                try Self.completeSpeakHandshake(on: conn)
                for _ in 0..<40 {
                    let env = try Self.readEnvelope(from: conn)
                    switch env {
                    case .req(let id, "events.emit", let params):
                        if params["topic"]?.stringValue == "speak.state.changed" {
                            sawParams.append(String(describing: params))
                            if let seq = params["seq"]?.uintValue ?? params["payload"]?.objectValue?["sequence"]?.uintValue,
                               seq > sawSeq.get() {
                                sawSeq.set(seq)
                            }
                            try Self.writeEnvelope(.resOk(id: id, result: ["emitted": .bool(true)]), to: conn)
                            sawState.fulfill()
                        } else {
                            try Self.writeEnvelope(.resOk(id: id, result: ["emitted": .bool(true)]), to: conn)
                        }
                    case .req(let id, "service.call", let params) where params["service_id"]?.stringValue == "hw":
                        try Self.writeEnvelope(.resOk(id: id, result: [
                            "lease_id": .string("lease-test-1"),
                            "ttl_ms": .int(30_000),
                        ]), to: conn)
                    case .req(let id, _, _):
                        try Self.writeEnvelope(.resOk(id: id, result: [:]), to: conn)
                    case .notify:
                        break
                    case .ping(let ts):
                        try Self.writeEnvelope(.pong(tsMs: ts), to: conn)
                    default:
                        break
                    }
                }
            } catch {
                // Socket close ends the mock.
            }
        }

        let link = try OwodProductLink.assemble(
            options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
            socketPath: sockPath,
            vaultRoot: tmp.appendingPathComponent("vault"),
            lkgConfigURL: tmp.appendingPathComponent("lkg.json"),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmp.path]
        )
        defer { link.close() }

        DispatchQueue.global().async {
            defer { runDone.fulfill() }
            link.run(modeLabel: "headless")
        }
        Thread.sleep(forTimeInterval: 0.2)
        link.controller.republishCurrentState()
        wait(for: [sawState], timeout: 3.0)
        XCTAssertGreaterThan(sawSeq.get(), 0, "emit params: \(sawParams.items)")
        link.signalStop()
        wait(for: [runDone], timeout: 5.0)
        link.close()
        server.close()
        wait(for: [serverDone], timeout: 5.0)
    }

    func testRunReconnectsAfterOutboundPoison() throws {
        let tmp = try makeTempDir("owo-poison-run")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let sockPath = tmp.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let firstHello = expectation(description: "first product session")
        let secondHello = expectation(description: "reconnected product session")
        let serverDone = expectation(description: "mock owod exited")
        let poisonArmed = DispatchSemaphore(value: 0)
        DispatchQueue.global().async {
            defer { serverDone.fulfill() }
            do {
                let first = try server.acceptVerified(timeoutMs: 5_000)
                defer { first.close() }
                try Self.completeSpeakHandshake(on: first)
                firstHello.fulfill()
                poisonArmed.wait()
                let env = try Self.readEnvelope(from: first)
                if case .req = env {
                    try Self.writeEnvelope(.resOk(id: 99, result: [:]), to: first)
                }
                let second = try server.acceptVerified(timeoutMs: 8_000)
                defer { second.close() }
                try Self.completeSpeakHandshake(on: second)
                secondHello.fulfill()
                while true {
                    let next = try Self.readEnvelope(from: second)
                    switch next {
                    case .req(let id, _, _):
                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: second)
                    case .ping(let ts):
                        try Self.writeEnvelope(.pong(tsMs: ts), to: second)
                    default:
                        break
                    }
                }
            } catch {
                // Stop closes the socket.
            }
        }

        let link = try OwodProductLink.assemble(
            options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
            socketPath: sockPath,
            vaultRoot: tmp.appendingPathComponent("vault"),
            lkgConfigURL: tmp.appendingPathComponent("lkg.json"),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmp.path]
        )
        defer { link.close() }
        link.reconnectBackoff = BackoffConfig(initialMs: 20, maxMs: 40, jitterPct: 0)

        let finished = expectation(description: "run exited")
        DispatchQueue.global().async {
            link.run(modeLabel: "headless")
            finished.fulfill()
        }
        wait(for: [firstHello], timeout: 3.0)
        Thread.sleep(forTimeInterval: 0.1)
        poisonArmed.signal()
        link.controller.republishCurrentState()
        wait(for: [secondHello], timeout: 5.0)
        link.signalStop()
        wait(for: [finished], timeout: 2.0)
        link.close()
        server.close()
        wait(for: [serverDone], timeout: 5.0)
    }

    func testDirectoryWatcherWakesReconnectBeforeBackoffTimeout() throws {
        let tmp = try makeTempDir("owo-watch-run")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let sockPath = tmp.appendingPathComponent("owod.sock").path

        let link = try OwodProductLink.assemble(
            options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
            socketPath: sockPath,
            vaultRoot: tmp.appendingPathComponent("vault"),
            lkgConfigURL: tmp.appendingPathComponent("lkg.json"),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmp.path]
        )
        defer { link.close() }
        XCTAssertTrue(link.isStandalone)
        link.reconnectBackoff = BackoffConfig(initialMs: 4_000, maxMs: 4_000, jitterPct: 0)

        let finished = expectation(description: "run exited")
        DispatchQueue.global().async {
            link.run(modeLabel: "headless")
            finished.fulfill()
        }
        Thread.sleep(forTimeInterval: 0.15)

        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }
        let connected = expectation(description: "watcher reconnect handshake")
        let serverDone = expectation(description: "mock owod exited")
        DispatchQueue.global().async {
            defer { serverDone.fulfill() }
            do {
                let conn = try server.acceptVerified(timeoutMs: 3_000)
                defer { conn.close() }
                try Self.completeSpeakHandshake(on: conn)
                connected.fulfill()
                while true {
                    let env = try Self.readEnvelope(from: conn)
                    switch env {
                    case .req(let id, _, _):
                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: conn)
                    case .ping(let ts):
                        try Self.writeEnvelope(.pong(tsMs: ts), to: conn)
                    default:
                        break
                    }
                }
            } catch {
                // Stop closes the socket.
            }
        }

        let t0 = Date()
        wait(for: [connected], timeout: 2.0)
        XCTAssertLessThan(Date().timeIntervalSince(t0), 2.0, "directory watcher must wake reconnect before the 4s backoff")
        link.signalStop()
        wait(for: [finished], timeout: 2.0)
        link.close()
        server.close()
        wait(for: [serverDone], timeout: 5.0)
    }

    func testRunHaltsFailClosedOnSecurityHalted() throws {
        let tmp = try makeTempDir("owo-sec-run")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let sockPath = tmp.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let parked = expectation(description: "first session parked")
        let serverDone = expectation(description: "mock owod exited")
        let closeFirst = DispatchSemaphore(value: 0)
        DispatchQueue.global().async {
            defer { serverDone.fulfill() }
            do {
                let conn = try server.acceptVerified(timeoutMs: 5_000)
                defer { conn.close() }
                try Self.completeSpeakHandshake(on: conn)
                parked.fulfill()
                closeFirst.wait()
            } catch {
                parked.fulfill()
            }
        }

        let link = try OwodProductLink.assemble(
            options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
            socketPath: sockPath,
            vaultRoot: tmp.appendingPathComponent("vault"),
            lkgConfigURL: tmp.appendingPathComponent("lkg.json"),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmp.path]
        )
        defer { link.close() }
        link.reconnectBackoff = BackoffConfig(initialMs: 20, maxMs: 40, jitterPct: 0)

        let finished = expectation(description: "run halted")
        DispatchQueue.global().async {
            link.run(modeLabel: "headless")
            finished.fulfill()
        }
        wait(for: [parked], timeout: 3.0)
        XCTAssertEqual(Darwin.chmod(sockPath, 0o666), 0)
        closeFirst.signal()
        wait(for: [finished], timeout: 3.0)
        XCTAssertNil(link.inboundSession)
        link.close()
        server.close()
        wait(for: [serverDone], timeout: 5.0)
    }

    func testBackpressureBurstEmitsGapInsteadOfSilentDrop() throws {
        let tmp = try makeTempDir("owo-gap-run")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let sockPath = tmp.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let handshakeDone = expectation(description: "handshake complete")
        let serverDone = expectation(description: "mock owod exited")
        let runDone = expectation(description: "link.run exited")
        let releaseReads = DispatchSemaphore(value: 0)
        let sawGap = expectation(description: "gap publish observed")
        sawGap.assertForOverFulfill = false
        let gapSeen = LockedUInt64()
        DispatchQueue.global().async {
            defer { serverDone.fulfill() }
            do {
                let conn = try server.acceptVerified(timeoutMs: 5_000)
                defer { conn.close() }
                try Self.completeSpeakHandshake(on: conn)
                handshakeDone.fulfill()
                releaseReads.wait()
                for _ in 0..<120 {
                    let env = try Self.readEnvelope(from: conn)
                    switch env {
                    case .req(let id, "state.publish", let params):
                        let payload = params["payload"]?.objectValue
                        if payload?["gap"]?.boolValue == true || params["gap"]?.boolValue == true {
                            gapSeen.set(1)
                            sawGap.fulfill()
                        } else if (payload?["sequence"]?.uintValue ?? 0) == 0 {
                            throw OwoCtlError.invalidFrame("published snapshot missing sequence")
                        }
                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: conn)
                    case .req(let id, _, _):
                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: conn)
                    case .ping(let ts):
                        try Self.writeEnvelope(.pong(tsMs: ts), to: conn)
                    default:
                        break
                    }
                }
            } catch {
                // Stop closes the socket.
            }
        }

        let link = try OwodProductLink.assemble(
            options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
            socketPath: sockPath,
            vaultRoot: tmp.appendingPathComponent("vault"),
            lkgConfigURL: tmp.appendingPathComponent("lkg.json"),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmp.path]
        )
        defer { link.close() }

        DispatchQueue.global().async {
            defer { runDone.fulfill() }
            link.run(modeLabel: "headless")
        }
        wait(for: [handshakeDone], timeout: 3.0)
        for i in 1...70 {
            link.controller.republishCurrentState()
            _ = i
        }
        releaseReads.signal()
        wait(for: [sawGap], timeout: 5.0)
        XCTAssertEqual(gapSeen.get(), 1, "overflow must emit an explicit gap publish")
        link.signalStop()
        wait(for: [runDone], timeout: 5.0)
        link.close()
        server.close()
        wait(for: [serverDone], timeout: 5.0)
    }

    func testDictationEmitsAudioMutedEvent() throws {
        let tmp = try makeTempDir("owo-mute-evt")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let sockPath = tmp.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let sawMuted = expectation(description: "speak.audio.muted muted=true emitted")
        sawMuted.assertForOverFulfill = false
        let sawStartReply = expectation(description: "dictation_start replied")
        sawStartReply.assertForOverFulfill = false
        let serverDone = expectation(description: "mock owod exited")
        let acceptDone = expectation(description: "mock owod client accept loop exited")
        let runDone = expectation(description: "link.run exited")
        let stopping = LockedUInt64()
        let hwClientCalls = LockedUInt64()
        let serverErr = LockedStringBox()
        let clientGroup = DispatchGroup()
        DispatchQueue.global().async {
            var spawnedAccept = false
            defer {
                if !spawnedAccept { acceptDone.fulfill() }
                serverDone.fulfill()
            }
            do {
                let conn = try server.acceptVerified(timeoutMs: 5_000)
                defer { conn.close() }
                try Self.completeSpeakHandshake(on: conn)

                spawnedAccept = true
                DispatchQueue.global().async {
                    defer { acceptDone.fulfill() }
                    while stopping.get() == 0 {
                        let client: StreamBox
                        do {
                            guard let accepted = try Self.acceptNextMockConnection(from: server) else {
                                continue
                            }
                            client = StreamBox(accepted)
                        } catch {
                            break
                        }
                        clientGroup.enter()
                        DispatchQueue.global().async {
                            defer {
                                client.stream.close()
                                clientGroup.leave()
                            }
                            do {
                                guard case .req(let helloID, "hello", let helloParams) = try Self.readEnvelope(from: client.stream),
                                      helloParams["role"]?.stringValue == "client"
                                else {
                                    throw OwoCtlError.invalidFrame("expected role=client hello for hw slot")
                                }
                                try Self.writeEnvelope(.resOk(id: helloID, result: Self.helloResultPayload()), to: client.stream)
                                while stopping.get() == 0 {
                                    guard try client.stream.pollReadable(timeoutMs: 50) else { continue }
                                    let env = try Self.readEnvelope(from: client.stream)
                                    switch env {
                                    case .req(let id, "service.call", let params) where params["service_id"]?.stringValue == "hw":
                                        hwClientCalls.increment()
                                        try Self.writeEnvelope(.resOk(id: id, result: [
                                            "lease_id": .string("lease-mute-1"),
                                            "tier": .int(3),
                                            "tier_name": .string("overlay"),
                                            "audio_policy": .string("mute"),
                                            "audio_muted": .bool(true),
                                            "ttl_ms": .int(30_000),
                                        ]), to: client.stream)
                                    case .req(let id, _, _):
                                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: client.stream)
                                    case .ping(let ts):
                                        try Self.writeEnvelope(.pong(tsMs: ts), to: client.stream)
                                    default:
                                        break
                                    }
                                }
                            } catch {
                                if stopping.get() == 0 {
                                    serverErr.set("client: \(error)")
                                }
                            }
                        }
                    }
                }

                try Self.writeEnvelope(.req(
                    id: 10,
                    method: "service.call",
                    params: [
                        "service_id": .string("speak"),
                        "action": .string("dictation_start"),
                        "arguments": .object([:]),
                    ]
                ), to: conn)
                while stopping.get() == 0 {
                    let env = try Self.readEnvelope(from: conn)
                    switch env {
                    case .req(let id, "events.emit", let params):
                        if params["topic"]?.stringValue == "speak.audio.muted",
                           params["payload"]?.objectValue?["muted"]?.boolValue == true {
                            sawMuted.fulfill()
                        }
                        try Self.writeEnvelope(.resOk(id: id, result: ["emitted": .bool(true)]), to: conn)
                    case .req(_, "service.call", let params):
                        throw OwoCtlError.invalidFrame("outbound service.call must use role=client pool, not role=product: \(params)")
                    case .resOk(let id, _) where id == 10:
                        sawStartReply.fulfill()
                    case .req(let id, _, _):
                        try Self.writeEnvelope(.resOk(id: id, result: [:]), to: conn)
                    case .ping(let ts):
                        try Self.writeEnvelope(.pong(tsMs: ts), to: conn)
                    default:
                        break
                    }
                }
            } catch {
                if stopping.get() == 0 {
                    serverErr.set("product: \(error)")
                }
            }
        }

        let link = try OwodProductLink.assemble(
            options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
            socketPath: sockPath,
            vaultRoot: tmp.appendingPathComponent("vault"),
            lkgConfigURL: tmp.appendingPathComponent("lkg.json"),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmp.path]
        )
        defer { link.close() }

        DispatchQueue.global().async {
            defer { runDone.fulfill() }
            link.run(modeLabel: "headless")
        }
        wait(for: [sawMuted, sawStartReply], timeout: 4.0)
        XCTAssertGreaterThanOrEqual(hwClientCalls.get(), 1, "hw lease_acquire must route via role=client pool")
        stopping.set(1)
        link.signalStop()
        wait(for: [runDone], timeout: 5.0)
        link.close()
        server.close()
        wait(for: [serverDone, acceptDone], timeout: 5.0)
        XCTAssertEqual(clientGroup.wait(timeout: .now() + 5.0), .success)
        XCTAssertNil(serverErr.get(), serverErr.get() ?? "")
    }

    func testGlobalDisplayBiomeWritesUseUIClientRole() throws {
        let tmp = try makeTempDir("owo-global-cfg")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let sockPath = tmp.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let productWrites = LockedStringList()
        let clientWrites = LockedStringList()
        let serverErr = LockedStringBox()
        let stopping = LockedUInt64()
        let handshakeDone = expectation(description: "product handshake complete")
        let clientWrote = expectation(description: "role=client wrote display.biome")
        let productDone = expectation(description: "product server thread exited")
        let clientDone = expectation(description: "client server thread exited")
        let serveDone = expectation(description: "link.serve exited")

        DispatchQueue.global().async {
            var spawnedClient = false
            defer {
                if !spawnedClient { clientDone.fulfill() }
                productDone.fulfill()
            }
            do {
                let product = try server.acceptVerified(timeoutMs: 5_000)
                defer { product.close() }
                try Self.completeSpeakHandshake(on: product)
                handshakeDone.fulfill()

                spawnedClient = true
                DispatchQueue.global().async {
                    defer { clientDone.fulfill() }
                    do {
                        let client = try server.acceptVerified(timeoutMs: 5_000)
                        defer { client.close() }
                        guard case .req(let helloID, "hello", let hello) = try Self.readEnvelope(from: client),
                              hello["role"]?.stringValue == "client"
                        else {
                            throw OwoCtlError.invalidFrame("expected role=client hello for global config")
                        }
                        try Self.writeEnvelope(.resOk(id: helloID, result: Self.helloResultPayload()), to: client)
                        while true {
                            let env = try Self.readEnvelope(from: client)
                            switch env {
                            case .req(let id, "config.set", let params):
                                if case .array(let entries)? = params["entries"] {
                                    for item in entries {
                                        if let key = item.objectValue?["key"]?.stringValue,
                                           let val = item.objectValue?["value"]?.stringValue {
                                            clientWrites.append("\(key)=\(val)")
                                        }
                                    }
                                }
                                try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: client)
                                clientWrote.fulfill()
                            case .req(let id, _, _):
                                try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: client)
                            case .ping(let ts):
                                try Self.writeEnvelope(.pong(tsMs: ts), to: client)
                            default:
                                break
                            }
                        }
                    } catch {
                        if stopping.get() == 0 {
                            serverErr.set("client: \(error)")
                        }
                    }
                }

                while true {
                    let env = try Self.readEnvelope(from: product)
                    switch env {
                    case .req(let id, "config.set", let params):
                        if case .array(let entries)? = params["entries"] {
                            for item in entries {
                                if let key = item.objectValue?["key"]?.stringValue {
                                    productWrites.append(key)
                                    if key == "display.biome" || key.hasPrefix("display.") {
                                        try Self.writeEnvelope(.resErr(
                                            id: id,
                                            error: ErrorObject(
                                                code: .forbidden,
                                                message: "role='product' is forbidden from writing protected key '\(key)'",
                                                retryable: false
                                            )
                                        ), to: product)
                                        throw OwoCtlError.invalidFrame("product host wrote protected key \(key)")
                                    }
                                }
                            }
                        }
                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: product)
                    case .req(let id, _, _):
                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: product)
                    case .ping(let ts):
                        try Self.writeEnvelope(.pong(tsMs: ts), to: product)
                    default:
                        break
                    }
                }
            } catch {
                if stopping.get() == 0 {
                    serverErr.set("product: \(error)")
                }
            }
        }

        let link = try OwodProductLink.assemble(
            options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
            socketPath: sockPath,
            vaultRoot: tmp.appendingPathComponent("vault"),
            lkgConfigURL: tmp.appendingPathComponent("lkg.json"),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmp.path]
        )
        defer { link.close() }

        wait(for: [handshakeDone], timeout: 5.0)
        DispatchQueue.global().async {
            defer { serveDone.fulfill() }
            try? link.serve()
        }
        _ = try link.dispatcher.applyGlobalDisplayBiome("nord-clean")
        wait(for: [clientWrote], timeout: 4.0)
        XCTAssertNil(serverErr.get())
        XCTAssertFalse(productWrites.items.contains("display.biome"))
        XCTAssertTrue(clientWrites.items.contains("display.biome=minimal"))
        XCTAssertEqual(clientWrites.items.last, "display.color_scheme=nord-clean")
        stopping.set(1)
        link.signalStop()
        wait(for: [serveDone], timeout: 5.0)
        link.close()
        server.close()
        wait(for: [productDone, clientDone], timeout: 5.0)
    }

    func testSpeakUIActionsSkinSetDoesNotDeadlockOnUIClient() throws {
        let tmp = try makeTempDir("owo-ui-skin")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let sockPath = tmp.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let productWrites = LockedStringList()
        let clientWrites = LockedStringList()
        let serverErr = LockedStringBox()
        let stopping = LockedUInt64()
        let handshakeDone = expectation(description: "product handshake complete")
        let skinReplied = expectation(description: "SpeakUIActions skin_set replied")
        let productDone = expectation(description: "product server thread exited")
        let acceptDone = expectation(description: "client accept loop exited")
        let serveDone = expectation(description: "link.serve exited")
        let clientGroup = DispatchGroup()
        let productLock = NSLock()
        let skinReply = LockedStringBox()

        DispatchQueue.global().async {
            var spawnedAccept = false
            defer {
                if !spawnedAccept { acceptDone.fulfill() }
                productDone.fulfill()
            }
            do {
                let product = StreamBox(try server.acceptVerified(timeoutMs: 5_000))
                defer { product.stream.close() }
                try Self.completeSpeakHandshake(on: product.stream)
                handshakeDone.fulfill()

                spawnedAccept = true
                DispatchQueue.global().async {
                    defer { acceptDone.fulfill() }
                    while stopping.get() == 0 {
                        let client: StreamBox
                        do {
                            // Short accept poll ensures teardown releases `dupFd` promptly without leaking FDs.
                            client = StreamBox(try server.acceptVerified(timeoutMs: 50))
                        } catch OwoCtlError.timeout {
                            continue
                        } catch {
                            break
                        }
                        clientGroup.enter()
                        DispatchQueue.global().async {
                            defer {
                                client.stream.close()
                                clientGroup.leave()
                            }
                            do {
                                guard case .req(let helloID, "hello", let hello) = try Self.readEnvelope(from: client.stream),
                                      hello["role"]?.stringValue == "client"
                                else {
                                    throw OwoCtlError.invalidFrame("expected role=client hello")
                                }
                                try Self.writeEnvelope(.resOk(id: helloID, result: Self.helloResultPayload()), to: client.stream)
                                while true {
                                    let env = try Self.readEnvelope(from: client.stream)
                                    switch env {
                                    case .req(let id, "service.call", let params):
                                        productLock.lock()
                                        do {
                                            try Self.writeEnvelope(.req(id: 20, method: "service.call", params: params), to: product.stream)
                                            productLock.unlock()
                                        } catch {
                                            productLock.unlock()
                                            throw error
                                        }
                                        let deadline = Date().addingTimeInterval(3.0)
                                        while skinReply.get() == nil, Date() < deadline {
                                            Thread.sleep(forTimeInterval: 0.01)
                                        }
                                        guard skinReply.get() != nil else {
                                            throw OwoCtlError.invalidFrame("product did not reply to forwarded skin_set")
                                        }
                                        try Self.writeEnvelope(.resOk(id: id, result: [
                                            "skin": .string("graphite"),
                                            "display_biome": .string("graphite"),
                                        ]), to: client.stream)
                                    case .req(let id, "config.set", let params):
                                        if case .array(let entries)? = params["entries"] {
                                            for item in entries {
                                                if let key = item.objectValue?["key"]?.stringValue,
                                                   let val = item.objectValue?["value"]?.stringValue {
                                                    clientWrites.append("\(key)=\(val)")
                                                }
                                            }
                                        }
                                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: client.stream)
                                    case .req(let id, _, _):
                                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: client.stream)
                                    case .ping(let ts):
                                        try Self.writeEnvelope(.pong(tsMs: ts), to: client.stream)
                                    default:
                                        break
                                    }
                                }
                            } catch {
                                if stopping.get() == 0 {
                                    serverErr.set("client: \(error)")
                                }
                            }
                        }
                    }
                }

                while true {
                    let env = try Self.readEnvelope(from: product.stream)
                    switch env {
                    case .resOk(let id, let result) where id == 20:
                        skinReply.set(result["display_biome"]?.stringValue ?? result["skin"]?.stringValue ?? "ok")
                    case .req(let id, "config.set", let params):
                        if case .array(let entries)? = params["entries"] {
                            for item in entries {
                                if let key = item.objectValue?["key"]?.stringValue {
                                    productWrites.append(key)
                                    if key == "display.biome" || key.hasPrefix("display.") {
                                        productLock.lock()
                                        defer { productLock.unlock() }
                                        try Self.writeEnvelope(.resErr(
                                            id: id,
                                            error: ErrorObject(
                                                code: .forbidden,
                                                message: "role='product' is forbidden from writing protected key '\(key)'",
                                                retryable: false
                                            )
                                        ), to: product.stream)
                                        throw OwoCtlError.invalidFrame("product host wrote protected key \(key)")
                                    }
                                }
                            }
                        }
                        productLock.lock()
                        defer { productLock.unlock() }
                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: product.stream)
                    case .req(let id, _, _):
                        productLock.lock()
                        defer { productLock.unlock() }
                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: product.stream)
                    case .ping(let ts):
                        productLock.lock()
                        defer { productLock.unlock() }
                        try Self.writeEnvelope(.pong(tsMs: ts), to: product.stream)
                    default:
                        break
                    }
                }
            } catch {
                if stopping.get() == 0 {
                    serverErr.set("product: \(error)")
                }
            }
        }

        let link = try OwodProductLink.assemble(
            options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
            socketPath: sockPath,
            vaultRoot: tmp.appendingPathComponent("vault"),
            lkgConfigURL: tmp.appendingPathComponent("lkg.json"),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmp.path]
        )
        defer { link.close() }

        wait(for: [handshakeDone], timeout: 5.0)
        DispatchQueue.global().async {
            defer { serveDone.fulfill() }
            try? link.serve()
        }

        let actions = SpeakUIActions(stack: link)
        let uiErr = LockedStringBox()
        DispatchQueue.global().async {
            do {
                let reply = try actions.call("skin_set", ["skin": .string("graphite")])
                if (reply["display_biome"]?.stringValue == "minimal"
                    && reply["display_color_scheme"]?.stringValue == "graphite")
                    || reply["skin"]?.stringValue == "graphite"
                {
                    skinReplied.fulfill()
                } else {
                    uiErr.set("unexpected skin_set reply: \(reply)")
                    skinReplied.fulfill()
                }
            } catch {
                uiErr.set(String(describing: error))
                skinReplied.fulfill()
            }
        }
        wait(for: [skinReplied], timeout: 4.0)
        XCTAssertNil(uiErr.get(), uiErr.get() ?? "")
        XCTAssertNil(serverErr.get(), serverErr.get() ?? "")
        XCTAssertFalse(productWrites.items.contains("display.biome"))
        XCTAssertTrue(clientWrites.items.contains("display.biome=minimal"))
        XCTAssertTrue(clientWrites.items.contains("display.color_scheme=graphite"))
        stopping.set(1)
        link.signalStop()
        wait(for: [serveDone], timeout: 5.0)
        link.close()
        server.close()
        wait(for: [productDone, acceptDone], timeout: 5.0)
        XCTAssertEqual(clientGroup.wait(timeout: .now() + 5.0), .success)
    }

    func testIncomingStreamOpenVerifiesFstatKindAndLeaksZeroKernelFDs() throws {
        let tmp = try makeTempDir("owo-stream-open-fd")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let sockPath = tmp.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let shmDir = tmp.appendingPathComponent("server-shm", isDirectory: true)
        let (serverShmSlot, serverShmFD) = try RmsShmSlot.createUnlinked(in: shmDir)
        defer { serverShmFD.close() }
        _ = try serverShmSlot.writeBands([Float](repeating: 0.75, count: 32), flags: RmsShmSlot.speechDetectedFlag)

        var badSock: [Int32] = [-1, -1]
        XCTAssertEqual(Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &badSock), 0)
        let badSockFD = badSock[0]
        let badSockPeerFD = badSock[1]
        defer {
            _ = Darwin.close(badSockFD)
            _ = Darwin.close(badSockPeerFD)
        }

        // Snapshot open FDs before spawning `server.acceptVerified`, which holds a temporary `dupFd` while polling.
        let fdsBefore = Self.countOpenFDs()
        let handshakeDone = expectation(description: "product connected")
        let serverDone = expectation(description: "server sent valid shm + wrong-kind socket stream.open notifies")
        let serverErr = LockedStringBox()

        DispatchQueue.global().async {
            defer { serverDone.fulfill() }
            do {
                let conn = try server.acceptVerified(timeoutMs: 5_000)
                defer { conn.close() }
                try Self.completeSpeakHandshake(on: conn)
                handshakeDone.fulfill()

                // 1. Valid unlinked 0600 shm FD attached via notify("stream.open") + SCM_RIGHTS
                //    (interleaved with Speak's initial publishAppliedConfigRev outbound RPC).
                try Self.writeEnvelope(.notify(
                    method: "stream.open",
                    seq: 1,
                    tsMs: 1_000,
                    params: [
                        "stream_id": .uint(101),
                        "transport": .string("shm"),
                        "fd_kind": .string("shm"),
                    ]
                ), to: conn)
                try StreamFdHandoff.send(sockFD: conn.fd, streamID: 101, fd: serverShmFD.fd)

                // 2. Sentinel status RPC confirms framing stayed synchronized after interleaved shm handoff.
                try Self.writeEnvelope(.req(
                    id: 50,
                    method: "service.call",
                    params: [
                        "service_id": .string("speak"),
                        "action": .string("status"),
                        "arguments": .object([:]),
                    ]
                ), to: conn)
                var gotSentinel = false
                while !gotSentinel {
                    let env = try Self.readEnvelope(from: conn)
                    switch env {
                    case .resOk(let id, _) where id == 50:
                        gotSentinel = true
                    case .req(let id, _, _):
                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: conn)
                    case .ping(let ts):
                        try Self.writeEnvelope(.pong(tsMs: ts), to: conn)
                    default:
                        break
                    }
                }

                // 3. Wrong FD kind (socket sent for fd_kind="shm") must fail closed & poison without leaking FDs.
                try Self.writeEnvelope(.notify(
                    method: "stream.open",
                    seq: 2,
                    tsMs: 1_001,
                    params: [
                        "stream_id": .uint(102),
                        "transport": .string("shm"),
                        "fd_kind": .string("shm"),
                    ]
                ), to: conn)
                try StreamFdHandoff.send(sockFD: conn.fd, streamID: 102, fd: badSockFD)
            } catch {
                serverErr.set("\(error)")
            }
        }

        var attachedCount = 0
        var secondServeErr: Error?

        do {
            let link = try OwodProductLink.assemble(
                options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
                socketPath: sockPath,
                vaultRoot: tmp.appendingPathComponent("vault"),
                lkgConfigURL: tmp.appendingPathComponent("lkg.json"),
                keyStore: InMemoryKeyStore(),
                environment: ["OWO_HOME": tmp.path]
            )
            defer { link.close() }

            wait(for: [handshakeDone], timeout: 5.0)
            // First serve: receives interleaved valid shm stream.open (even during publishAppliedConfigRev)
            // and answers sentinel status RPC cleanly.
            try link.serve(maxRequests: 1, pollIntervalMs: 250)
            attachedCount = link.controller.attachedRmsStreamCount

            // Second serve: receives wrong-kind socket for fd_kind="shm"; must fail closed & poison socket.
            do {
                try link.serve(maxRequests: 1, pollIntervalMs: 250)
            } catch {
                secondServeErr = error
            }
            XCTAssertEqual(link.controller.attachedRmsStreamCount, 1, "wrong-kind socket must not attach")
        }

        wait(for: [serverDone], timeout: 5.0)
        let fdsAfter = Self.countOpenFDs()

        XCTAssertNil(serverErr.get(), serverErr.get() ?? "")
        XCTAssertEqual(attachedCount, 1, "valid shm stream.open must attach even when interleaved with outbound RPC")
        if case OwoCtlError.invalidFrame? = secondServeErr {
            XCTAssertNotNil(secondServeErr)
        } else {
            XCTFail("wrong-kind stream.open must fail closed with invalidFrame, got \(String(describing: secondServeErr))")
        }
        XCTAssertEqual(fdsAfter, fdsBefore, "incoming stream.open handoffs must leak zero kernel FDs")
    }

    private static func countOpenFDs() -> Int {
        var count = 0
        for fd in Int32(0)..<Int32(256) where Darwin.fcntl(fd, F_GETFD) >= 0 {
            count += 1
        }
        return count
    }

    private func makeTempDir(_ prefix: String) throws -> URL {
        let url = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(
            at: url,
            withIntermediateDirectories: true,
            attributes: [.posixPermissions: 0o700]
        )
        return url
    }

    private static func completeSpeakHandshake(on conn: UnixSocketStream) throws {
        func expectReq(_ method: String) throws -> UInt64 {
            let env = try readEnvelope(from: conn)
            guard case .req(let id, let got, _) = env, got == method else {
                throw OwoCtlError.invalidFrame("expected \(method), got \(env)")
            }
            return id
        }
        let helloID = try expectReq("hello")
        try writeEnvelope(.resOk(id: helloID, result: helloResultPayload()), to: conn)
        let configID = try expectReq("config.get")
        try writeEnvelope(.resOk(id: configID, result: [
            "entries": .array([]),
            "config_rev": .int(1),
        ]), to: conn)
        let subID = try expectReq("events.subscribe")
        try writeEnvelope(.resOk(id: subID, result: [
            "subscribed": .array([.string("config.changed")]),
        ]), to: conn)
        let regID = try expectReq("service.register")
        try writeEnvelope(.resOk(id: regID, result: [
            "registered": .bool(true),
            "service_id": .string("speak"),
            "registry_rev": .int(1),
        ]), to: conn)
    }

    private static func helloResultPayload() -> [String: JSONValue] {
        [
            "protocol": .string("owo-ctl"),
            "negotiated_protocol_version": .string("2.0.0"),
            "server_protocol_version": .string("2.0.0"),
            "server_min_protocol_version": .string("2.0.0"),
            "daemon_version": .string("2.0.0"),
            "session_id": .string("ses_0000000000000001"),
            "max_frame_bytes": .int(262_144),
            "ping_interval_ms": .int(0),
            "idle_timeout_ms": .int(45_000),
            "capabilities": .array([.string("commands"), .string("state")]),
            "snapshot": .object(["theme_preset": .string("owo_brass"), "config_rev": .int(1)]),
            "features": .array([.string(FEATURE_INBAND_STREAMS), .string(FEATURE_RPC_CANCEL)]),
            "hub_epoch": .int(1),
        ]
    }

    func testLiveStudioBackendConfigSetAndConfigChangedAdvancesRevBeforeCallback() async throws {
        let tmp = try makeTempDir("owo-studio-live-cfg")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let sockPath = tmp.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let handshakeDone = expectation(description: "product connected")
        let reloadApplied = expectation(description: "config.changed reloaded into store")
        let productDone = expectation(description: "product server thread exited")
        let clientDone = expectation(description: "client server thread exited")
        let serveDone = expectation(description: "link.serve exited")
        let serverErr = LockedStringBox()
        let stopping = LockedUInt64()
        let clientConfigWrites = LockedStringList()
        final class MockConfigState: @unchecked Sendable {
            private let lock = NSLock()
            private var autoPaste = true
            private var rev: UInt64 = 1

            func commit(autoPaste next: Bool) -> UInt64 {
                lock.withLock {
                    autoPaste = next
                    rev += 1
                    return rev
                }
            }

            func snapshot() -> (autoPaste: Bool, rev: UInt64) {
                lock.withLock { (autoPaste, rev) }
            }
        }
        let mockState = MockConfigState()

        SpeakDetachedDispatch.async(on: DispatchQueue.global()) {
            var spawnedClient = false
            defer {
                if !spawnedClient { clientDone.fulfill() }
                productDone.fulfill()
            }
            do {
                let productConn = try server.acceptVerified(timeoutMs: 5_000)
                let product = StreamBox(productConn)
                defer { product.stream.close() }
                let productLock = NSLock()
                try Self.completeSpeakHandshake(on: product.stream)
                handshakeDone.fulfill()

                spawnedClient = true
                SpeakDetachedDispatch.async(on: DispatchQueue.global()) {
                    defer { clientDone.fulfill() }
                    do {
                        let clientConn = try server.acceptVerified(timeoutMs: 5_000)
                        let client = StreamBox(clientConn)
                        defer { client.stream.close() }
                        while true {
                            let env = try Self.readEnvelope(from: client.stream)
                            switch env {
                            case .req(let id, "hello", _):
                                try Self.writeEnvelope(.resOk(id: id, result: Self.helloResultPayload()), to: client.stream)
                            case .req(let id, "config.set", let params):
                                var nextAutoPaste = true
                                if case .array(let entries)? = params["entries"] {
                                    for entry in entries {
                                        if let k = entry.objectValue?["key"]?.stringValue {
                                            clientConfigWrites.append(k)
                                            if k == "speak.auto_paste", let b = entry.objectValue?["value"]?.boolValue {
                                                nextAutoPaste = b
                                            }
                                        }
                                    }
                                }
                                let newRev = mockState.commit(autoPaste: nextAutoPaste)
                                try Self.writeEnvelope(.resOk(id: id, result: [
                                    "ok": .bool(true),
                                    "config_rev": .int(Int64(newRev)),
                                ]), to: client.stream)
                                // Broadcast authoritative config.changed to the product session.
                                try productLock.withLock {
                                    try Self.writeEnvelope(.notify(
                                        method: "config.changed",
                                        seq: newRev,
                                        tsMs: 2_000,
                                        params: [
                                            "config_rev": .int(Int64(newRev)),
                                            "changed_keys": .array([.string("speak.auto_paste")]),
                                        ]
                                    ), to: product.stream)
                                }
                            case .req(let id, _, _):
                                try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: client.stream)
                            case .ping(let ts):
                                try Self.writeEnvelope(.pong(tsMs: ts), to: client.stream)
                            default:
                                break
                            }
                        }
                    } catch {
                        if stopping.get() == 0 {
                            serverErr.set("client: \(error)")
                        }
                    }
                }

                while true {
                    let env = try Self.readEnvelope(from: product.stream)
                    switch env {
                    case .req(let id, "config.get", _):
                        let snap = mockState.snapshot()
                        productLock.lock()
                        defer { productLock.unlock() }
                        try Self.writeEnvelope(.resOk(id: id, result: [
                            "config_rev": .int(Int64(snap.rev)),
                            "config": .object([
                                "speak.auto_paste": .bool(snap.autoPaste),
                                "display.biome": .string("minimal"),
                                "display.color_scheme": .string("slate-dark"),
                            ]),
                        ]), to: product.stream)
                    case .req(let id, _, _):
                        productLock.lock()
                        defer { productLock.unlock() }
                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: product.stream)
                    case .ping(let ts):
                        productLock.lock()
                        defer { productLock.unlock() }
                        try Self.writeEnvelope(.pong(tsMs: ts), to: product.stream)
                    default:
                        break
                    }
                }
            } catch {
                if stopping.get() == 0 {
                    serverErr.set("product: \(error)")
                }
            }
        }

        let link = try OwodProductLink.assemble(
            options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
            socketPath: sockPath,
            vaultRoot: tmp.appendingPathComponent("vault"),
            lkgConfigURL: tmp.appendingPathComponent("lkg.json"),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmp.path]
        )
        defer { link.close() }

        await fulfillment(of: [handshakeDone], timeout: 5.0)

        let store = await MainActor.run {
            let liveBackend = SpeakStudioControlBackend.live(
                stack: link,
                permissions: nil,
                cameraExtension: StaticCameraExtensionPort(),
                fallbackTccAdapter: FakeTccOsAdapter(microphone: .granted, speech: .granted, camera: .granted)
            )
            return SpeakStudioStore(backend: liveBackend, catalogProvider: { .shared }, copiedFeedbackDurationNs: nil)
        }
        let observedRevOnCallback = LockedUInt64()

        link.dispatcher.onConfigApplied = { [weak link, weak store] latestConfig in
            guard let link else { return }
            let revAtCallback = link.currentAppliedConfigRev
            observedRevOnCallback.set(revAtCallback)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    store?.apply(
                        config: latestConfig,
                        isNativeMinimalOnlyEnforced: link.skinRegistry.isNativeMinimalOnlyEnforced,
                        isSyncedToOwod: !link.isStandalone,
                        appliedConfigRev: revAtCallback
                    )
                    if !latestConfig.autoPaste {
                        reloadApplied.fulfill()
                    }
                }
            }
        }

        SpeakDetachedDispatch.async(on: DispatchQueue.global()) {
            defer { serveDone.fulfill() }
            try? link.serve()
        }

        let initialSynced = await MainActor.run { store.isSyncedToOwod }
        let initialAutoPaste = await MainActor.run { store.renderState.settingsTab.autoPaste }
        XCTAssertTrue(initialSynced)
        XCTAssertTrue(initialAutoPaste)
        let ok = await store.updateSetting(key: "speak.auto_paste", value: .bool(false))
        XCTAssertTrue(ok)
        await fulfillment(of: [reloadApplied], timeout: 5.0)

        XCTAssertNil(serverErr.get(), serverErr.get() ?? "")
        XCTAssertEqual(clientConfigWrites.items, ["speak.auto_paste"])
        XCTAssertEqual(observedRevOnCallback.get(), 2, "appliedConfigRev must advance strictly before onConfigApplied fires")
        let finalAutoPaste = await MainActor.run { store.renderState.settingsTab.autoPaste }
        let finalRev = await MainActor.run { store.appliedConfigRev }
        let finalPending = await MainActor.run { store.hasPendingConfigApply }
        XCTAssertFalse(finalAutoPaste)
        XCTAssertEqual(finalRev, 2)
        XCTAssertFalse(finalPending)
        stopping.set(1)
        link.dispatcher.onConfigApplied = nil
        link.signalStop()
        await fulfillment(of: [serveDone], timeout: 5.0)
        link.close()
        server.close()
        await fulfillment(of: [productDone, clientDone], timeout: 5.0)
    }

    func testEffectiveSocketTimeoutAndServeErrorClassification() {
        // Saturating socket timeout stays strictly above server-side call deadlines (including nil default = 30s).
        XCTAssertEqual(OwodProductLink.effectiveSocketTimeoutMs(forRPCTimeoutMs: nil), 32_000)
        XCTAssertEqual(OwodProductLink.effectiveSocketTimeoutMs(forRPCTimeoutMs: 3_000), 10_000)
        XCTAssertEqual(OwodProductLink.effectiveSocketTimeoutMs(forRPCTimeoutMs: 30_000), 32_000)
        XCTAssertEqual(OwodProductLink.effectiveSocketTimeoutMs(forRPCTimeoutMs: UInt64.max), UInt64.max)

        // Clean 0-byte frame-boundary timeout continues healthy sessions; poisoned/closed/mid-frame/EOF fail closed.
        XCTAssertEqual(
            OwodProductLink.classifyServeWaitError(
                OwoCtlError.timeout("0-byte header timeout"),
                isPoisoned: false,
                isClosed: false,
                stopRequested: false
            ),
            .continueLoop
        )
        XCTAssertEqual(
            OwodProductLink.classifyServeWaitError(
                OwoCtlError.timeout("0-byte header timeout"),
                isPoisoned: true,
                isClosed: false,
                stopRequested: false
            ),
            .disconnect
        )
        XCTAssertEqual(
            OwodProductLink.classifyServeWaitError(
                OwoCtlError.timeout("0-byte header timeout"),
                isPoisoned: false,
                isClosed: true,
                stopRequested: false
            ),
            .disconnect
        )
        XCTAssertEqual(
            OwodProductLink.classifyServeWaitError(
                OwoCtlError.invalidFrame("mid-frame timeout while reading payload"),
                isPoisoned: true,
                isClosed: false,
                stopRequested: false
            ),
            .rethrow
        )
        XCTAssertEqual(
            OwodProductLink.classifyServeWaitError(
                OwoCtlError.invalidFrame("unexpected EOF while reading socket"),
                isPoisoned: true,
                isClosed: false,
                stopRequested: false
            ),
            .disconnect
        )
        XCTAssertEqual(
            OwodProductLink.classifyServeWaitError(
                OwoCtlError.ioError(context: "read", code: ECONNRESET, message: "Connection reset"),
                isPoisoned: true,
                isClosed: false,
                stopRequested: false
            ),
            .disconnect
        )
    }

    func testProductSessionSocketTimeoutExceedsHardwareRPCTimeout() throws {
        let tmp = try makeTempDir("owo-sock-timeo")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let sockPath = tmp.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let serverErr = LockedStringBox()
        let serverDone = expectation(description: "mock owod handshake completed")
        DispatchQueue.global().async {
            defer { serverDone.fulfill() }
            do {
                let conn = try server.acceptVerified(timeoutMs: 5_000)
                defer { conn.close() }
                try Self.completeSpeakHandshake(on: conn)
                Thread.sleep(forTimeInterval: 0.2)
            } catch {
                serverErr.set("\(error)")
            }
        }

        let link = try OwodProductLink.assemble(
            options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
            socketPath: sockPath,
            vaultRoot: tmp.appendingPathComponent("vault"),
            lkgConfigURL: tmp.appendingPathComponent("lkg.json"),
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmp.path]
        )
        defer { link.close() }

        let host = try XCTUnwrap(link.inboundSession)
        var rcvTV = timeval()
        var rcvLen = socklen_t(MemoryLayout<timeval>.size)
        XCTAssertEqual(Darwin.getsockopt(host.socketFileDescriptor, SOL_SOCKET, SO_RCVTIMEO, &rcvTV, &rcvLen), 0)
        let rcvMs = UInt64(rcvTV.tv_sec) * 1_000 + UInt64(rcvTV.tv_usec) / 1_000
        XCTAssertGreaterThan(
            rcvMs,
            OwoCtlHardwareOverlayBroker.hardwareRPCTimeoutMs,
            "product session SO_RCVTIMEO (\(rcvMs)ms) must strictly exceed hardwareRPCTimeoutMs (\(OwoCtlHardwareOverlayBroker.hardwareRPCTimeoutMs)ms)"
        )
        XCTAssertGreaterThanOrEqual(rcvMs, OwodProductLink.outboundSocketTimeoutMs)

        link.close()
        server.close()
        wait(for: [serverDone], timeout: 5.0)
        XCTAssertNil(serverErr.get(), serverErr.get() ?? "")
    }

    func testLiveListeningAudioFramesAndTicksWithOnlineHwDoNotFreezeRmsOrDelayDictationStop() throws {
        let tmp = try makeTempDir("owo-live-hw")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let fdsBefore = Self.countOpenFDs()
        let sockPath = tmp.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let shmDir = tmp.appendingPathComponent("server-shm", isDirectory: true)
        let (serverShmSlot, serverShmFD) = try RmsShmSlot.createUnlinked(in: shmDir)
        defer { serverShmFD.close() }

        let stopping = LockedUInt64()
        defer { stopping.set(1) }
        let productHelloCount = LockedUInt64()
        let hwDrawCount = LockedUInt64()
        let hwLeaseCount = LockedUInt64()
        let authReportCount = LockedUInt64()
        let seenClientInstanceIDs = LockedStringList()
        let serverErr = LockedStringBox()
        let shmAttached = expectation(description: "rms shm attached")
        let acceptDone = expectation(description: "mock owod accept loop exited")
        let connGroup = DispatchGroup()

        let productRouter = MockProductForwardRouter()
        let shmFDVal = serverShmFD.fd

        DispatchQueue.global(qos: .userInitiated).async {
            defer { acceptDone.fulfill() }
            while stopping.get() == 0 {
                let conn: StreamBox
                do {
                    guard let accepted = try Self.acceptNextMockConnection(from: server) else {
                        continue
                    }
                    conn = StreamBox(accepted)
                } catch {
                    break
                }
                connGroup.enter()
                DispatchQueue.global(qos: .userInitiated).async {
                    defer {
                        conn.stream.close()
                        connGroup.leave()
                    }
                    do {
                        guard case .req(let helloID, "hello", let helloParams) = try Self.readEnvelope(from: conn.stream) else {
                            return
                        }
                        let role = helloParams["role"]?.stringValue ?? "client"
                        if role == "client", let inst = helloParams["client"]?.objectValue?["instance_id"]?.stringValue {
                            seenClientInstanceIDs.append(inst)
                        }
                        try Self.writeEnvelope(.resOk(id: helloID, result: Self.helloResultPayload()), to: conn.stream)

                        if role == "product" {
                            let count = productHelloCount.increment()
                            for expected in ["config.get", "events.subscribe", "service.register"] {
                                guard case .req(let id, let method, _) = try Self.readEnvelope(from: conn.stream),
                                      method == expected
                                else {
                                    throw OwoCtlError.invalidFrame("expected \(expected)")
                                }
                                let reply: [String: JSONValue]
                                switch expected {
                                case "config.get":
                                    reply = ["entries": .array([]), "config_rev": .int(1)]
                                case "events.subscribe":
                                    reply = ["subscribed": .array([.string("config.changed")])]
                                default:
                                    reply = ["registered": .bool(true), "service_id": .string("speak"), "registry_rev": .int(1)]
                                }
                                if expected == "service.register" {
                                    productRouter.setProduct(conn)
                                    try productRouter.writeToProduct { stream in
                                        try Self.writeEnvelope(.resOk(id: id, result: reply), to: stream)
                                    }
                                } else {
                                    try Self.writeEnvelope(.resOk(id: id, result: reply), to: conn.stream)
                                }
                            }
                            if count == 1 {
                                try productRouter.writeToProduct { stream in
                                    try Self.writeEnvelope(.notify(
                                        method: "stream.open",
                                        seq: 1,
                                        tsMs: 1_000,
                                        params: [
                                            "stream_id": .uint(201),
                                            "transport": .string("shm"),
                                            "fd_kind": .string("shm"),
                                        ]
                                    ), to: stream)
                                    try StreamFdHandoff.send(sockFD: stream.fd, streamID: 201, fd: shmFDVal)
                                }
                                shmAttached.fulfill()
                            }
                            while stopping.get() == 0 {
                                guard try conn.stream.pollReadable(timeoutMs: 50) else { continue }
                                let env = try Self.readEnvelope(from: conn.stream)
                                switch env {
                                case .resOk(let id, let result):
                                    productRouter.complete(id: id, outcome: .success(result))
                                case .resErr(let id, let errObj):
                                    productRouter.complete(id: id, outcome: .failure(errObj))
                                case .req(_, "service.call", let params):
                                    throw OwoCtlError.invalidFrame("outbound service.call must use role=client pool, not role=product: \(params)")
                                case .req(let id, _, _):
                                    try productRouter.writeToProduct { stream in
                                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: stream)
                                    }
                                case .ping(let ts):
                                    try productRouter.writeToProduct { stream in
                                        try Self.writeEnvelope(.pong(tsMs: ts), to: stream)
                                    }
                                default:
                                    break
                                }
                            }
                        } else {
                            while stopping.get() == 0 {
                                guard try conn.stream.pollReadable(timeoutMs: 50) else { continue }
                                let env = try Self.readEnvelope(from: conn.stream)
                                switch env {
                                case .req(let id, "service.call", let params):
                                    if params["service_id"]?.stringValue == "speak" {
                                        switch try productRouter.forward(params: params, write: Self.writeEnvelope) {
                                        case .success(let result):
                                            try Self.writeEnvelope(.resOk(id: id, result: result), to: conn.stream)
                                        case .failure(let errObj):
                                            try Self.writeEnvelope(.resErr(id: id, error: errObj), to: conn.stream)
                                        }
                                    } else {
                                        let reply = try Self.handleMockControlServiceCall(
                                            params: params,
                                            hwLeaseCount: hwLeaseCount,
                                            hwDrawCount: hwDrawCount,
                                            authReportCount: authReportCount
                                        )
                                        try Self.writeEnvelope(.resOk(id: id, result: reply), to: conn.stream)
                                    }
                                case .req(let id, _, _):
                                    try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: conn.stream)
                                case .ping(let ts):
                                    try Self.writeEnvelope(.pong(tsMs: ts), to: conn.stream)
                                default:
                                    break
                                }
                            }
                        }
                    } catch {
                        if stopping.get() == 0 {
                            serverErr.set("\(error)")
                        }
                    }
                }
            }
        }

        let disconnects = LockedUInt64()
        let authErr = LockedStringBox()
        let authGroup = DispatchGroup()
        let runDone = expectation(description: "link.run exited cleanly")
        weak var weakLink: OwodProductLink?
        do {
            let link = try OwodProductLink.assemble(
                options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
                socketPath: sockPath,
                vaultRoot: tmp.appendingPathComponent("vault"),
                lkgConfigURL: tmp.appendingPathComponent("lkg.json"),
                keyStore: InMemoryKeyStore(),
                environment: ["OWO_HOME": tmp.path]
            )
            weakLink = link
            defer { link.close() }
            link.onConnectionChanged = { connected in
                if !connected && stopping.get() == 0 {
                    disconnects.increment()
                }
            }

            DispatchQueue.global(qos: .userInitiated).async {
                defer { runDone.fulfill() }
                link.run(modeLabel: "test-live-hw")
            }

            wait(for: [shmAttached], timeout: 5.0)
            let attachDeadline = Date().addingTimeInterval(2.0)
            while link.controller.attachedRmsStreamCount < 1 && Date() < attachDeadline {
                Thread.sleep(forTimeInterval: 0.01)
            }
            XCTAssertEqual(link.controller.attachedRmsStreamCount, 1)

            let actions = SpeakUIActions(stack: link)
            let startReply = try actions.call("dictation_start", ["active_target": .string("test:hw")])
            XCTAssertEqual(startReply["state"]?.stringValue, "listening")
            XCTAssertGreaterThanOrEqual(hwLeaseCount.get(), 1)

            let fixtureAudio = try XCTUnwrap(link.controller.audioSource as? FixtureAudioCaptureSource)
            let speech = (0..<1_600).map { Float(sin(Double($0) * 0.14) * 0.45) }
            let feedStart = Date()
            let readBuf = UnsafeMutableBufferPointer<Float>.allocate(capacity: 32)
            defer { readBuf.deallocate() }
            readBuf.initialize(repeating: 0.0)

            for idx in 0..<20 {
                fixtureAudio.feed(frame: AudioFrame(samples: speech, sampleRateHz: 16_000))
                if idx % 3 == 0 {
                    try link.controller.tick()
                }
                if idx == 5 {
                    authGroup.enter()
                    DispatchQueue.global(qos: .utility).async {
                        defer { authGroup.leave() }
                        do {
                            try link.reportAuthPermissions([
                                "bundle_id": .string("dev.owo.speak"),
                                "permissions": .array([]),
                            ])
                        } catch {
                            authErr.set("\(error)")
                        }
                    }
                }
                Thread.sleep(forTimeInterval: 0.012)
            }
            let feedElapsed = Date().timeIntervalSince(feedStart)
            let (shmSeq, _) = try serverShmSlot.readBands(into: readBuf)
            XCTAssertEqual(authGroup.wait(timeout: .now() + 2.0), .success)

            let stopStart = Date()
            let stopReply = try actions.call("dictation_stop", ["override_text": .string("smooth live dictation")])
            let stopElapsed = Date().timeIntervalSince(stopStart)

            XCTAssertEqual(stopReply["text"]?.stringValue, "smooth live dictation.")
            XCTAssertNil(authErr.get(), authErr.get() ?? "")
            XCTAssertEqual(disconnects.get(), 0, "live listening with online hw must never spuriously disconnect owod")
            XCTAssertEqual(productHelloCount.get(), 1, "product session must stay connected without reconnect loop")
            XCTAssertGreaterThanOrEqual(hwDrawCount.get(), 1, "background hw.draw must run over role=client hw-draw slot")
            XCTAssertEqual(authReportCount.get(), 1, "auth.perm_report must run over role=client auth slot")
            let instances = seenClientInstanceIDs.items
            XCTAssertTrue(instances.contains { $0.hasPrefix("speak-hw-") && !$0.hasPrefix("speak-hw-draw-") })
            XCTAssertTrue(instances.contains { $0.hasPrefix("speak-hw-draw-") })
            XCTAssertTrue(instances.contains { $0.hasPrefix("speak-auth-") })
            XCTAssertTrue(instances.contains { $0.hasPrefix("speak-ui-") })
            XCTAssertEqual(link.controller.attachedRmsStreamCount, 1, "rms.f32x32.v1 SHM stream must stay attached")
            XCTAssertGreaterThanOrEqual(shmSeq, 40, "all 20 RMS frames must publish continuously to SHM")
            XCTAssertLessThan(feedElapsed, 1.5, "20 frames + ticks must not suffer 2s ioLock freeze (took \(feedElapsed)s)")
            XCTAssertLessThan(stopElapsed, 0.500, "dictation_stop must complete in < 500ms (took \(stopElapsed)s)")

            stopping.set(1)
            link.signalStop()
            wait(for: [runDone], timeout: 5.0)
        }

        let deinitDeadline = Date().addingTimeInterval(1.0)
        while weakLink != nil && Date() < deinitDeadline {
            Thread.sleep(forTimeInterval: 0.005)
        }
        XCTAssertNil(weakLink, "OwodProductLink must deallocate cleanly so lifecycle WakePipe FDs close")
        server.close()
        wait(for: [acceptDone], timeout: 5.0)
        XCTAssertEqual(connGroup.wait(timeout: .now() + 5.0), .success)
        serverShmFD.close()
        XCTAssertNil(serverErr.get(), serverErr.get() ?? "")
        XCTAssertEqual(Self.countOpenFDs(), fdsBefore, "live listening hw test must leak zero kernel FDs")
    }

    func testStudioControlBackendIsolatesStudioSlotAndConcurrentQueueFromUIAndConfigSlots() async throws {
        let tmp = try makeTempDir("owo-studio-slots")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let fdsBefore = Self.countOpenFDs()
        let sockPath = tmp.appendingPathComponent("owod.sock").path
        let server = try UnixSocketListener.bind(path: sockPath)
        defer { server.close() }

        let stopping = LockedUInt64()
        defer { stopping.set(1) }
        let serverErr = LockedStringBox()
        let seenInstances = LockedStringList()
        let studioListEntered = DispatchSemaphore(value: 0)
        let releaseStudioList = DispatchSemaphore(value: 0)
        let acceptDone = expectation(description: "studio slot mock accept exited")
        let runDone = expectation(description: "link.run exited")
        let connGroup = DispatchGroup()
        let router = MockProductForwardRouter()

        SpeakDetachedDispatch.async(on: DispatchQueue.global(qos: .userInitiated)) {
            defer { acceptDone.fulfill() }
            while stopping.get() == 0 {
                let conn: StreamBox
                do {
                    guard let accepted = try Self.acceptNextMockConnection(from: server) else {
                        continue
                    }
                    conn = StreamBox(accepted)
                } catch {
                    break
                }
                connGroup.enter()
                SpeakDetachedDispatch.async(on: DispatchQueue.global(qos: .userInitiated)) {
                    defer {
                        conn.stream.close()
                        connGroup.leave()
                    }
                    do {
                        guard case .req(let helloID, "hello", let helloParams) = try Self.readEnvelope(from: conn.stream) else {
                            return
                        }
                        let role = helloParams["role"]?.stringValue ?? "client"
                        if role == "client", let inst = helloParams["client"]?.objectValue?["instance_id"]?.stringValue {
                            seenInstances.append(inst)
                        }
                        try Self.writeEnvelope(.resOk(id: helloID, result: Self.helloResultPayload()), to: conn.stream)
                        if role == "product" {
                            for expected in ["config.get", "events.subscribe", "service.register"] {
                                guard case .req(let id, let method, _) = try Self.readEnvelope(from: conn.stream),
                                      method == expected
                                else { throw OwoCtlError.invalidFrame("expected \(expected)") }
                                let reply: [String: JSONValue] = switch expected {
                                case "config.get": ["entries": .array([]), "config_rev": .int(1)]
                                case "events.subscribe": ["subscribed": .array([.string("config.changed")])]
                                default: ["registered": .bool(true), "service_id": .string("speak"), "registry_rev": .int(1)]
                                }
                                if expected == "service.register" {
                                    router.setProduct(conn)
                                    try router.writeToProduct { stream in
                                        try Self.writeEnvelope(.resOk(id: id, result: reply), to: stream)
                                    }
                                } else {
                                    try Self.writeEnvelope(.resOk(id: id, result: reply), to: conn.stream)
                                }
                            }
                            while stopping.get() == 0 {
                                guard try conn.stream.pollReadable(timeoutMs: 50) else { continue }
                                let env = try Self.readEnvelope(from: conn.stream)
                                switch env {
                                case .resOk(let id, let result):
                                    router.complete(id: id, outcome: .success(result))
                                case .resErr(let id, let errObj):
                                    router.complete(id: id, outcome: .failure(errObj))
                                case .req(let id, _, _):
                                    try router.writeToProduct { stream in
                                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: stream)
                                    }
                                case .ping(let ts):
                                    try router.writeToProduct { stream in
                                        try Self.writeEnvelope(.pong(tsMs: ts), to: stream)
                                    }
                                default:
                                    break
                                }
                            }
                        } else {
                            while stopping.get() == 0 {
                                guard try conn.stream.pollReadable(timeoutMs: 50) else { continue }
                                let env = try Self.readEnvelope(from: conn.stream)
                                switch env {
                                case .req(let id, "service.call", let params):
                                    if params["action"]?.stringValue == "dictation_list" {
                                        studioListEntered.signal()
                                        _ = releaseStudioList.wait(timeout: .now() + 3.0)
                                        try Self.writeEnvelope(.resOk(id: id, result: ["records": .array([])]), to: conn.stream)
                                    } else if params["service_id"]?.stringValue == "speak" {
                                        switch try router.forward(params: params, write: Self.writeEnvelope) {
                                        case .success(let res):
                                            try Self.writeEnvelope(.resOk(id: id, result: res), to: conn.stream)
                                        case .failure(let errObj):
                                            try Self.writeEnvelope(.resErr(id: id, error: errObj), to: conn.stream)
                                        }
                                    } else {
                                        try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: conn.stream)
                                    }
                                case .req(let id, "config.set", _):
                                    try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true), "config_rev": .int(2)]), to: conn.stream)
                                case .req(let id, _, _):
                                    try Self.writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: conn.stream)
                                case .ping(let ts):
                                    try Self.writeEnvelope(.pong(tsMs: ts), to: conn.stream)
                                default:
                                    break
                                }
                            }
                        }
                    } catch {
                        if stopping.get() == 0 {
                            serverErr.set("\(error)")
                        }
                    }
                }
            }
        }

        weak var weakLink: OwodProductLink?
        do {
            let link = try OwodProductLink.assemble(
                options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
                socketPath: sockPath,
                vaultRoot: tmp.appendingPathComponent("vault"),
                lkgConfigURL: tmp.appendingPathComponent("lkg.json"),
                keyStore: InMemoryKeyStore(),
                environment: ["OWO_HOME": tmp.path]
            )
            weakLink = link
            defer { link.close() }

            SpeakDetachedDispatch.async(on: DispatchQueue.global(qos: .userInitiated)) {
                defer { runDone.fulfill() }
                link.run(modeLabel: "studio-slot-test")
            }

            let backend = await MainActor.run {
                SpeakStudioControlBackend.live(
                    stack: link,
                    permissions: nil,
                    cameraExtension: StaticCameraExtensionPort(),
                    fallbackTccAdapter: FakeTccOsAdapter(microphone: .granted, speech: .granted, camera: .granted)
                )
            }
            let vaultRefreshTask = Task { @MainActor in
                await backend.fetchVaultLists()
            }
            XCTAssertEqual(studioListEntered.wait(timeout: .now() + 3.0), .success, "slow studio dictation_list must enter mock")

            // While studio dictation_list is blocked on "studio", BOTH hotkey/pill "ui" AND Studio "config" writes must finish immediately.
            let uiT0 = Date()
            let statusReply = try SpeakUIActions(stack: link).call("status")
            let uiElapsed = Date().timeIntervalSince(uiT0)
            XCTAssertEqual(statusReply["state"]?.stringValue, "idle")
            XCTAssertLessThan(uiElapsed, 0.300, "ui slot must not block behind slow studio RPC (took \(uiElapsed)s)")

            let cfgT0 = Date()
            let cfgResult = try await backend.updateSetting(key: "speak.auto_paste", value: .bool(false), expectedRev: 1)
            let cfgElapsed = Date().timeIntervalSince(cfgT0)
            XCTAssertEqual(cfgResult.savedConfigRev, 2)
            XCTAssertLessThan(cfgElapsed, 0.300, "config slot must not head-of-line block behind slow studio vault refresh (took \(cfgElapsed)s)")

            releaseStudioList.signal()
            _ = await vaultRefreshTask.value

            let instances = seenInstances.items
            XCTAssertTrue(instances.contains { $0.hasPrefix("speak-studio-") }, "missing speak-studio-* slot in \(instances)")
            XCTAssertTrue(instances.contains { $0.hasPrefix("speak-ui-") }, "missing speak-ui-* slot in \(instances)")
            XCTAssertTrue(instances.contains { $0.hasPrefix("speak-config-") }, "missing speak-config-* slot in \(instances)")

            stopping.set(1)
            link.signalStop()
            await fulfillment(of: [runDone], timeout: 5.0)
        }

        let deinitDeadline = Date().addingTimeInterval(1.0)
        while weakLink != nil && Date() < deinitDeadline {
            try await Task.sleep(nanoseconds: 5_000_000)
        }
        XCTAssertNil(weakLink, "OwodProductLink must deallocate cleanly so lifecycle WakePipe FDs close")
        server.close()
        await fulfillment(of: [acceptDone], timeout: 5.0)
        XCTAssertEqual(connGroup.wait(timeout: .now() + 5.0), .success)
        XCTAssertNil(serverErr.get(), serverErr.get() ?? "")
        XCTAssertEqual(Self.countOpenFDs(), fdsBefore, "studio slot isolation test must leak zero kernel FDs")
    }

    private static func acceptNextMockConnection(
        from server: UnixSocketListener,
        acceptPollMs: UInt64 = 50,
        streamTimeoutMs: UInt64 = 10_000
    ) throws -> UnixSocketStream? {
        let stream: UnixSocketStream
        do {
            stream = try server.acceptVerified(timeoutMs: acceptPollMs)
        } catch OwoCtlError.timeout {
            return nil
        }
        try stream.setTimeout(ms: streamTimeoutMs)
        return stream
    }

    private static func handleMockControlServiceCall(
        params: [String: JSONValue],
        hwLeaseCount: LockedUInt64,
        hwDrawCount: LockedUInt64,
        authReportCount: LockedUInt64
    ) throws -> [String: JSONValue] {
        let svc = params["service_id"]?.stringValue
        let action = params["action"]?.stringValue
        if svc == "hw" || (svc == "auth" && action == "perm_report") {
            let stack = params["call_stack"]?.arrayValue?.compactMap(\.stringValue) ?? []
            guard stack.contains(SpeakConstants.serviceID) else {
                throw OwoCtlError.invalidParams("role=client service.call \(svc ?? "").\(action ?? "") missing 'speak' in call_stack: \(stack)")
            }
        }
        if svc == "hw", action == "lease_acquire" {
            hwLeaseCount.increment()
            return [
                "lease_id": .string("lease-online-hw-1"),
                "tier": .int(3),
                "tier_name": .string("overlay"),
                "audio_policy": .string("mute"),
                "audio_muted": .bool(true),
                "ttl_ms": .int(30_000),
            ]
        }
        if svc == "hw", action == "draw" {
            Thread.sleep(forTimeInterval: 0.015)
            hwDrawCount.increment()
            return ["visible": .bool(true)]
        }
        if svc == "hw", action == "lease_release" {
            return ["released": .bool(true)]
        }
        if svc == "auth", action == "perm_report" {
            authReportCount.increment()
            return ["reported_count": .int(0)]
        }
        return ["ok": .bool(true)]
    }

    private static func readEnvelope(from stream: UnixSocketStream) throws -> WireEnvelope {
        let hdr = try stream.readExact(count: FRAME_HEADER_LEN)
        let word = (UInt32(hdr[0]) << 24) | (UInt32(hdr[1]) << 16) | (UInt32(hdr[2]) << 8) | UInt32(hdr[3])
        guard case .json(let len) = try WireCodec.parseWireHeader(word) else {
            throw OwoCtlError.invalidFrame("expected JSON control frame")
        }
        let body = try stream.readExact(count: len)
        return try WireCodec.decodePayload(body)
    }

    private static func writeEnvelope(_ env: WireEnvelope, to stream: UnixSocketStream) throws {
        try stream.writeAll(try WireCodec.encodeEnvelope(env))
    }
}

private final class LockedUInt64: @unchecked Sendable {
    private let lock = NSLock()
    private var value: UInt64 = 0
    func set(_ next: UInt64) { lock.withLock { value = next } }
    func get() -> UInt64 { lock.withLock { value } }
    @discardableResult
    func increment() -> UInt64 {
        lock.withLock {
            value &+= 1
            return value
        }
    }
}

private final class LockedStringList: @unchecked Sendable {
    private let lock = NSLock()
    private var _items: [String] = []
    var items: [String] { lock.withLock { _items } }
    func append(_ item: String) { lock.withLock { _items.append(item) } }
}

private final class LockedStringBox: @unchecked Sendable {
    private let lock = NSLock()
    private var value: String?
    func set(_ next: String) { lock.withLock { value = next } }
    func get() -> String? { lock.withLock { value } }
}

private final class StreamBox: @unchecked Sendable {
    let stream: UnixSocketStream
    init(_ stream: UnixSocketStream) { self.stream = stream }
}

private final class MockProductForwardRouter: @unchecked Sendable {
    private let stateLock = NSLock()
    private let writeLock = NSLock()
    private var activeProduct: StreamBox?
    private var nextForwardID: UInt64 = 100
    private var pending: [UInt64: (DispatchSemaphore, Result<[String: JSONValue], ErrorObject>?)] = [:]

    func setProduct(_ product: StreamBox) {
        stateLock.withLock { activeProduct = product }
    }

    func writeToProduct(_ body: (UnixSocketStream) throws -> Void) throws {
        guard let product = stateLock.withLock({ activeProduct }) else { return }
        try writeLock.withLock { try body(product.stream) }
    }

    func forward(
        params: [String: JSONValue],
        write: (WireEnvelope, UnixSocketStream) throws -> Void
    ) throws -> Result<[String: JSONValue], ErrorObject> {
        guard let product = stateLock.withLock({ activeProduct }) else {
            return .failure(ErrorObject(code: .unavailable, message: "speak offline"))
        }
        let sem = DispatchSemaphore(value: 0)
        let fwdID: UInt64 = stateLock.withLock {
            let id = nextForwardID
            nextForwardID += 2
            pending[id] = (sem, nil)
            return id
        }
        try writeLock.withLock {
            try write(.req(id: fwdID, method: "service.call", params: params), product.stream)
        }
        guard sem.wait(timeout: .now() + 5.0) == .success else {
            return .failure(ErrorObject(code: .timeout, message: "forwarded call timed out"))
        }
        let outcome = stateLock.withLock { pending.removeValue(forKey: fwdID)?.1 }
        return outcome ?? .failure(ErrorObject(code: .internalError, message: "missing reply"))
    }

    func complete(id: UInt64, outcome: Result<[String: JSONValue], ErrorObject>) {
        let sem: DispatchSemaphore? = stateLock.withLock {
            guard let entry = pending[id] else { return nil }
            pending[id] = (entry.0, outcome)
            return entry.0
        }
        sem?.signal()
    }
}
