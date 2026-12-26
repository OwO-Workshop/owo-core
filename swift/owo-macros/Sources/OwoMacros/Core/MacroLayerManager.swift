import Foundation
import OwoCtlSwift

/// Action dispatched when a macro binding fires.
public enum MacroAction: Sendable, Equatable {
    /// Active low-latency Control path (`service.call`, `< 150 us` p99 target).
    case serviceCall(serviceId: String, action: String, arguments: [String: JSONValue])
    /// Async synthetic keystroke synthesized via `CGEvent` when Accessibility is granted.
    case sendKeystroke(key: String, modifiers: [String] = [])
    /// Async shell command or shell script executed off the hot dispatch path via `MacroActionExecutor`.
    /// When `script` is non-empty, execution runs `/bin/zsh -lc <script>` while preserving legacy `command` + `args`.
    case shellCommand(command: String, args: [String] = [], cwd: String? = nil, script: String? = nil)
    /// Async clipboard text write (with optional `Cmd+V` auto-paste when Accessibility trusted).
    case clipboardText(text: String, autoPaste: Bool = false)
    /// Passive Observation-only macro (`log.emit("macro.fired")` without RPC).
    case observeOnly(label: String)
    /// Convenience factory for a multi-line / piped `/bin/zsh -lc` shell script action.
    public static func shellScript(_ script: String, cwd: String? = nil) -> MacroAction {
        .shellCommand(command: "/bin/zsh", args: ["-lc", script], cwd: cwd, script: script)
    }

    /// Resolves a `.shellCommand` action into the concrete executable, arguments, and optional cwd.
    public var resolvedShellInvocation: (command: String, args: [String], cwd: String?)? {
        guard case .shellCommand(let command, let args, let cwd, let script) = self else {
            return nil
        }
        if let script, !script.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return ("/bin/zsh", ["-lc", script], cwd)
        }
        return (command, args, cwd)
    }

    /// Returns the human-editable shell script/command string for Studio UI editing.
    public var editableShellText: String? {
        guard case .shellCommand(let command, let args, _, let script) = self else {
            return nil
        }
        if let script, !script.isEmpty {
            return script
        }
        if (command == "/bin/zsh" || command == "/bin/sh" || command == "/bin/bash"),
           args.count == 2,
           (args[0] == "-lc" || args[0] == "-c")
        {
            return args[1]
        }
        return ([command] + args).joined(separator: " ")
    }

    /// Returns the optional working directory for `.shellCommand` actions.
    public var shellWorkingDirectory: String? {
        guard case .shellCommand(_, _, let cwd, _) = self else {
            return nil
        }
        return cwd
    }
}

