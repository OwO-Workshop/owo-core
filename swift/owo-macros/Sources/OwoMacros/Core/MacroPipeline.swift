import Foundation
import OwoCtlSwift

/// Typed effects produced by `MacroPipeline`. The dispatcher interprets them off-lock.
public enum MacroPipelineEffect: Sendable, Equatable {
    case updateSwallowedShortcuts(Set<GlobalShortcutMatch>)
    case dispatchServiceCall(ServiceCallParams, bindingId: String, gesture: ResolvedGesture, layerId: String?)
    case executeAsyncAction(binding: MacroBinding, action: MacroAction, passThrough: GlobalShortcutMatch?)
    case emitObservationLog(LogEmitParams)
    case repostKeystroke(GlobalShortcutMatch)
    case captureCompleted(KeybindTrigger)
    case deadlineChanged(UInt64?)
}

/// Result of one pipeline transition, including the dispatch outcomes existing callers still observe.
public struct MacroPipelineTransition: Sendable {
    public let effects: [MacroPipelineEffect]
    public let planned: [MacroPipelinePlan]

    public init(effects: [MacroPipelineEffect], planned: [MacroPipelinePlan]) {
        self.effects = effects
        self.planned = planned
    }
}

/// One resolved gesture after binding match, used by the dispatcher to rebuild `DispatchOutcome`.
public struct MacroPipelinePlan: Sendable {
    public let gesture: ResolvedGesture
    public let layerId: String?
    public let binding: MacroBinding?
    public let startNs: UInt64
    public let emitObservation: Bool
}

/// Token pairing a fired async action with the swallowed shortcut it may give back.
public struct MacroPipelineShellToken: Sendable, Equatable {
    public let bindingId: String
    public let passThrough: GlobalShortcutMatch?

    public init(bindingId: String, passThrough: GlobalShortcutMatch?) {
        self.bindingId = bindingId
        self.passThrough = passThrough
    }
}

/// Pure decision core for capture, pause, layers, gestures, binding match, swallow, and repost.
///
/// The dispatcher holds the lock around mutations. This type itself takes no lock.
public final class MacroPipeline: @unchecked Sendable {
    public static let passThroughExitCode: Int32 = 3

    public let serviceId: String
    public let gestureEngine: GestureEngine
    public let layerManager: MacroLayerManager
    public let captureController: KeybindCaptureController

    private var bindings: [MacroBinding]
    private var paused: Bool
    private var lastSwallowed: Set<GlobalShortcutMatch>
    private let clock: MacroClock

    public init(
        serviceId: String = MacroDispatcher.canonicalServiceId,
        clock: MacroClock,
        gestureEngine: GestureEngine = GestureEngine(),
        layerManager: MacroLayerManager? = nil,
        captureController: KeybindCaptureController = KeybindCaptureController(),
        bindings: [MacroBinding] = [],
        paused: Bool = false
    ) {
        self.serviceId = serviceId
        self.clock = clock
        self.gestureEngine = gestureEngine
        self.layerManager = layerManager ?? MacroLayerManager(clock: clock)
        self.captureController = captureController
        self.bindings = bindings
        self.paused = paused
        self.lastSwallowed = paused ? [] : Self.swallowedShortcuts(in: bindings)
    }

    public var isPaused: Bool { paused }

    public func currentBindings() -> [MacroBinding] { bindings }

    /// Computes the set of explicitly bound global shortcuts eligible for selective swallowing.
    public func globalSwallowedShortcuts() -> Set<GlobalShortcutMatch> {
        paused ? [] : Self.swallowedShortcuts(in: bindings)
    }

    public static func swallowedShortcuts(in bindings: [MacroBinding]) -> Set<GlobalShortcutMatch> {
        Set(bindings.compactMap { binding in
            guard binding.enabled, let trigger = binding.trigger, trigger.scope == .global else { return nil }
            return GlobalShortcutMatch(key: trigger.key, modifiers: trigger.modifiers)
        })
    }

    public static func passThroughShortcut(for gesture: ResolvedGesture) -> GlobalShortcutMatch? {
        guard gesture.source == .globalHotkey, gesture.kind == .singleTap || gesture.kind == .hold else { return nil }
        return GlobalShortcutMatch(key: gesture.key, modifiers: gesture.modifiers)
    }

    /// Replaces base bindings and emits a swallow-set update when the effective set changes.
    public func replaceBindings(_ next: [MacroBinding]) -> [MacroPipelineEffect] {
        bindings = next
        return swallowEffectsIfChanged()
    }

    /// Updates pause state. Pausing cancels pending gesture input and swallows nothing.
    public func setPaused(_ next: Bool) -> [MacroPipelineEffect] {
        if next { gestureEngine.cancelPendingInput() }
        let changed = paused != next
        paused = next
        var effects = swallowEffectsIfChanged()
        if changed, !next {
            effects.append(.deadlineChanged(nextDeadlineMs()))
        }
        return effects
    }

    /// Applies a `StateTable` layer delta through the owned `MacroLayerManager`.
    public func applyStateDelta(_ delta: StateDeltaParams, ownerPid: Int32? = nil) throws -> [MacroPipelineEffect] {
        try layerManager.applyStateDelta(delta, ownerPid: ownerPid)
        return [.deadlineChanged(nextDeadlineMs())]
    }

