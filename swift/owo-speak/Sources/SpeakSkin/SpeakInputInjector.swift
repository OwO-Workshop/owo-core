import AppKit
import Foundation
import OwoSpeakCore

/// Result summary emitted by `speak.inject` (`CHARTER.md` §9).
public struct SpeakInjectReport: Sendable, Equatable, Codable {
    public let dispatched: [String]
    public let endClockMs: UInt64
    public let state: String
    public let skin: String
    public let hardMuted: Bool
    public let lastRecordID: String?

    enum CodingKeys: String, CodingKey {
        case dispatched
        case endClockMs = "end_clock_ms"
        case state, skin
        case hardMuted = "hard_muted"
        case lastRecordID = "last_record_id"
    }
}

/// Strictly in-process input & WAV fixture injector for `speak.inject` (`OwO-Workshop/owo-core#2`).
///
/// Routes keyboard chords, pointer clicks/drags/drops (via `SpeakSkinLayout.hitTest`), WAV audio fixtures,
/// hardware keys, and deterministic clock steps (`advance_ms`) directly through `SpeakInteractionCoordinator`
/// so `speak.inject` executes the exact same `LiveHotkeyStateMachine` transitions and explicit UI intents
/// as live hotkeys and AppKit controls, with zero OS-global `CGEvent` synthesis and zero Accessibility TCC escalation.
public final class SpeakInputInjector: @unchecked Sendable {
    public let coordinator: SpeakInteractionCoordinator
    private let controller: SpeakController
    private let skinRegistry: SpeakSkinRegistry
    private let fixtureAudio: FixtureAudioCaptureSource?
    private let manualClock: ManualSpeakClock?
    private let layout: SpeakSkinLayout

    public init(
        coordinator: SpeakInteractionCoordinator,
        skinRegistry: SpeakSkinRegistry,
        fixtureAudio: FixtureAudioCaptureSource? = nil,
        manualClock: ManualSpeakClock? = nil,
        layout: SpeakSkinLayout = SpeakSkinLayout()
    ) {
        self.coordinator = coordinator
        self.controller = coordinator.controller
        self.skinRegistry = skinRegistry
        self.fixtureAudio = fixtureAudio
        self.manualClock = manualClock
        self.layout = layout
    }

    public convenience init(
        controller: SpeakController,
        skinRegistry: SpeakSkinRegistry,
        fixtureAudio: FixtureAudioCaptureSource? = nil,
        manualClock: ManualSpeakClock? = nil,
        layout: SpeakSkinLayout = SpeakSkinLayout()
    ) {
        // Use a no-op scheduler under `ManualSpeakClock` so deterministic tests never spawn live GCD timers.
        let scheduler: any SpeakTimerScheduler = (manualClock != nil || controller.clock is ManualSpeakClock)
            ? NoopSpeakTimerScheduler()
            : DispatchSpeakTimerScheduler()
        let coordinator = SpeakInteractionCoordinator(controller: controller, timerScheduler: scheduler)
        self.init(
            coordinator: coordinator,
            skinRegistry: skinRegistry,
            fixtureAudio: fixtureAudio,
            manualClock: manualClock,
            layout: layout
        )
    }