extension MacroAction: Codable {
    private enum CodingKeys: String, CodingKey {
        case kind
        case serviceId = "service_id"
        case action
        case arguments
        case key
        case modifiers
        case command
        case args
        case cwd
        case script
        case text
        case autoPaste = "auto_paste"
        case label
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try c.decode(String.self, forKey: .kind)
        switch kind {
        case "service_call":
            self = .serviceCall(
                serviceId: try c.decode(String.self, forKey: .serviceId),
                action: try c.decode(String.self, forKey: .action),
                arguments: try c.decodeIfPresent([String: JSONValue].self, forKey: .arguments) ?? [:]
            )
        case "send_keystroke":
            self = .sendKeystroke(
                key: try c.decode(String.self, forKey: .key),
                modifiers: try c.decodeIfPresent([String].self, forKey: .modifiers) ?? []
            )
        case "shell_command":
            let rawScript = try c.decodeIfPresent(String.self, forKey: .script)
            let rawCommand = try c.decodeIfPresent(String.self, forKey: .command)
            let rawArgs = try c.decodeIfPresent([String].self, forKey: .args)
            let cwd = try c.decodeIfPresent(String.self, forKey: .cwd)
            if let script = rawScript {
                guard !script.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                    throw OwoCtlError.invalidParams("shell_command script must be non-empty")
                }
                let command = rawCommand.flatMap { $0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : $0 } ?? "/bin/zsh"
                let args = rawArgs ?? ["-lc", script]
                self = .shellCommand(command: command, args: args, cwd: cwd, script: script)
            } else if let command = rawCommand, !command.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                self = .shellCommand(command: command, args: rawArgs ?? [], cwd: cwd, script: nil)
            } else {
                throw OwoCtlError.invalidParams("shell_command requires non-empty 'script' or 'command'")
            }
        case "clipboard_text":
            self = .clipboardText(
                text: try c.decode(String.self, forKey: .text),
                autoPaste: try c.decodeIfPresent(Bool.self, forKey: .autoPaste) ?? false
            )
        case "observe_only":
            self = .observeOnly(label: try c.decode(String.self, forKey: .label))
        default:
            throw OwoCtlError.invalidParams("unsupported macro action kind '\(kind)'")
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .serviceCall(let serviceId, let action, let arguments):
            try c.encode("service_call", forKey: .kind)
            try c.encode(serviceId, forKey: .serviceId)
            try c.encode(action, forKey: .action)
            try c.encode(arguments, forKey: .arguments)
        case .sendKeystroke(let key, let modifiers):
            try c.encode("send_keystroke", forKey: .kind)
            try c.encode(key, forKey: .key)
            try c.encode(modifiers, forKey: .modifiers)
        case .shellCommand(let command, let args, let cwd, let script):
            try c.encode("shell_command", forKey: .kind)
            try c.encode(command, forKey: .command)
            try c.encode(args, forKey: .args)
            try c.encodeIfPresent(cwd, forKey: .cwd)
            try c.encodeIfPresent(script, forKey: .script)
        case .clipboardText(let text, let autoPaste):
            try c.encode("clipboard_text", forKey: .kind)
            try c.encode(text, forKey: .text)
            try c.encode(autoPaste, forKey: .autoPaste)
        case .observeOnly(let label):
            try c.encode("observe_only", forKey: .kind)
            try c.encode(label, forKey: .label)
        }
    }
}

/// Declarative mapping from a normalized key/gesture (or device-scoped `KeybindTrigger`) to an action.
public struct MacroBinding: Codable, Sendable, Equatable {
    public let id: String
    public let name: String
    public let enabled: Bool
    public let key: String
    public let modifiers: Set<String>
    public let gesture: GestureKind
    public let trigger: KeybindTrigger?
    public let action: MacroAction

    enum CodingKeys: String, CodingKey {
        case id
        case name
        case enabled
        case key
        case modifiers
        case gesture
        case trigger
        case action
    }

    /// Backwards-compatible initializer preserved for existing tests and default hardware bindings.
    public init(
        id: String,
        key: String,
        modifiers: Set<String> = [],
        gesture: GestureKind,
        action: MacroAction
    ) {
        self.id = id
        self.name = id
        self.enabled = true
        self.key = key
        self.modifiers = modifiers
        self.gesture = gesture
        self.trigger = nil
        self.action = action
    }

    /// Extended initializer supporting `name`, `enabled`, and structured device/global `KeybindTrigger`.
    public init(
        id: String,
        name: String,
        enabled: Bool = true,
        trigger: KeybindTrigger,
        action: MacroAction
    ) {
        self.id = id
        self.name = name.isEmpty ? id : name
        self.enabled = enabled
        self.key = trigger.key
        self.modifiers = trigger.modifiers
        self.gesture = trigger.gesture
        self.trigger = trigger
        self.action = action
    }