    /// Ingests one normalized input event and returns typed effects plus planned outcomes.
    public func ingest(
        _ event: UnifiedInputEvent,
        callStack: [String] = [],
        reactionDepth: Int = 0,
        startNs: UInt64
    ) throws -> MacroPipelineTransition {
        try enforceReactionDepthGuard(reactionDepth)

        let wasCapturing = captureController.isCapturing
        if captureController.intercept(event) {
            var effects: [MacroPipelineEffect] = []
            if wasCapturing, !captureController.isCapturing, let captured = captureController.status().captured {
                effects.append(.captureCompleted(captured))
            }
            effects.append(.deadlineChanged(nextDeadlineMs(nowMs: event.timestampMs)))
            return MacroPipelineTransition(effects: effects, planned: [])
        }

        guard !paused else {
            return MacroPipelineTransition(effects: [], planned: [])
        }

        let zeroDownLag = layerManager.requiresZeroDownLag(
            forKey: event.key,
            modifiers: event.modifiers,
            nowMs: event.timestampMs
        )
        var gestures = KeyCapabilityMask.allGestures
        if event.source == .hidKeypad, event.phase == .down, !zeroDownLag {
            let layers = layerManager.activeLayers(nowMs: event.timestampMs)
            let assigned = (layers.flatMap(\.bindings) + bindings).reduce(into: KeyCapabilityMask.none) {
                $0.formUnion($1.capability(for: event))
            }
            if assigned.contains(.singleTap) { gestures = assigned }
        }
        let resolved = gestureEngine.process(event, zeroDownLag: zeroDownLag, assignedGestures: gestures)
        return try planResolved(resolved, callStack: callStack, startNs: startNs, nowMs: event.timestampMs)
    }

    /// Advances gesture timers, capture timeouts, and layer leases.
    public func tick(
        nowMs: UInt64,
        callStack: [String] = [],
        reactionDepth: Int = 0,
        startNs: UInt64
    ) throws -> MacroPipelineTransition {
        try enforceReactionDepthGuard(reactionDepth)
        captureController.tick(nowMs: nowMs)
        _ = layerManager.expireLeases(nowMs: nowMs)
        guard !paused else {
            return MacroPipelineTransition(
                effects: [.deadlineChanged(nextDeadlineMs(nowMs: nowMs))],
                planned: []
            )
        }
        let resolved = gestureEngine.tick(nowMs: nowMs)
        return try planResolved(resolved, callStack: callStack, startNs: startNs, nowMs: nowMs)
    }

    /// Completes a shell action. Exit code `3` or launch failure emits exactly one repost when a key was swallowed.
    public func completeShellAction(
        token: MacroPipelineShellToken,
        result: Result<Int32, Error>
    ) -> [MacroPipelineEffect] {
        let passesKeyThrough: Bool
        switch result {
        case .success(let exitCode):
            passesKeyThrough = exitCode == Self.passThroughExitCode
        case .failure:
            passesKeyThrough = true
        }
        guard passesKeyThrough, let shortcut = token.passThrough else { return [] }
        return [.repostKeystroke(shortcut)]
    }

    /// Earliest pending gesture, capture, or layer deadline relative to `nowMs`.
    public func nextDeadlineMs(nowMs: UInt64? = nil) -> UInt64? {
        let now = nowMs ?? clock.nowMs()
        var earliest = gestureEngine.nextDeadlineMs(nowMs: now)
        if let captureWait = captureController.nextDeadlineMs(nowMs: now) {
            earliest = earliest.map { min($0, captureWait) } ?? captureWait
        }
        if let layerWait = layerManager.nextDeadlineMs(nowMs: now) {
            earliest = earliest.map { min($0, layerWait) } ?? layerWait
        }
        return earliest
    }

    public func resolveBinding(for gesture: ResolvedGesture) -> (String?, MacroBinding?) {
        let activeLayers = layerManager.activeLayers(nowMs: gesture.resolvedAtMs)
        for layer in activeLayers {
            if let hit = layer.bindings.first(where: { $0.matches(gesture) }) {
                return (layer.layerId, hit)
            }
        }
        if let baseHit = bindings.first(where: { $0.matches(gesture) }) {
            return (nil, baseHit)
        }
        return (activeLayers.first?.layerId, nil)
    }

    /// Plans a direct `macros.trigger` / Run Now fire for `id` without a key press.
    public func planTrigger(
        id: String,
        callStack: [String] = [],
        reactionDepth: Int = 0,
        startNs: UInt64,
        nowMs: UInt64
    ) throws -> MacroPipelineTransition {
        try enforceReactionDepthGuard(reactionDepth)
        let (layerId, binding) = lookupBinding(id: id, nowMs: nowMs)
        guard let binding else {
            throw OwoCtlError.invalidParams("unknown macro binding '\(id)'")
        }
        let gesture = ResolvedGesture(
            key: binding.key,
            keys: binding.key.contains("+") ? binding.key.split(separator: "+").map(String.init) : [binding.key],
            modifiers: binding.modifiers,
            kind: binding.gesture,
            source: .injected,
            resolvedAtMs: nowMs,
            latencyMs: 0,
            deviceVid: binding.trigger?.deviceVid,
            devicePid: binding.trigger?.devicePid,
            deviceName: binding.trigger?.deviceName
        )
        return try planResolved(
            [gesture],
            callStack: callStack,
            startNs: startNs,
            nowMs: nowMs,
            forcedBinding: (layerId, binding)
        )
    }