    public func inject(
        batch: SpeakInjectBatchParams,
        context: CallContext? = nil,
        preflightAudio: (@Sendable () throws -> Void)? = nil
    ) throws -> SpeakInjectReport {
        try batch.validate(expectedSurface: "speak")
        var dispatched: [String] = []
        var lastRecordID: String?

        @discardableResult
        func run(_ interactionEvent: SpeakInteractionEvent, label: String? = nil) throws -> SpeakInteractionSyncResult {
            let res = try coordinator.handleInjectEvent(
                interactionEvent,
                context: context,
                preflightAudio: preflightAudio
            )
            if let recID = res.lastRecordID { lastRecordID = recID }
            if let label {
                dispatched.append(Self.traceLabel(prefix: label, result: res, state: controller.currentState))
            }
            return res
        }

        for event in batch.events {
            switch event {
            case .keyDown(let key, let modifiers):
                let lower = key.lowercased()
                try run(Self.keyDownInteractionEvent(lowerKey: lower, modifiers: modifiers), label: "key_down:\(lower)")

            case .keyUp(let key, let modifiers):
                let lower = key.lowercased()
                if Self.isFnKey(lower) {
                    let mods = Self.modifierFlags(from: modifiers).subtracting(.function)
                    try run(
                        .hotkeyFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: mods),
                        label: "key_up:\(lower)"
                    )
                } else {
                    dispatched.append("key_up:\(lower)")
                }

            case .keyTap(let key, let modifiers, let count):
                let lower = key.lowercased()
                for _ in 0..<count {
                    if Self.isFnKey(lower) {
                        let baseMods = Self.modifierFlags(from: modifiers)
                        let downRes = try run(.hotkeyFlagsChanged(
                            keyCode: LiveHotkeyStateMachine.fnKeyCode,
                            modifiers: baseMods.union(.function)
                        ))
                        let upRes = try run(.hotkeyFlagsChanged(
                            keyCode: LiveHotkeyStateMachine.fnKeyCode,
                            modifiers: baseMods.subtracting(.function)
                        ))
                        let effectiveRes = upRes.command != nil ? upRes : downRes
                        dispatched.append(Self.traceLabel(prefix: "key_tap:\(lower)", result: effectiveRes, state: controller.currentState))
                    } else {
                        try run(Self.keyDownInteractionEvent(lowerKey: lower, modifiers: modifiers), label: "key_tap:\(lower)")
                    }
                }

            case .keyHold(let key, let modifiers, let durationMs):
                // Validate manual clock BEFORE mutating session state so rejected calls leave zero side effects.
                guard manualClock != nil else {
                    throw OwoCtlError.invalidParams("key_hold requires an injectable ManualSpeakClock")
                }
                let lower = key.lowercased()
                if Self.isFnKey(lower) {
                    let mods = Self.modifierFlags(from: modifiers).union(.function)
                    let res = try run(.hotkeyFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: mods))
                    try advanceManualClock(byMs: durationMs, context: context)
                    dispatched.append(Self.traceLabel(prefix: "key_hold:\(lower):\(durationMs)ms", result: res, state: controller.currentState))
                } else {
                    try advanceManualClock(byMs: durationMs, context: context)
                    dispatched.append("key_hold:\(lower):\(durationMs)ms")
                }

            case .text(let value):
                if controller.currentState.isListening {
                    let rec = try controller.stopDictation(overrideText: value)
                    coordinator.syncFromController()
                    lastRecordID = rec.id
                    dispatched.append("text->done:\(rec.id)")
                } else {
                    dispatched.append("text:ignored_not_listening")
                }

            case .pointerClick(let x, let y, let button, let count, let targetId):
                let pt = try resolvePoint(x: x, y: y, targetId: targetId)
                let isPrimary = (button == nil || button == "left")
                for _ in 0..<count {
                    guard let hit = layout.hitTest(x: pt.0, y: pt.1), isPrimary else {
                        dispatched.append("pointer_click:miss")
                        continue
                    }
                    if let uiEvent = uiEventForHitTarget(hit.id) {
                        try run(uiEvent, label: "pointer_click:\(hit.id)")
                    } else {
                        dispatched.append("pointer_click:\(hit.id)")
                    }
                }

            case .pointerDown(let x, let y, _, let targetId):
                let pt = try resolvePoint(x: x, y: y, targetId: targetId)
                let hitID = layout.hitTest(x: pt.0, y: pt.1)?.id ?? "miss"
                dispatched.append("pointer_down:\(hitID)")

            case .pointerMove(let x, let y):
                let hitID = layout.hitTest(x: x, y: y)?.id ?? "miss"
                dispatched.append("pointer_move:\(hitID)")

            case .pointerUp(let x, let y, _):
                let hitID = layout.hitTest(x: x, y: y)?.id ?? "miss"
                dispatched.append("pointer_up:\(hitID)")

            case .pointerHold(let x, let y, let durationMs, _, let targetId):
                let pt = try resolvePoint(x: x, y: y, targetId: targetId)
                let hitID = layout.hitTest(x: pt.0, y: pt.1)?.id ?? "miss"
                try advanceManualClock(byMs: durationMs, context: context)
                if hitID == "cancel_button" {
                    try run(.uiCancel, label: "pointer_hold:cancel_button:\(durationMs)ms")
                } else {
                    dispatched.append("pointer_hold:\(hitID):\(durationMs)ms")
                }

            case .scroll(let x, let y, _, _):
                let hitID = layout.hitTest(x: x, y: y)?.id ?? "miss"
                dispatched.append("scroll:\(hitID)")

            case .dropFiles(let x, let y, let paths, let targetId):
                let pt = try resolvePoint(x: x, y: y, targetId: targetId)
                let hitID = layout.hitTest(x: pt.0, y: pt.1)?.id ?? "miss"
                for path in paths where path.lowercased().hasSuffix(".wav") {
                    try feedAudioFixture(path: path, context: context, preflightAudio: preflightAudio)
                }
                dispatched.append("drop_files:\(hitID):\(paths.count)")

            case .audioFixture(let path):
                let sampleCount = try feedAudioFixture(path: path, context: context, preflightAudio: preflightAudio)
                dispatched.append("audio_fixture:\(sampleCount)samples")

            case .hardwareKey(let keyId, let pressed):
                if keyId == "k1" || keyId == "talk" {
                    if pressed {
                        try run(.uiStartDictation(target: "hw:\(keyId)"), label: "hardware_key:\(keyId):down")
                    } else if controller.currentState.isListening && controller.currentMeeting == nil {
                        try run(.uiStopDictation, label: "hardware_key:\(keyId):up")
                    } else {
                        dispatched.append("hardware_key:\(keyId):up")
                    }
                } else {
                    dispatched.append("hardware_key:\(keyId):\(pressed ? "down" : "up")")
                }

            case .advanceMs(let ms):
                try advanceManualClock(byMs: ms, context: context)
                dispatched.append("advance_ms:\(ms)")
            }
        }

        return SpeakInjectReport(
            dispatched: dispatched,
            endClockMs: controller.clock.nowMs(),
            state: controller.currentState.kindName,
            skin: skinRegistry.currentSkin.id.rawValue,
            hardMuted: controller.hardMute.snapshot.isMuted,
            lastRecordID: lastRecordID
        )
    }

    private func uiEventForHitTarget(_ hitID: String) -> SpeakInteractionEvent? {
        switch hitID {
        case "cancel_button":
            return .uiCancel
        case "status_badge":
            if controller.currentMeeting != nil {
                return .uiStopMeeting
            }
            if controller.currentState.isListening {
                return .uiStopDictation
            }
            if case .transcribing = controller.currentState {
                return nil
            }
            return .uiStartDictation(target: "inject:status_badge")
        default:
            return nil
        }
    }

    private static func isFnKey(_ lowerKey: String) -> Bool {
        lowerKey == "fn" || lowerKey == "talk"
    }

    private static func keyDownInteractionEvent(lowerKey: String, modifiers: [String]) -> SpeakInteractionEvent {
        let baseMods = modifierFlags(from: modifiers)
        if isFnKey(lowerKey) {
            return .hotkeyFlagsChanged(keyCode: LiveHotkeyStateMachine.fnKeyCode, modifiers: baseMods.union(.function))
        }
        return .hotkeyKeyDown(keyCode: keyCode(for: lowerKey), modifiers: baseMods, isRepeat: false)
    }

    private static func modifierFlags(from names: [String]) -> NSEvent.ModifierFlags {
        var flags: NSEvent.ModifierFlags = []
        for raw in names {
            switch raw.lowercased() {
            case "cmd", "meta", "command":
                flags.insert(.command)
            case "shift":
                flags.insert(.shift)
            case "opt", "alt", "option":
                flags.insert(.option)
            case "ctrl", "control":
                flags.insert(.control)
            case "fn", "function":
                flags.insert(.function)
            default:
                break
            }
        }
        return flags
    }

    private static func keyCode(for lowerKey: String) -> UInt16 {
        switch lowerKey {
        case "escape", "esc":
            return LiveHotkeyStateMachine.escKeyCode
        case "d":
            return LiveHotkeyStateMachine.dictationKeyCode
        default:
            return UInt16.max
        }
    }

    private static func traceLabel(prefix: String, result: SpeakInteractionSyncResult, state: SpeakState) -> String {
        if let recID = result.lastRecordID {
            return "\(prefix)->done:\(recID)"
        }
        if result.command != nil {
            return "\(prefix)->\(state.kindName)"
        }
        return prefix
    }

    private func resolvePoint(x: Double, y: Double, targetId: String?) throws -> (Double, Double) {
        if let targetId {
            guard let rect = layout.rect(forTargetID: targetId) else {
                throw OwoCtlError.invalidParams("unknown target_id '\(targetId)'")
            }
            return (rect.centerX, rect.centerY)
        }
        return (x, y)
    }

    private func advanceManualClock(byMs delta: UInt64, context: CallContext?) throws {
        guard let manualClock else {
            throw OwoCtlError.invalidParams("advance_ms requires an injectable ManualSpeakClock")
        }
        manualClock.advance(byMs: delta)
        try coordinator.handleClockAdvanced(context: context)
    }

    @discardableResult
    private func feedAudioFixture(
        path: String,
        context: CallContext?,
        preflightAudio: (@Sendable () throws -> Void)?
    ) throws -> Int {
        guard let fixtureAudio else {
            throw OwoCtlError.invalidParams("audio_fixture requires an injectable FixtureAudioCaptureSource")
        }
        let frame = try WavFixtureLoader.load(fromPath: path)
        if !controller.currentState.isListening {
            _ = try coordinator.handleInjectEvent(
                .uiStartDictation(target: "inject:audio_fixture"),
                context: context,
                preflightAudio: preflightAudio
            )
        }
        fixtureAudio.feed(frame: frame)
        return frame.samples.count
    }
}
