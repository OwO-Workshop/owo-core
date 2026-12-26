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
/// hardware keys, and deterministic clock steps (`advance_ms`) directly through `SpeakController`
/// with zero OS-global `CGEvent` synthesis and zero Accessibility TCC escalation.
public final class SpeakInputInjector: @unchecked Sendable {
    private let controller: SpeakController
    private let skinRegistry: SpeakSkinRegistry
    private let fixtureAudio: FixtureAudioCaptureSource?
    private let manualClock: ManualSpeakClock?
    private let layout: SpeakSkinLayout

    public init(
        controller: SpeakController,
        skinRegistry: SpeakSkinRegistry,
        fixtureAudio: FixtureAudioCaptureSource? = nil,
        manualClock: ManualSpeakClock? = nil,
        layout: SpeakSkinLayout = SpeakSkinLayout()
    ) {
        self.controller = controller
        self.skinRegistry = skinRegistry
        self.fixtureAudio = fixtureAudio
        self.manualClock = manualClock
        self.layout = layout
    }

    public func inject(
        batch: SpeakInjectBatchParams,
        context: CallContext? = nil,
        preflightAudio: (@Sendable () throws -> Void)? = nil
    ) throws -> SpeakInjectReport {
        try batch.validate(expectedSurface: "speak")
        var dispatched: [String] = []
        var lastRecordID: String?

        for event in batch.events {
            switch event {
            case .keyDown(let key, _):
                let lower = key.lowercased()
                if lower == "fn" || lower == "talk" {
                    try preflightAudio?()
                    _ = try controller.startDictation(activeTarget: "inject:key_down", context: context)
                    dispatched.append("key_down:\(lower)->listening")
                } else {
                    dispatched.append("key_down:\(lower)")
                }

            case .keyUp(let key, _):
                let lower = key.lowercased()
                if (lower == "fn" || lower == "talk"), controller.currentState.isListening {
                    let rec = try controller.stopDictation()
                    lastRecordID = rec.id
                    dispatched.append("key_up:\(lower)->done:\(rec.id)")
                } else {
                    dispatched.append("key_up:\(lower)")
                }

            case .keyTap(let key, let modifiers, let count):
                let lower = key.lowercased()
                let lowerModifiers = modifiers.map { $0.lowercased() }
                let hasCmd = lowerModifiers.contains { $0 == "cmd" || $0 == "meta" || $0 == "command" }
                let hasShift = lowerModifiers.contains("shift")
                for _ in 0..<count {
                    if lower == "escape" || lower == "esc" {
                        controller.cancelDictation()
                        dispatched.append("key_tap:escape->idle")
                    } else if (hasCmd && hasShift && lower == "d") || lower == "fn" {
                        if controller.currentState.isListening {
                            let rec = try controller.stopDictation()
                            lastRecordID = rec.id
                            dispatched.append("key_tap:\(lower)->done:\(rec.id)")
                        } else {
                            try preflightAudio?()
                            _ = try controller.startDictation(activeTarget: "inject:key_tap", context: context)
                            dispatched.append("key_tap:\(lower)->listening")
                        }
                    } else {
                        dispatched.append("key_tap:\(lower)")
                    }
                }

            case .keyHold(let key, _, let durationMs):
                let lower = key.lowercased()
                if lower == "fn" || lower == "talk" {
                    try preflightAudio?()
                    _ = try controller.startDictation(activeTarget: "inject:key_hold", context: context)
                    try advanceManualClock(byMs: durationMs, context: context)
                    dispatched.append("key_hold:\(lower):\(durationMs)ms->listening")
                } else {
                    try advanceManualClock(byMs: durationMs, context: context)
                    dispatched.append("key_hold:\(lower):\(durationMs)ms")
                }

            case .text(let value):
                if controller.currentState.isListening {
                    let rec = try controller.stopDictation(overrideText: value)
                    lastRecordID = rec.id
                    dispatched.append("text->done:\(rec.id)")
                } else {
                    dispatched.append("text:ignored_not_listening")
                }

            case .pointerClick(let x, let y, let button, let count, let targetId):
                let pt = try resolvePoint(x: x, y: y, targetId: targetId)
                let isPrimary = (button == nil || button == "left")
                for _ in 0..<count {
                    if let hit = layout.hitTest(x: pt.0, y: pt.1), isPrimary {
                        if hit.id == "cancel_button" {
                            controller.cancelDictation()
                            dispatched.append("pointer_click:cancel_button->idle")
                        } else if hit.id == "status_badge" {
                            if controller.currentState.isListening {
                                let rec = try controller.stopDictation()
                                lastRecordID = rec.id
                                dispatched.append("pointer_click:status_badge->done:\(rec.id)")
                            } else {
                                try preflightAudio?()
                                _ = try controller.startDictation(activeTarget: "inject:status_badge", context: context)
                                dispatched.append("pointer_click:status_badge->listening")
                            }
                        } else {
                            dispatched.append("pointer_click:\(hit.id)")
                        }
                    } else {
                        dispatched.append("pointer_click:miss")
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
                    controller.cancelDictation()
                    dispatched.append("pointer_hold:cancel_button:\(durationMs)ms->idle")
                } else {
                    dispatched.append("pointer_hold:\(hitID):\(durationMs)ms")
                }

            case .scroll(let x, let y, _, _):
                let hitID = layout.hitTest(x: x, y: y)?.id ?? "miss"
                dispatched.append("scroll:\(hitID)")

            case .dropFiles(let x, let y, let paths, let targetId):
                let pt = try resolvePoint(x: x, y: y, targetId: targetId)
                let hitID = layout.hitTest(x: pt.0, y: pt.1)?.id ?? "miss"
                // Dropping a WAV file onto the pill feeds it into the fixture pipeline.
                for path in paths where path.lowercased().hasSuffix(".wav") {
                    try feedAudioFixture(path: path, context: context)
                }
                dispatched.append("drop_files:\(hitID):\(paths.count)")

            case .audioFixture(let path):
                let sampleCount = try feedAudioFixture(path: path, context: context)
                dispatched.append("audio_fixture:\(sampleCount)samples")

            case .hardwareKey(let keyId, let pressed):
                if keyId == "k1" || keyId == "talk" {
                    if pressed {
                        try preflightAudio?()
                        _ = try controller.startDictation(activeTarget: "hw:\(keyId)", context: context)
                        dispatched.append("hardware_key:\(keyId):down->listening")
                    } else if controller.currentState.isListening {
                        let rec = try controller.stopDictation()
                        lastRecordID = rec.id
                        dispatched.append("hardware_key:\(keyId):up->done:\(rec.id)")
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
        try controller.tick(context: context)
    }

    @discardableResult
    private func feedAudioFixture(path: String, context: CallContext?) throws -> Int {
        guard let fixtureAudio else {
            throw OwoCtlError.invalidParams("audio_fixture requires an injectable FixtureAudioCaptureSource")
        }
        let frame = try WavFixtureLoader.load(fromPath: path)
        if !controller.currentState.isListening {
            _ = try controller.startDictation(activeTarget: "inject:audio_fixture", context: context)
        }
        fixtureAudio.feed(frame: frame)
        return frame.samples.count
    }
}
