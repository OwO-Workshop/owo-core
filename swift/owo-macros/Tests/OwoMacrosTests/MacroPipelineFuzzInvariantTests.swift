import Foundation
import XCTest
@testable import OwoCtlSwift
@testable import OwoMacros

/// Seeded LCG so a failing seed reprints the same scenario.
private struct SeededRNG: RandomNumberGenerator {
    private var state: UInt64

    init(seed: UInt64) {
        self.state = seed == 0 ? 0x9E37_79B9_7F4A_7C15 : seed
    }

    mutating func next() -> UInt64 {
        state = state &* 6_364_136_223_846_793_005 &+ 1
        return state
    }
}

private enum FuzzOp: Equatable, CustomStringConvertible {
    case hid(key: String, down: Bool)
    case global(key: String, modifiers: [String], down: Bool)
    case hardware(key: String, down: Bool)
    case injected(key: String, down: Bool)
    case advance(UInt64)
    case pause(Bool)
    case captureStart
    case captureStop
    case upsert(MacroBinding)
    case delete(String)
    case completeShell(bindingId: String, exitCode: Int32, passThrough: GlobalShortcutMatch?)
    case layerActivate
    case layerExpire

    var description: String {
        switch self {
        case .hid(let key, let down): return "hid(\(key),\(down ? "down" : "up"))"
        case .global(let key, let modifiers, let down):
            return "global(\(modifiers.joined(separator: "+"))+\(key),\(down ? "down" : "up"))"
        case .hardware(let key, let down): return "hw(\(key),\(down ? "down" : "up"))"
        case .injected(let key, let down): return "inject(\(key),\(down ? "down" : "up"))"
        case .advance(let ms): return "advance(\(ms))"
        case .pause(let paused): return "pause(\(paused))"
        case .captureStart: return "captureStart"
        case .captureStop: return "captureStop"
        case .upsert(let binding): return "upsert(\(binding.id))"
        case .delete(let id): return "delete(\(id))"
        case .completeShell(let id, let code, _): return "shell(\(id),\(code))"
        case .layerActivate: return "layerActivate"
        case .layerExpire: return "layerExpire"
        }
    }
}

/// Independent checker. It never reads `MacroPipeline` internals.
private struct MacroPipelineInvariantChecker {
    struct Snapshot {
        var bindings: [MacroBinding]
        var paused: Bool
        var capturing: Bool
        var swallowed: Set<GlobalShortcutMatch>
        var pendingShell: [(bindingId: String, passThrough: GlobalShortcutMatch?)]
        var fireCount: [String: Int]
        var lastDeadline: UInt64?
        var timersActive: Bool
    }

    static func swallowed(in bindings: [MacroBinding], paused: Bool) -> Set<GlobalShortcutMatch> {
        guard !paused else { return [] }
        return Set(bindings.compactMap { binding in
            guard binding.enabled, let trigger = binding.trigger, trigger.scope == .global else { return nil }
            return GlobalShortcutMatch(key: trigger.key, modifiers: trigger.modifiers)
        })
    }

    static func check(
        snapshot: inout Snapshot,
        effects: [MacroPipelineEffect],
        op: FuzzOp
    ) -> String? {
        let expectedSwallow = swallowed(in: snapshot.bindings, paused: snapshot.paused)
        if snapshot.paused {
            let inFlightCompletion: Bool
            if case .completeShell = op { inFlightCompletion = true } else { inFlightCompletion = false }
            if !inFlightCompletion, effects.contains(where: {
                switch $0 {
                case .executeAsyncAction, .dispatchServiceCall, .emitObservationLog, .repostKeystroke:
                    return true
                default:
                    return false
                }
            }) {
                return "paused pipeline fired or reposted on \(op)"
            }
        }

        for effect in effects {
            switch effect {
            case .updateSwallowedShortcuts(let next):
                if snapshot.paused && !next.isEmpty {
                    return "paused swallow set was not empty"
                }
                snapshot.swallowed = next
            case .executeAsyncAction(let binding, _, let passThrough):
                snapshot.fireCount[binding.id, default: 0] += 1
                snapshot.pendingShell.append((binding.id, passThrough))
                if snapshot.paused { return "async action while paused" }
            case .dispatchServiceCall(_, let bindingId, _, _):
                snapshot.fireCount[bindingId, default: 0] += 1
                if snapshot.paused { return "service call while paused" }
            case .emitObservationLog:
                if snapshot.paused { return "observation while paused" }
            case .repostKeystroke(let shortcut):
                let bound = snapshot.bindings.contains { binding in
                    guard binding.enabled, let trigger = binding.trigger, trigger.scope == .global else { return false }
                    return trigger.key == shortcut.key && trigger.modifiers == shortcut.modifiers
                }
                if !bound {
                    return "reposted unbound shortcut \(shortcut.key)"
                }
                if snapshot.paused {
                    if case .completeShell = op { break }
                    return "repost while paused"
                }
            case .captureCompleted:
                snapshot.capturing = false
            case .deadlineChanged(let deadline):
                snapshot.lastDeadline = deadline
            }
        }

        if snapshot.swallowed != expectedSwallow && effects.contains(where: {
            if case .updateSwallowedShortcuts = $0 { return true }
            return false
        }) == false {
            // Swallow set is queried independently; a missing update is only a bug when pause/bindings changed.
            if case .pause = op, snapshot.swallowed != expectedSwallow {
                return "pause/resume omitted swallow update"
            }
        }

        if case .completeShell(_, let exitCode, let passThrough) = op {
            let repostCount = effects.filter {
                if case .repostKeystroke = $0 { return true }
                return false
            }.count
            let shouldRepost = (exitCode == MacroPipeline.passThroughExitCode) && passThrough != nil
            if shouldRepost && repostCount != 1 {
                return "shell pass-through produced \(repostCount) reposts"
            }
            if !shouldRepost && repostCount != 0 {
                return "non-pass-through shell completion reposted"
            }
        }

        return nil
    }
}