    public init(
        id: String,
        name: String,
        enabled: Bool = true,
        key: String,
        modifiers: Set<String> = [],
        gesture: GestureKind,
        trigger: KeybindTrigger? = nil,
        action: MacroAction
    ) {
        self.id = id
        self.name = name.isEmpty ? id : name
        self.enabled = enabled
        self.key = trigger?.key ?? key
        self.modifiers = trigger?.modifiers ?? modifiers
        self.gesture = trigger?.gesture ?? gesture
        self.trigger = trigger
        self.action = action
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let id = try c.decode(String.self, forKey: .id)
        let name = try c.decodeIfPresent(String.self, forKey: .name) ?? id
        let enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? true
        let trigger = try c.decodeIfPresent(KeybindTrigger.self, forKey: .trigger)
        let key = try c.decodeIfPresent(String.self, forKey: .key) ?? trigger?.key ?? ""
        let modList = try c.decodeIfPresent([String].self, forKey: .modifiers)
        let modifiers = modList.map(Set.init) ?? trigger?.modifiers ?? []
        let gesture = try c.decodeIfPresent(GestureKind.self, forKey: .gesture) ?? trigger?.gesture ?? .singleTap
        let action = try c.decode(MacroAction.self, forKey: .action)
        self.init(
            id: id,
            name: name,
            enabled: enabled,
            key: key,
            modifiers: modifiers,
            gesture: gesture,
            trigger: trigger,
            action: action
        )
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(name, forKey: .name)
        try c.encode(enabled, forKey: .enabled)
        try c.encode(key, forKey: .key)
        try c.encode(modifiers.sorted(), forKey: .modifiers)
        try c.encode(gesture, forKey: .gesture)
        try c.encodeIfPresent(trigger, forKey: .trigger)
        try c.encode(action, forKey: .action)
    }

    private func accepts(_ source: InputSource, vid: UInt16?, pid: UInt16?, name: String?) -> Bool {
        guard enabled else { return false }

        if let trigger {
            switch trigger.scope {
            case .device:
                // Device-scoped bindings (e.g. Wooting UwU) NEVER match untagged/main keyboard events.
                guard vid != nil || name != nil else {
                    return false
                }
                if let reqVid = trigger.deviceVid, vid != reqVid {
                    return false
                }
                if let reqPid = trigger.devicePid, pid != reqPid {
                    return false
                }
                // The built-in UwU preset covers multiple models without claiming the vendor's other keyboards.
                if trigger.deviceVid == HidDeviceInfo.wootingVendorId, trigger.devicePid == nil,
                   trigger.deviceName == "Wooting UwU" {
                    guard let pid, HidDeviceInfo.wootingUwUProductIds.contains(pid) else {
                        return false
                    }
                }
                if trigger.deviceVid == nil, let reqName = trigger.deviceName, name != reqName {
                    return false
                }
            case .global:
                // Global shortcuts do not hijack dedicated USB HID keypad presses.
                if source == .hidKeypad {
                    return false
                }
            }
        }

        return true
    }

    /// Only assigned gestures may delay or consume a tap on this device.
    func capability(for event: UnifiedInputEvent) -> KeyCapabilityMask {
        guard accepts(event.source, vid: event.deviceVid, pid: event.devicePid, name: event.deviceName) else {
            return .none
        }
        if case .chord(let keys) = gesture {
            // A chord combines the modifiers of all participating presses.
            return keys.contains(event.key) && event.modifiers.isSubset(of: modifiers) ? .chord : .none
        }
        guard modifiers == event.modifiers, matchesKey(event.key) else { return .none }
        switch gesture {
        case .singleTap: return .singleTap
        case .doubleTap: return .doubleTap
        case .hold: return .hold
        case .keyDown: return .immediateDown
        case .chord: return .none
        }
    }

    private func matchesKey(_ other: String) -> Bool {
        key == other || KeyCodeMap.normalizeKey(key) == KeyCodeMap.normalizeKey(other)
    }

    public func matches(_ resolved: ResolvedGesture) -> Bool {
        guard modifiers == resolved.modifiers,
              accepts(resolved.source, vid: resolved.deviceVid, pid: resolved.devicePid, name: resolved.deviceName)
        else { return false }
        switch (gesture, resolved.kind) {
        case (.chord(let expected), .chord(let actual)):
            return expected.sorted() == actual.sorted()
        case (.keyDown, .keyDown), (.singleTap, .singleTap), (.doubleTap, .doubleTap), (.hold, .hold):
            return matchesKey(resolved.key)
        default:
            return false
        }
    }
}

