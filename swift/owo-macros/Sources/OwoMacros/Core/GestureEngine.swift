import Foundation

/// Default 3-key chord detection window (`<= 60 ms`, `CHARTER.md` §6).
public let DEFAULT_CHORD_WINDOW_MS: UInt64 = 60

/// Default double-tap detection window (`<= 280 ms`, `CHARTER.md` §6).
public let DEFAULT_DOUBLE_TAP_WINDOW_MS: UInt64 = 280

/// Default hold threshold (`>= 600 ms`, `CHARTER.md` §6).
public let DEFAULT_HOLD_THRESHOLD_MS: UInt64 = 600

/// Default number of simultaneous keys forming a chord (`3-key chord`).
public let DEFAULT_CHORD_SIZE = 3

/// Configurable timing thresholds for the deterministic gesture state machine.
public struct GestureTimingConfig: Sendable, Equatable {
    public let chordWindowMs: UInt64
    public let doubleTapWindowMs: UInt64
    public let holdThresholdMs: UInt64
    public let chordSize: Int

    public init(
        chordWindowMs: UInt64 = DEFAULT_CHORD_WINDOW_MS,
        doubleTapWindowMs: UInt64 = DEFAULT_DOUBLE_TAP_WINDOW_MS,
        holdThresholdMs: UInt64 = DEFAULT_HOLD_THRESHOLD_MS,
        chordSize: Int = DEFAULT_CHORD_SIZE
    ) {
        self.chordWindowMs = chordWindowMs
        self.doubleTapWindowMs = doubleTapWindowMs
        self.holdThresholdMs = holdThresholdMs
        self.chordSize = max(2, chordSize)
    }

    public static let `default` = GestureTimingConfig()
}

/// Sole host-connected gesture classifier for OwO Pad, external HID keypads, and `CGEventTap`.
/// Deterministic, clock-driven gesture state machine enforcing per-key capability masks:
/// - `<= 60 ms` 3-key chord detection
/// - `<= 280 ms` double-tap detection (requiring matching modifiers)
/// - `>= 600 ms` hold detection
/// - `0 ms` key-down dispatch when `zeroDownLag` is active (e.g. `StateTable` `macro_layers[]`).
public final class GestureEngine {
    private struct ActivePress {
        let trackKey: String
        let key: String
        let source: InputSource
        let modifiers: Set<String>
        let downMs: UInt64
        let mask: KeyCapabilityMask
        let deviceVid: UInt16?
        let devicePid: UInt16?
        let deviceName: String?
        var consumedByChord: Bool = false
        var consumedByHold: Bool = false
        var consumedByDoubleTap: Bool = false
        var consumedByImmediateDown: Bool = false
    }

    private struct PendingSingleTap {
        let key: String
        let source: InputSource
        let modifiers: Set<String>
        let downMs: UInt64
        let upMs: UInt64
        let mask: KeyCapabilityMask
        let deviceVid: UInt16?
        let devicePid: UInt16?
        let deviceName: String?
    }

    public private(set) var config: GestureTimingConfig
    private let defaultCapabilityMask: KeyCapabilityMask
    private let keyCapabilities: [String: KeyCapabilityMask]
    private var activePresses: [String: ActivePress] = [:]
    private var pendingSingleTaps: [String: PendingSingleTap] = [:]
    private var chordOrder: [String] = []

    public init(
        config: GestureTimingConfig = .default,
        defaultCapabilityMask: KeyCapabilityMask = .allGestures,
        keyCapabilities: [String: KeyCapabilityMask] = [:]
    ) {
        self.config = config
        self.defaultCapabilityMask = defaultCapabilityMask
        self.keyCapabilities = keyCapabilities
    }

    /// Hot-swaps timing thresholds (e.g. on live `config.changed` reload).
    public func updateConfig(_ newConfig: GestureTimingConfig) {
        self.config = newConfig
    }

    /// A gesture begun before pause must never fire after resume.
    func cancelPendingInput() {
        activePresses.removeAll()
        pendingSingleTaps.removeAll()
        chordOrder.removeAll()
    }

    private static func trackingKey(for event: UnifiedInputEvent) -> String {
        guard let vid = event.deviceVid else {
            return event.key
        }
        return "\(vid):\(event.devicePid ?? 0):\(event.key)"
    }