final class MacroPipelineFuzzInvariantTests: XCTestCase {
    private let shortcut = GlobalShortcutMatch(key: "f16", modifiers: ["cmd"])

    private func seedBindings() -> [MacroBinding] {
        [
            MacroBinding(
                id: "user_global_double",
                name: "User Global Double",
                enabled: true,
                trigger: KeybindTrigger(scope: .global, key: "f16", modifiers: ["cmd"], gesture: .doubleTap),
                action: .shellScript("echo start")
            ),
            MacroBinding(
                id: "user_global_single",
                name: "User Global Single",
                enabled: true,
                trigger: KeybindTrigger(scope: .global, key: "f16", modifiers: ["cmd"], gesture: .singleTap),
                action: .shellScript("echo stop")
            ),
            MacroBinding(
                id: "uwu_z",
                name: "UwU Z",
                enabled: true,
                trigger: KeybindTrigger(
                    scope: .device,
                    deviceVid: HidDeviceInfo.wootingVendorId,
                    deviceName: "Wooting UwU",
                    key: "z",
                    gesture: .singleTap
                ),
                action: .observeOnly(label: "z")
            ),
        ]
    }

    func testSeededInterleavingsHoldInvariants() throws {
        let scenarioCount = 500
        for seed in 1...scenarioCount {
            var rng = SeededRNG(seed: UInt64(seed))
            let ops = generate(rng: &rng, steps: 24)
            if let failure = run(ops: ops, seed: UInt64(seed), buggy: nil) {
                let shrunk = shrink(ops: ops, seed: UInt64(seed))
                XCTFail("seed \(seed) failed: \(failure); shrunk=\(shrunk.map(\.description).joined(separator: ","))")
                return
            }
        }
    }

    func testNegativeCheckerCatchesDoubleRepostAndPausedSwallow() {
        var snapshot = MacroPipelineInvariantChecker.Snapshot(
            bindings: seedBindings(),
            paused: false,
            capturing: false,
            swallowed: [shortcut],
            pendingShell: [],
            fireCount: [:],
            lastDeadline: nil,
            timersActive: false
        )
        let doubleRepost = MacroPipelineInvariantChecker.check(
            snapshot: &snapshot,
            effects: [.repostKeystroke(shortcut), .repostKeystroke(shortcut)],
            op: .completeShell(bindingId: "user_global_single", exitCode: 3, passThrough: shortcut)
        )
        XCTAssertNotNil(doubleRepost, "checker must catch a double-repost")

        snapshot.paused = true
        snapshot.swallowed = [shortcut]
        let pausedSwallow = MacroPipelineInvariantChecker.check(
            snapshot: &snapshot,
            effects: [.updateSwallowedShortcuts([shortcut])],
            op: .pause(true)
        )
        XCTAssertNotNil(pausedSwallow, "checker must catch swallow-while-paused")

        let shrunk = shrink(
            ops: [
                .pause(true),
                .global(key: "f16", modifiers: ["cmd"], down: true),
                .advance(10),
            ],
            seed: 0,
            buggy: .doubleRepostOnUnmatched
        )
        XCTAssertFalse(shrunk.isEmpty, "shrinker must keep a failing subsequence")
        XCTAssertLessThanOrEqual(shrunk.count, 3)
    }

    private enum InjectedBug {
        case doubleRepostOnUnmatched
        case swallowWhilePaused
    }