/// Definition of a generic `StateTable`-triggered macro layer registered from any product's
/// `AbilityManifest.macro_layers[]` (`CHARTER.md` §10.1, §10.5).
public struct RegisteredMacroLayer: Sendable, Equatable {
    public let spec: MacroLayerSpec
    public let ownerPid: Int32?
    public let bindings: [MacroBinding]
    public let zeroDownLag: Bool

    public init(
        spec: MacroLayerSpec,
        ownerPid: Int32? = nil,
        bindings: [MacroBinding] = [],
        zeroDownLag: Bool = true
    ) {
        self.spec = spec
        self.ownerPid = ownerPid
        self.bindings = bindings
        self.zeroDownLag = zeroDownLag
    }
}

/// Currently active macro layer entry on the priority stack.
public struct ActiveMacroLayer: Sendable, Equatable {
    public let layerId: String
    public let ownerServiceId: String
    public let ownerPid: Int32?
    public let priority: UInt8
    public let activatedAtMs: UInt64
    public let expiresAtMs: UInt64?
    public let zeroDownLag: Bool
    public let bindings: [MacroBinding]
}

/// Generic, display-blind `StateTable`-triggered `macro_layers[]` manager with `0 ms` down-lag
/// support, renewable `ttl_ms` leases, and `EVFILT_PROC` auto-pop on target process exit.
public final class MacroLayerManager: @unchecked Sendable {
    private let lock = NSLock()
    /// Serializes `processWatcher.watch`/`unwatch` transitions so concurrent `applyStateDelta` and
    /// `expireLeases` can never race to drop an active PID's `EVFILT_PROC` watch.
    private let watcherLock = NSLock()
    private let clock: MacroClock
    private let processWatcher: ProcessExitWatcher?
    private var definitions: [String: RegisteredMacroLayer] = [:]
    private var active: [String: ActiveMacroLayer] = [:]
    private var watchedPids: Set<Int32> = []

    public init(clock: MacroClock, processWatcher: ProcessExitWatcher? = nil) {
        self.clock = clock
        self.processWatcher = processWatcher
    }

    /// Registers a declarative `MacroLayerSpec` from any product's `AbilityManifest`.
    public func registerLayer(_ definition: RegisteredMacroLayer) throws {
        try definition.spec.validate()
        lock.lock()
        definitions[definition.spec.layerId] = definition
        lock.unlock()
    }

    /// Returns the currently registered definition for `layerId`, if present.
    public func registeredLayer(id layerId: String) -> RegisteredMacroLayer? {
        lock.lock()
        defer { lock.unlock() }
        return definitions[layerId]
    }

    /// Unregisters a layer definition and pops it if currently active, releasing unused `EVFILT_PROC` watches.
    public func unregisterLayer(id layerId: String) {
        watcherLock.lock()
        defer { watcherLock.unlock() }

        lock.lock()
        definitions.removeValue(forKey: layerId)
        let removed = active.removeValue(forKey: layerId)
        lock.unlock()

        if let oldPid = removed?.ownerPid {
            unwatchIfUnusedLocked(pid: oldPid)
        }
    }

    /// Evaluates a `StateEntry` snapshot (e.g. from `state.watch`) against all registered layers.
    public func applyStateEntry(_ entry: StateEntry, ownerPid: Int32? = nil) throws {
        let delta = StateDeltaParams(
            serviceId: entry.serviceId,
            key: entry.key,
            removed: false,
            summaryState: entry.summaryState,
            payload: entry.payload,
            updatedAtUnixMs: entry.updatedAtUnixMs,
            hostId: entry.hostId
        )
        try applyStateDelta(delta, ownerPid: ownerPid)
    }