    /// Returns the effective capability mask for `key`.
    public func capabilityMask(forKey key: String) -> KeyCapabilityMask {
        keyCapabilities[key] ?? defaultCapabilityMask
    }

    /// Processes a single normalized input event at `event.timestampMs`.
    /// When `zeroDownLag` is `true` (active `StateTable` `macro_layers[]`), key-down events
    /// bypass chord/double-tap/hold buffering and emit `.keyDown` with `0 ms` latency.
    public func process(
        _ event: UnifiedInputEvent,
        zeroDownLag: Bool = false
    ) -> [ResolvedGesture] {
        process(event, zeroDownLag: zeroDownLag, assignedGestures: .allGestures)
    }

    func process(
        _ event: UnifiedInputEvent,
        zeroDownLag: Bool,
        assignedGestures: KeyCapabilityMask
    ) -> [ResolvedGesture] {
        var emitted = tick(nowMs: event.timestampMs)
        switch event.phase {
        case .down:
            let mask = capabilityMask(forKey: event.key).intersection(assignedGestures.union(.immediateDown))
            guard !mask.isEmpty else { return emitted }
            emitted.append(contentsOf: handleKeyDown(event, mask: mask, zeroDownLag: zeroDownLag))
        case .up:
            emitted.append(contentsOf: handleKeyUp(event))
        }
        return emitted
    }

    /// Advances time-based triggers (expired double-tap single-tap flushes and `>= 600 ms` holds).
    public func tick(nowMs: UInt64) -> [ResolvedGesture] {
        var emitted: [ResolvedGesture] = []

        // 1. Flush pending single taps whose double-tap window (`> 280 ms`) has elapsed.
        let expiredTapKeys = pendingSingleTaps
            .filter { _, pending in
                nowMs > pending.upMs && (nowMs - pending.upMs) > config.doubleTapWindowMs
            }
            .sorted { $0.value.upMs < $1.value.upMs }
            .map(\.key)

        for key in expiredTapKeys {
            guard let pending = pendingSingleTaps.removeValue(forKey: key) else { continue }
            if pending.mask.contains(.singleTap) {
                let (wSum, wOv) = pending.upMs.addingReportingOverflow(config.doubleTapWindowMs)
                let (rSum, rOv) = wSum.addingReportingOverflow(1)
                let resolvedAt = (wOv || rOv) ? nowMs : min(nowMs, rSum)
                emitted.append(
                    ResolvedGesture(
                        key: pending.key,
                        keys: [pending.key],
                        modifiers: pending.modifiers,
                        kind: .singleTap,
                        source: pending.source,
                        resolvedAtMs: resolvedAt,
                        latencyMs: (resolvedAt >= pending.downMs) ? (resolvedAt - pending.downMs) : 0,
                        deviceVid: pending.deviceVid,
                        devicePid: pending.devicePid,
                        deviceName: pending.deviceName
                    )
                )
            }
        }

        // 2. Trigger holds for keys held `>= 600 ms` with `.hold` capability.
        let holdCandidates = activePresses.values
            .filter { press in
                press.mask.contains(.hold)
                    && !press.consumedByChord
                    && !press.consumedByHold
                    && !press.consumedByDoubleTap
                    && !press.consumedByImmediateDown
                    && nowMs >= press.downMs
                    && (nowMs - press.downMs) >= config.holdThresholdMs
            }
            .sorted { $0.downMs < $1.downMs }

        for press in holdCandidates {
            var updated = press
            updated.consumedByHold = true
            activePresses[press.trackKey] = updated
            chordOrder.removeAll { $0 == press.trackKey }
            emitted.append(
                ResolvedGesture(
                    key: press.key,
                    keys: [press.key],
                    modifiers: press.modifiers,
                    kind: .hold,
                    source: press.source,
                    resolvedAtMs: nowMs,
                    latencyMs: nowMs - press.downMs,
                    deviceVid: press.deviceVid,
                    devicePid: press.devicePid,
                    deviceName: press.deviceName
                )
            )
        }

        return emitted
    }

