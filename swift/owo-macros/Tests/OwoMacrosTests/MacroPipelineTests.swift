import Foundation
import XCTest
@testable import OwoCtlSwift
@testable import OwoMacros

final class MacroPipelineTests: XCTestCase {
    private let shortcut = GlobalShortcutMatch(key: "f16", modifiers: ["cmd"])
    private let uwuVid = HidDeviceInfo.wootingVendorId

    private func makeBindings() -> [MacroBinding] {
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
                id: "uwu_left_speak_tap",
                name: "OwO Speak (Tap)",
                enabled: true,
                trigger: KeybindTrigger(
                    scope: .device,
                    deviceVid: uwuVid,
                    deviceName: "Wooting UwU",
                    key: "z",
                    gesture: .singleTap
                ),
                action: .serviceCall(serviceId: "speak", action: "dictation_toggle", arguments: [:])
            ),
        ]
    }

    private func makePipeline(clock: ManualClock = ManualClock()) -> MacroPipeline {
        MacroPipeline(clock: clock, bindings: makeBindings())
    }

    private func press(
        _ pipeline: MacroPipeline,
        key: String,
        modifiers: Set<String>,
        downMs: UInt64,
        upMs: UInt64,
        source: InputSource = .globalHotkey
    ) throws -> [MacroPipelineEffect] {
        var effects: [MacroPipelineEffect] = []
        effects.append(
            contentsOf: try pipeline.ingest(
                UnifiedInputEvent(source: source, key: key, modifiers: modifiers, phase: .down, timestampMs: downMs),
                startNs: downMs * 1_000_000
            ).effects
        )
        effects.append(
            contentsOf: try pipeline.ingest(
                UnifiedInputEvent(source: source, key: key, modifiers: modifiers, phase: .up, timestampMs: upMs),
                startNs: upMs * 1_000_000
            ).effects
        )
        return effects
    }

    private func swallowUpdates(_ effects: [MacroPipelineEffect]) -> [Set<GlobalShortcutMatch>] {
        effects.compactMap {
            if case .updateSwallowedShortcuts(let set) = $0 { return set }
            return nil
        }
    }

    private func reposts(_ effects: [MacroPipelineEffect]) -> [GlobalShortcutMatch] {
        effects.compactMap {
            if case .repostKeystroke(let shortcut) = $0 { return shortcut }
            return nil
        }
    }

    private func asyncActions(_ effects: [MacroPipelineEffect]) -> [(MacroBinding, GlobalShortcutMatch?)] {
        effects.compactMap {
            if case .executeAsyncAction(let binding, _, let passThrough) = $0 {
                return (binding, passThrough)
            }
            return nil
        }
    }

    func testPauseEmitsEmptySwallowSetAndResumeRestoresBoundShortcut() {
        let pipeline = makePipeline()
        XCTAssertEqual(pipeline.globalSwallowedShortcuts(), [shortcut])

        let paused = pipeline.setPaused(true)
        XCTAssertEqual(swallowUpdates(paused), [[]])
        XCTAssertEqual(pipeline.globalSwallowedShortcuts(), [])

        let resumed = pipeline.setPaused(false)
        XCTAssertEqual(swallowUpdates(resumed), [[shortcut]])
        XCTAssertEqual(pipeline.globalSwallowedShortcuts(), [shortcut])
    }

    func testUnboundCmdOEmitsZeroEffects() throws {
        let pipeline = makePipeline()
        let effects = try press(pipeline, key: "o", modifiers: ["cmd"], downMs: 0, upMs: 40)
        let afterWindow = try pipeline.tick(nowMs: 40 + DEFAULT_DOUBLE_TAP_WINDOW_MS + 1, startNs: 1)
        let combined = effects + afterWindow.effects
        XCTAssertTrue(reposts(combined).isEmpty)
        XCTAssertTrue(asyncActions(combined).isEmpty)
        XCTAssertFalse(combined.contains { if case .dispatchServiceCall = $0 { return true }; return false })
        XCTAssertFalse(combined.contains { if case .emitObservationLog = $0 { return true }; return false })
    }

    func testSingleTapPassThroughExitCodeEmitsExactlyOneRepostOnCompletion() throws {
        let pipeline = makePipeline()
        _ = try press(pipeline, key: "f16", modifiers: ["cmd"], downMs: 0, upMs: 40)
        let waiting = try pipeline.tick(nowMs: 40 + DEFAULT_DOUBLE_TAP_WINDOW_MS, startNs: 1)
        XCTAssertTrue(asyncActions(waiting.effects).isEmpty)
        XCTAssertTrue(reposts(waiting.effects).isEmpty)

        let resolved = try pipeline.tick(nowMs: 40 + DEFAULT_DOUBLE_TAP_WINDOW_MS + 1, startNs: 2)
        let fired = asyncActions(resolved.effects)
        XCTAssertEqual(fired.count, 1)
        XCTAssertEqual(fired.first?.0.id, "user_global_single")
        XCTAssertEqual(fired.first?.1, shortcut)
        XCTAssertTrue(reposts(resolved.effects).isEmpty, "must not repost on tap resolution")

        let completion = pipeline.completeShellAction(
            token: MacroPipelineShellToken(bindingId: "user_global_single", passThrough: shortcut),
            result: .success(MacroPipeline.passThroughExitCode)
        )
        XCTAssertEqual(reposts(completion), [shortcut])
        XCTAssertEqual(completion.count, 1)
    }

    func testDoubleTapPassThroughExitCodeEmitsZeroReposts() throws {
        let pipeline = makePipeline()
        _ = try press(pipeline, key: "f16", modifiers: ["cmd"], downMs: 0, upMs: 40)
        let second = try press(pipeline, key: "f16", modifiers: ["cmd"], downMs: 150, upMs: 190)
        let fired = asyncActions(second)
        XCTAssertEqual(fired.count, 1)
        XCTAssertEqual(fired.first?.0.id, "user_global_double")
        XCTAssertNil(fired.first?.1, "double tap must not carry a pass-through shortcut")

        let completion = pipeline.completeShellAction(
            token: MacroPipelineShellToken(bindingId: "user_global_double", passThrough: fired.first?.1),
            result: .success(MacroPipeline.passThroughExitCode)
        )
        XCTAssertTrue(reposts(completion).isEmpty)
        XCTAssertTrue(reposts(second).isEmpty)
    }

    func testUnboundHoldEmitsExactlyOneRepost() throws {
        let pipeline = makePipeline()
        _ = try pipeline.ingest(
            UnifiedInputEvent(source: .globalHotkey, key: "f16", modifiers: ["cmd"], phase: .down, timestampMs: 0),
            startNs: 0
        )
        let held = try pipeline.tick(nowMs: DEFAULT_HOLD_THRESHOLD_MS, startNs: 1)
        XCTAssertEqual(reposts(held.effects), [shortcut])
        XCTAssertTrue(asyncActions(held.effects).isEmpty)

        _ = try pipeline.ingest(
            UnifiedInputEvent(source: .globalHotkey, key: "f16", modifiers: ["cmd"], phase: .up, timestampMs: 900),
            startNs: 2
        )
        let later = try pipeline.tick(nowMs: 5_000, startNs: 3)
        XCTAssertTrue(reposts(later.effects).isEmpty)
    }

    func testPausedIngestFiresNothing() throws {
        let pipeline = makePipeline()
        _ = pipeline.setPaused(true)
        let effects = try press(pipeline, key: "f16", modifiers: ["cmd"], downMs: 0, upMs: 40)
        let ticked = try pipeline.tick(nowMs: 5_000, startNs: 1)
        XCTAssertTrue(asyncActions(effects + ticked.effects).isEmpty)
        XCTAssertTrue(reposts(effects + ticked.effects).isEmpty)
    }

    func testIdleDeadlineIsNil() {
        let pipeline = makePipeline()
        XCTAssertNil(pipeline.nextDeadlineMs(nowMs: 0))
    }
}