    /// Evaluates an incoming `StateDeltaParams` update against all registered `macro_layers[]`.
    /// Matching state activates or renews the layer (arming `EVFILT_PROC` on `ownerPid`, rotating
    /// old PIDs, and rolling back if `watch()` fails); non-matching or removed state pops the layer.
    public func applyStateDelta(_ delta: StateDeltaParams, ownerPid: Int32? = nil) throws {
        let nowMs = clock.nowMs()
        watcherLock.lock()
        defer { watcherLock.unlock() }

        lock.lock()
        let matchingDefs = definitions.values.filter {
            $0.spec.whenState.serviceId == delta.serviceId && $0.spec.whenState.key == delta.key
        }
        lock.unlock()

        for def in matchingDefs {
            let layerId = def.spec.layerId
            let shouldActivate = !delta.removed && Self.triggerMatches(def.spec.whenState, delta: delta)

            if shouldActivate {
                let payloadPid = delta.payload?["owner_pid"]?.intValue
                    .flatMap { Int32(exactly: $0) }
                    .flatMap { $0 > 0 ? $0 : nil }
                let explicitPid = ownerPid.flatMap { $0 > 0 ? $0 : nil }
                let defPid = def.ownerPid.flatMap { $0 > 0 ? $0 : nil }
                let effectivePid = explicitPid ?? payloadPid ?? defPid

                let expiresAt: UInt64?
                if let ttl = def.spec.ttlMs {
                    let (sum, overflow) = nowMs.addingReportingOverflow(ttl)
                    expiresAt = overflow ? UInt64.max : sum
                } else {
                    expiresAt = nil
                }

                let newLayer = ActiveMacroLayer(
                    layerId: layerId,
                    ownerServiceId: def.spec.whenState.serviceId,
                    ownerPid: effectivePid,
                    priority: def.spec.priority ?? 1,
                    activatedAtMs: nowMs,
                    expiresAtMs: expiresAt,
                    zeroDownLag: def.zeroDownLag,
                    bindings: def.bindings
                )

                lock.lock()
                let previousLayer = active[layerId]
                active[layerId] = newLayer
                let needsWatch = effectivePid.map { !watchedPids.contains($0) } ?? false
                lock.unlock()

                if let pid = effectivePid, needsWatch {
                    do {
                        lock.lock()
                        watchedPids.insert(pid)
                        lock.unlock()
                        try processWatcher?.watch(pid: pid) { [weak self] exitedPid in
                            self?.handleProcessExit(pid: exitedPid)
                        }
                    } catch {
                        // Roll back layer activation on watch failure so no unguarded layer stays active.
                        lock.lock()
                        watchedPids.remove(pid)
                        if let prev = previousLayer {
                            active[layerId] = prev
                        } else {
                            active.removeValue(forKey: layerId)
                        }
                        lock.unlock()
                        throw error
                    }
                }

                // If renewal rotated `ownerPid`, unwatch the previous PID when no active layer uses it.
                if let oldPid = previousLayer?.ownerPid, oldPid != effectivePid {
                    unwatchIfUnusedLocked(pid: oldPid)
                }
            } else {
                lock.lock()
                let removed = active.removeValue(forKey: layerId)
                lock.unlock()
                if let oldPid = removed?.ownerPid {
                    unwatchIfUnusedLocked(pid: oldPid)
                }
            }
        }
    }

    /// Pops any active layers whose renewable `ttl_ms` lease has expired at `nowMs`.
    @discardableResult
    public func expireLeases(nowMs: UInt64? = nil) -> [String] {
        let now = nowMs ?? clock.nowMs()
        watcherLock.lock()
        defer { watcherLock.unlock() }

        var expiredIds: [String] = []
        var candidatePids: Set<Int32> = []

        lock.lock()
        for (layerId, layer) in active {
            if let exp = layer.expiresAtMs, now >= exp {
                expiredIds.append(layerId)
            }
        }
        for id in expiredIds {
            if let removed = active.removeValue(forKey: id), let pid = removed.ownerPid {
                candidatePids.insert(pid)
            }
        }
        lock.unlock()

        for pid in candidatePids {
            unwatchIfUnusedLocked(pid: pid)
        }
        return expiredIds
    }