    /// Returns milliseconds remaining until the next pending tap flush or hold threshold fires
    /// relative to `nowMs` (`0` if already due, `nil` when no time-based gesture is pending).
    public func nextDeadlineMs(nowMs: UInt64) -> UInt64? {
        var earliest: UInt64?

        for pending in pendingSingleTaps.values {
            let (wSum, wOv) = pending.upMs.addingReportingOverflow(config.doubleTapWindowMs)
            let (deadline, rOv) = wSum.addingReportingOverflow(1)
            guard !wOv && !rOv else { continue }
            let remaining = deadline > nowMs ? (deadline - nowMs) : 0
            earliest = earliest.map { min($0, remaining) } ?? remaining
        }

        for press in activePresses.values {
            guard press.mask.contains(.hold),
                !press.consumedByChord,
                !press.consumedByHold,
                !press.consumedByDoubleTap,
                !press.consumedByImmediateDown
            else { continue }
            let (deadline, ov) = press.downMs.addingReportingOverflow(config.holdThresholdMs)
            guard !ov else { continue }
            let remaining = deadline > nowMs ? (deadline - nowMs) : 0
            earliest = earliest.map { min($0, remaining) } ?? remaining
        }

        return earliest
    }

    private func handleKeyDown(
        _ event: UnifiedInputEvent,
        mask: KeyCapabilityMask,
        zeroDownLag: Bool
    ) -> [ResolvedGesture] {
        let trackKey = Self.trackingKey(for: event)
        // Ignore duplicate key-repeat downs while already pressed.
        if activePresses[trackKey] != nil {
            return []
        }

        // Zero-lag active macro layer or explicit `.immediateDown` key fires immediately on key-down.
        if zeroDownLag || mask.contains(.immediateDown) {
            pendingSingleTaps.removeValue(forKey: trackKey)
            var press = ActivePress(
                trackKey: trackKey,
                key: event.key,
                source: event.source,
                modifiers: event.modifiers,
                downMs: event.timestampMs,
                mask: mask,
                deviceVid: event.deviceVid,
                devicePid: event.devicePid,
                deviceName: event.deviceName
            )
            press.consumedByImmediateDown = true
            activePresses[trackKey] = press
            return [
                ResolvedGesture(
                    key: event.key,
                    keys: [event.key],
                    modifiers: event.modifiers,
                    kind: .keyDown,
                    source: event.source,
                    resolvedAtMs: event.timestampMs,
                    latencyMs: 0,
                    deviceVid: event.deviceVid,
                    devicePid: event.devicePid,
                    deviceName: event.deviceName
                )
            ]
        }

        var emitted: [ResolvedGesture] = []

        // Check pending double-tap (`<= 280 ms` since first tap release AND identical modifiers).
        if mask.contains(.doubleTap), let pending = pendingSingleTaps[trackKey] {
            if pending.modifiers == event.modifiers,
                event.timestampMs >= pending.upMs,
                (event.timestampMs - pending.upMs) <= config.doubleTapWindowMs
            {
                pendingSingleTaps.removeValue(forKey: trackKey)
                var press = ActivePress(
                    trackKey: trackKey,
                    key: event.key,
                    source: event.source,
                    modifiers: event.modifiers,
                    downMs: event.timestampMs,
                    mask: mask,
                    deviceVid: event.deviceVid,
                    devicePid: event.devicePid,
                    deviceName: event.deviceName
                )
                press.consumedByDoubleTap = true
                activePresses[trackKey] = press
                let latency = (event.timestampMs >= pending.downMs)
                    ? (event.timestampMs - pending.downMs) : 0
                return [
                    ResolvedGesture(
                        key: event.key,
                        keys: [event.key],
                        modifiers: event.modifiers,
                        kind: .doubleTap,
                        source: event.source,
                        resolvedAtMs: event.timestampMs,
                        latencyMs: latency,
                        deviceVid: event.deviceVid,
                        devicePid: event.devicePid,
                        deviceName: event.deviceName
                    )
                ]
            } else if pending.modifiers != event.modifiers {
                // Modifier mismatch: flush prior pending tap as singleTap (if permitted) and start fresh.
                pendingSingleTaps.removeValue(forKey: trackKey)
                if pending.mask.contains(.singleTap) {
                    let latency = (pending.upMs >= pending.downMs) ? (pending.upMs - pending.downMs) : 0
                    emitted.append(
                        ResolvedGesture(
                            key: pending.key,
                            keys: [pending.key],
                            modifiers: pending.modifiers,
                            kind: .singleTap,
                            source: pending.source,
                            resolvedAtMs: event.timestampMs,
                            latencyMs: latency,
                            deviceVid: pending.deviceVid,
                            devicePid: pending.devicePid,
                            deviceName: pending.deviceName
                        )
                    )
                }
            }
        }

        let press = ActivePress(
            trackKey: trackKey,
            key: event.key,
            source: event.source,
            modifiers: event.modifiers,
            downMs: event.timestampMs,
            mask: mask,
            deviceVid: event.deviceVid,
            devicePid: event.devicePid,
            deviceName: event.deviceName
        )
        activePresses[trackKey] = press

        // Check 3-key chord (`<= 60 ms` across participating `.chord`-capable pressed keys from same device).
        if mask.contains(.chord) {
            chordOrder.removeAll { existingTrackKey in
                guard let existing = activePresses[existingTrackKey],
                    !existing.consumedByChord,
                    !existing.consumedByHold,
                    !existing.consumedByDoubleTap,
                    !existing.consumedByImmediateDown
                else {
                    return true
                }
                return event.timestampMs < existing.downMs
                    || (event.timestampMs - existing.downMs) > config.chordWindowMs
            }

            chordOrder.append(trackKey)

            let sameDeviceChord = chordOrder.filter { tk in
                guard let p = activePresses[tk] else { return false }
                return p.deviceVid == event.deviceVid && p.devicePid == event.devicePid
            }
            if sameDeviceChord.count >= config.chordSize {
                let participatingTrackKeys = Array(sameDeviceChord.prefix(config.chordSize))
                let presses = participatingTrackKeys.compactMap { activePresses[$0] }
                if presses.count == config.chordSize,
                    let earliestDown = presses.map(\.downMs).min(),
                    event.timestampMs >= earliestDown,
                    (event.timestampMs - earliestDown) <= config.chordWindowMs
                {
                    let sortedKeys = presses.map(\.key).sorted()
                    var combinedMods = Set<String>()
                    let participatingSet = Set(participatingTrackKeys)
                    for tk in participatingTrackKeys {
                        if var p = activePresses[tk] {
                            p.consumedByChord = true
                            activePresses[tk] = p
                            combinedMods.formUnion(p.modifiers)
                        }
                        pendingSingleTaps.removeValue(forKey: tk)
                    }
                    chordOrder.removeAll { participatingSet.contains($0) }
                    emitted.append(
                        ResolvedGesture(
                            key: sortedKeys.joined(separator: "+"),
                            keys: sortedKeys,
                            modifiers: combinedMods,
                            kind: .chord(keys: sortedKeys),
                            source: event.source,
                            resolvedAtMs: event.timestampMs,
                            latencyMs: event.timestampMs - earliestDown,
                            deviceVid: event.deviceVid,
                            devicePid: event.devicePid,
                            deviceName: event.deviceName
                        )
                    )
                }
            }
        }

        return emitted
    }