    public func lookupBinding(id: String, nowMs: UInt64) -> (String?, MacroBinding?) {
        let activeLayers = layerManager.activeLayers(nowMs: nowMs)
        for layer in activeLayers {
            if let hit = layer.bindings.first(where: { $0.id == id }) {
                return (layer.layerId, hit)
            }
        }
        if let baseHit = bindings.first(where: { $0.id == id }) {
            return (nil, baseHit)
        }
        return (nil, nil)
    }

    private func planResolved(
        _ gestures: [ResolvedGesture],
        callStack: [String],
        startNs: UInt64,
        nowMs: UInt64,
        forcedBinding: (String?, MacroBinding)? = nil
    ) throws -> MacroPipelineTransition {
        var effects: [MacroPipelineEffect] = []
        var planned: [MacroPipelinePlan] = []
        planned.reserveCapacity(gestures.count)

        for gesture in gestures {
            let (matchedLayerId, matchedBinding): (String?, MacroBinding?)
            if let forcedBinding {
                matchedLayerId = forcedBinding.0
                matchedBinding = forcedBinding.1
            } else {
                (matchedLayerId, matchedBinding) = resolveBinding(for: gesture)
            }
            guard let binding = matchedBinding else {
                if let candidate = Self.passThroughShortcut(for: gesture),
                    Self.swallowedShortcuts(in: bindings).contains(candidate)
                {
                    effects.append(.repostKeystroke(candidate))
                }
                planned.append(
                    MacroPipelinePlan(
                        gesture: gesture,
                        layerId: matchedLayerId,
                        binding: nil,
                        startNs: startNs,
                        emitObservation: false
                    )
                )
                continue
            }

            switch binding.action {
            case .serviceCall(let targetService, let action, let arguments):
                let outgoingStack: [String]
                if callStack.last == serviceId {
                    outgoingStack = callStack
                } else {
                    outgoingStack = try validateCallStack(callStack, targetService: serviceId)
                }
                _ = try validateCallStack(outgoingStack, targetService: targetService)
                let params = ServiceCallParams(
                    serviceId: targetService,
                    action: action,
                    arguments: arguments,
                    callStack: outgoingStack
                )
                effects.append(
                    .dispatchServiceCall(params, bindingId: binding.id, gesture: gesture, layerId: matchedLayerId)
                )
            case .shellCommand, .clipboardText, .sendKeystroke:
                effects.append(
                    .executeAsyncAction(
                        binding: binding,
                        action: binding.action,
                        passThrough: Self.passThroughShortcut(for: gesture)
                    )
                )
            case .observeOnly:
                break
            }

            planned.append(
                MacroPipelinePlan(
                    gesture: gesture,
                    layerId: matchedLayerId,
                    binding: binding,
                    startNs: startNs,
                    emitObservation: true
                )
            )
            effects.append(
                .emitObservationLog(
                    observationLog(
                        binding: binding,
                        gesture: gesture,
                        layerId: matchedLayerId,
                        startNs: startNs
                    )
                )
            )
        }

        effects.append(.deadlineChanged(nextDeadlineMs(nowMs: nowMs)))
        return MacroPipelineTransition(effects: effects, planned: planned)
    }

    private func observationLog(
        binding: MacroBinding,
        gesture: ResolvedGesture,
        layerId: String?,
        startNs: UInt64
    ) -> LogEmitParams {
        var logPayload: [String: JSONValue] = [
            "binding_id": .string(binding.id),
            "key": .string(gesture.key),
            "keys": .array(gesture.keys.map { .string($0) }),
            "gesture": .string(gesture.kind.wireName),
            "source": .string(gesture.source.rawValue),
            "latency_ms": .int(Int64(clamping: gesture.latencyMs)),
        ]
        if let layerId {
            logPayload["layer_id"] = .string(layerId)
        }
        return LogEmitParams(
            tsMs: clock.unixEpochMs(),
            tsMonoNs: startNs,
            level: .info,
            service: serviceId,
            kind: .event,
            message: MacroDispatcher.macroFiredLogMessage,
            payload: .object(logPayload)
        )
    }

    private func swallowEffectsIfChanged() -> [MacroPipelineEffect] {
        let next = globalSwallowedShortcuts()
        guard next != lastSwallowed else { return [] }
        lastSwallowed = next
        return [.updateSwallowedShortcuts(next)]
    }

    private func enforceReactionDepthGuard(_ reactionDepth: Int) throws {
        if reactionDepth != 0 {
            throw OwoCtlError.cycleDetected(
                "reaction_depth \(reactionDepth) must be 0 to prevent recursive macro chains"
            )
        }
    }
}