    /// Returns milliseconds remaining until the earliest active `ttl_ms` lease expires relative to
    /// `nowMs` (`0` if already expired, `nil` when no timed layer is active).
    public func nextDeadlineMs(nowMs: UInt64? = nil) -> UInt64? {
        let now = nowMs ?? clock.nowMs()
        lock.lock()
        defer { lock.unlock() }
        var earliest: UInt64?
        for layer in active.values {
            guard let exp = layer.expiresAtMs else { continue }
            let remaining = exp > now ? (exp - now) : 0
            earliest = earliest.map { min($0, remaining) } ?? remaining
        }
        return earliest
    }

    /// Auto-pops all active layers owned by `pid` when `EVFILT_PROC` signals `NOTE_EXIT`.
    @discardableResult
    public func handleProcessExit(pid: Int32) -> [String] {
        var popped: [String] = []
        lock.lock()
        watchedPids.remove(pid)
        for (layerId, layer) in active where layer.ownerPid == pid {
            popped.append(layerId)
        }
        for id in popped {
            active.removeValue(forKey: id)
        }
        lock.unlock()
        return popped
    }

    /// Returns all currently active (non-expired) layers ordered by descending priority.
    public func activeLayers(nowMs: UInt64? = nil) -> [ActiveMacroLayer] {
        _ = expireLeases(nowMs: nowMs)
        lock.lock()
        let snapshot = Array(active.values)
        lock.unlock()
        return snapshot.sorted { lhs, rhs in
            if lhs.priority != rhs.priority {
                return lhs.priority > rhs.priority
            }
            if lhs.activatedAtMs != rhs.activatedAtMs {
                return lhs.activatedAtMs > rhs.activatedAtMs
            }
            return lhs.layerId < rhs.layerId
        }
    }

    /// Returns the highest-priority active layer, if any.
    public func topActiveLayer(nowMs: UInt64? = nil) -> ActiveMacroLayer? {
        activeLayers(nowMs: nowMs).first
    }

    /// Returns `true` iff an active `zeroDownLag` layer expects immediate `.keyDown` dispatch
    /// for `(key, modifiers)` (leaving `.hold`/`.doubleTap`/`.singleTap` bindings unaffected).
    public func requiresZeroDownLag(
        forKey key: String,
        modifiers: Set<String> = [],
        nowMs: UInt64? = nil
    ) -> Bool {
        let layers = activeLayers(nowMs: nowMs)
        for layer in layers where layer.zeroDownLag {
            if layer.bindings.isEmpty {
                return true
            }
            if layer.bindings.contains(where: {
                $0.key == key && $0.modifiers == modifiers && $0.gesture == .keyDown
            }) {
                return true
            }
        }
        return false
    }

    private func unwatchIfUnusedLocked(pid: Int32) {
        lock.lock()
        let stillReferenced = active.values.contains(where: { $0.ownerPid == pid })
        let shouldUnwatch = !stillReferenced && watchedPids.remove(pid) != nil
        lock.unlock()

        if shouldUnwatch {
            processWatcher?.unwatch(pid: pid)
        }
    }

    private static func triggerMatches(_ trigger: MacroLayerTrigger, delta: StateDeltaParams) -> Bool {
        if let expectedSummary = trigger.summaryState, delta.summaryState != expectedSummary {
            return false
        }
        if let expectedEquals = trigger.equals {
            guard let payload = delta.payload else { return false }
            switch expectedEquals {
            case .object(let expectedMap):
                for (k, v) in expectedMap where payload[k] != v {
                    return false
                }
            default:
                if payload["value"] != expectedEquals && payload["active"] != expectedEquals {
                    return false
                }
            }
        }
        return true
    }
}