    private func handleKeyUp(_ event: UnifiedInputEvent) -> [ResolvedGesture] {
        let trackKey = Self.trackingKey(for: event)
        chordOrder.removeAll { $0 == trackKey }
        guard let press = activePresses.removeValue(forKey: trackKey) else {
            return []
        }

        if press.consumedByChord || press.consumedByHold || press.consumedByDoubleTap
            || press.consumedByImmediateDown
        {
            return []
        }

        let mask = press.mask
        // If `.doubleTap` is enabled, wait up to `280 ms` before resolving `.singleTap`.
        if mask.contains(.doubleTap) {
            pendingSingleTaps[trackKey] = PendingSingleTap(
                key: press.key,
                source: press.source,
                modifiers: press.modifiers,
                downMs: press.downMs,
                upMs: event.timestampMs,
                mask: mask,
                deviceVid: press.deviceVid,
                devicePid: press.devicePid,
                deviceName: press.deviceName
            )
            return []
        }

        // Otherwise emit `.singleTap` immediately if enabled in the capability mask.
        if mask.contains(.singleTap) {
            return [
                ResolvedGesture(
                    key: press.key,
                    keys: [press.key],
                    modifiers: press.modifiers,
                    kind: .singleTap,
                    source: press.source,
                    resolvedAtMs: event.timestampMs,
                    latencyMs: (event.timestampMs >= press.downMs) ? (event.timestampMs - press.downMs) : 0,
                    deviceVid: press.deviceVid,
                    devicePid: press.devicePid,
                    deviceName: press.deviceName
                )
            ]
        }

        return []
    }
}