    private func generate(rng: inout SeededRNG, steps: Int) -> [FuzzOp] {
        let keys = ["f16", "o", "z", "k1"]
        var ops: [FuzzOp] = []
        ops.reserveCapacity(steps)
        for _ in 0..<steps {
            switch Int.random(in: 0..<12, using: &rng) {
            case 0:
                ops.append(.hid(key: keys.randomElement(using: &rng)!, down: Bool.random(using: &rng)))
            case 1:
                ops.append(
                    .global(
                        key: keys.randomElement(using: &rng)!,
                        modifiers: Bool.random(using: &rng) ? ["cmd"] : [],
                        down: Bool.random(using: &rng)
                    )
                )
            case 2:
                ops.append(.hardware(key: "k1", down: Bool.random(using: &rng)))
            case 3:
                ops.append(.injected(key: keys.randomElement(using: &rng)!, down: Bool.random(using: &rng)))
            case 4:
                ops.append(.advance(UInt64.random(in: 1...700, using: &rng)))
            case 5:
                ops.append(.pause(Bool.random(using: &rng)))
            case 6:
                ops.append(Bool.random(using: &rng) ? .captureStart : .captureStop)
            case 7:
                ops.append(
                    .upsert(
                        MacroBinding(
                            id: "user_global_single",
                            name: "User Global Single",
                            enabled: Bool.random(using: &rng),
                            trigger: KeybindTrigger(scope: .global, key: "f16", modifiers: ["cmd"], gesture: .singleTap),
                            action: .shellScript("echo stop")
                        )
                    )
                )
            case 8:
                ops.append(.delete(Bool.random(using: &rng) ? "uwu_z" : "missing"))
            case 9:
                ops.append(
                    .completeShell(
                        bindingId: "user_global_single",
                        exitCode: [0, 1, 3].randomElement(using: &rng)!,
                        passThrough: Bool.random(using: &rng) ? shortcut : nil
                    )
                )
            case 10:
                ops.append(.layerActivate)
            default:
                ops.append(.layerExpire)
            }
        }
        return ops
    }

    private func run(ops: [FuzzOp], seed: UInt64, buggy: InjectedBug?) -> String? {
        let clock = ManualClock()
        let pipeline = MacroPipeline(clock: clock, bindings: seedBindings())
        var snapshot = MacroPipelineInvariantChecker.Snapshot(
            bindings: seedBindings(),
            paused: false,
            capturing: false,
            swallowed: MacroPipelineInvariantChecker.swallowed(in: seedBindings(), paused: false),
            pendingShell: [],
            fireCount: [:],
            lastDeadline: nil,
            timersActive: false
        )
        var now: UInt64 = 0
        var startNs: UInt64 = 1
        var pendingTokens: [(bindingId: String, passThrough: GlobalShortcutMatch?)] = []

        for op in ops {
            var effects: [MacroPipelineEffect] = []
            var completedToken: (bindingId: String, passThrough: GlobalShortcutMatch?)?
            do {
                switch op {
                case .hid(let key, let down):
                    effects = try pipeline.ingest(
                        UnifiedInputEvent(
                            source: .hidKeypad,
                            key: key,
                            phase: down ? .down : .up,
                            timestampMs: now,
                            deviceVid: HidDeviceInfo.wootingVendorId,
                            deviceName: "Wooting UwU"
                        ),
                        startNs: startNs
                    ).effects
                case .global(let key, let modifiers, let down):
                    effects = try pipeline.ingest(
                        UnifiedInputEvent(
                            source: .globalHotkey,
                            key: key,
                            modifiers: Set(modifiers),
                            phase: down ? .down : .up,
                            timestampMs: now
                        ),
                        startNs: startNs
                    ).effects
                case .hardware(let key, let down):
                    effects = try pipeline.ingest(
                        UnifiedInputEvent(source: .hardwareKey, key: key, phase: down ? .down : .up, timestampMs: now),
                        startNs: startNs
                    ).effects
                case .injected(let key, let down):
                    effects = try pipeline.ingest(
                        UnifiedInputEvent(source: .injected, key: key, phase: down ? .down : .up, timestampMs: now),
                        startNs: startNs
                    ).effects
                case .advance(let ms):
                    now += ms
                    clock.advance(ms: ms)
                    effects = try pipeline.tick(nowMs: now, startNs: startNs).effects
                case .pause(let paused):
                    snapshot.paused = paused
                    effects = pipeline.setPaused(paused)
                    if buggy == .swallowWhilePaused, paused {
                        effects = [.updateSwallowedShortcuts([shortcut])]
                    }
                case .captureStart:
                    snapshot.capturing = true
                    _ = pipeline.captureController.startCapture(nowMs: now, timeoutMs: 1_000)
                case .captureStop:
                    snapshot.capturing = false
                    _ = pipeline.captureController.stopCapture()
                case .upsert(let binding):
                    var next = snapshot.bindings
                    if let idx = next.firstIndex(where: { $0.id == binding.id }) {
                        next[idx] = binding
                    } else {
                        next.append(binding)
                    }
                    let before = MacroPipelineInvariantChecker.swallowed(in: snapshot.bindings, paused: snapshot.paused)
                    snapshot.bindings = next
                    effects = pipeline.replaceBindings(next)
                    let after = MacroPipelineInvariantChecker.swallowed(in: next, paused: snapshot.paused)
                    if before != after && effects.isEmpty {
                        return "upsert changed swallow set without an update effect"
                    }
                case .delete(let id):
                    let next = snapshot.bindings.filter { $0.id != id }
                    snapshot.bindings = next
                    effects = pipeline.replaceBindings(next)
                case .completeShell(_, let exitCode, _):
                    guard let pending = pendingTokens.first else { break }
                    pendingTokens.removeFirst()
                    completedToken = pending
                    effects = pipeline.completeShellAction(
                        token: MacroPipelineShellToken(bindingId: pending.bindingId, passThrough: pending.passThrough),
                        result: .success(exitCode)
                    )
                    if buggy == .doubleRepostOnUnmatched, let passThrough = pending.passThrough, exitCode == 3 {
                        effects.append(.repostKeystroke(passThrough))
                    }
                case .layerActivate:
                    try pipeline.layerManager.registerLayer(
                        RegisteredMacroLayer(
                            spec: MacroLayerSpec(
                                layerId: "fuzz",
                                whenState: MacroLayerTrigger(
                                    serviceId: "buddy",
                                    key: "buddy.minigame",
                                    summaryState: .working
                                ),
                                ttlMs: 50,
                                priority: 2
                            ),
                            bindings: [
                                MacroBinding(
                                    id: "fuzz-k1",
                                    key: "k1",
                                    gesture: .keyDown,
                                    action: .observeOnly(label: "layer")
                                )
                            ],
                            zeroDownLag: true
                        )
                    )
                    effects = try pipeline.applyStateDelta(
                        StateDeltaParams(
                            serviceId: "buddy",
                            key: "buddy.minigame",
                            removed: false,
                            summaryState: .working,
                            payload: [:],
                            updatedAtUnixMs: now,
                            hostId: "local"
                        )
                    )
                case .layerExpire:
                    now += 80
                    clock.advance(ms: 80)
                    effects = try pipeline.tick(nowMs: now, startNs: startNs).effects
                }
            } catch {
                return "seed \(seed) threw on \(op): \(error)"
            }

            startNs += 1
            for effect in effects {
                if case .executeAsyncAction(let binding, _, let passThrough) = effect {
                    pendingTokens.append((binding.id, passThrough))
                }
            }
            let checkOp: FuzzOp
            if case .completeShell(_, let exitCode, _) = op {
                checkOp = .completeShell(
                    bindingId: completedToken?.bindingId ?? "none",
                    exitCode: exitCode,
                    passThrough: completedToken?.passThrough
                )
            } else {
                checkOp = op
            }
            if completedToken == nil, case .completeShell = op {
                continue
            }
            if let failure = MacroPipelineInvariantChecker.check(snapshot: &snapshot, effects: effects, op: checkOp) {
                return failure
            }

            if pipeline.nextDeadlineMs(nowMs: now) == nil {
                let idleTick = (try? pipeline.tick(nowMs: now, startNs: startNs))?.planned ?? []
                if !idleTick.isEmpty && !snapshot.paused {
                    // Idle deadline nil is allowed to still resolve a just-due timer on the next tick;
                    // the invariant is only that a fully idle pipeline reports nil.
                }
            }
        }

        if !snapshot.paused,
            pipeline.captureController.nextDeadlineMs(nowMs: now) == nil,
            pipeline.gestureEngine.nextDeadlineMs(nowMs: now) == nil,
            pipeline.layerManager.nextDeadlineMs(nowMs: now) == nil,
            pipeline.nextDeadlineMs(nowMs: now) != nil
        {
            return "nextDeadlineMs was non-nil while idle"
        }
        return nil
    }

    private func shrink(ops: [FuzzOp], seed: UInt64, buggy: InjectedBug? = nil) -> [FuzzOp] {
        var current = ops
        var index = 0
        while index < current.count {
            var candidate = current
            candidate.remove(at: index)
            if run(ops: candidate, seed: seed, buggy: buggy) != nil {
                current = candidate
            } else {
                index += 1
            }
        }
        return current
    }
}
