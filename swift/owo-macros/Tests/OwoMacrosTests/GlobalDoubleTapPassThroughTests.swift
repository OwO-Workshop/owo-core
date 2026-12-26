import Foundation
import XCTest
@testable import OwoCtlSwift
@testable import OwoMacros

private final class PassThroughSink: ControlPlaneSink, @unchecked Sendable {
    let clientId: String? = "cli_pass_through_test"

    func emitObservationLog(_ params: LogEmitParams) throws {}

    func invokeServiceCall(_ params: ServiceCallParams) throws -> [String: JSONValue] {
        ["ok": .bool(true)]
    }
}

private final class RepostSpyExecutor: MacroActionExecutor, @unchecked Sendable {
    private let lock = NSLock()
    private var reposted: [(key: String, modifiers: [String])] = []
    private var shellCommands: [(command: String, args: [String])] = []
    private let shellResult: Result<Int32, Error>

    init(shellResult: Result<Int32, Error> = .success(0)) {
        self.shellResult = shellResult
    }

    func executeShellCommand(
        command: String,
        args: [String],
        cwd: String?,
        completion: @escaping @Sendable (Result<Int32, Error>) -> Void
    ) {
        lock.lock()
        shellCommands.append((command, args))
        lock.unlock()
        completion(shellResult)
    }

    func executeClipboardText(
        text: String,
        autoPaste: Bool,
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        completion(.success(()))
    }

    func executeKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        completion(.success(()))
    }

    func repostKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        lock.lock()
        reposted.append((key, modifiers))
        lock.unlock()
        completion(.success(()))
    }

    func repostedKeys() -> [String] {
        lock.lock()
        defer { lock.unlock() }
        return reposted.map { "\($0.modifiers.sorted().joined(separator: "+"))+\($0.key)" }
    }

    func shellCommandCount() -> Int {
        lock.lock()
        defer { lock.unlock() }
        return shellCommands.count
    }

    func shellScripts() -> [String] {
        lock.lock()
        defer { lock.unlock() }
        return shellCommands.compactMap { $0.args.last }
    }
}

private struct FakeLaunchError: Error {}

private final class LockedSwallowSets: @unchecked Sendable {
    private let lock = NSLock()
    private var sets: [Set<GlobalShortcutMatch>] = []

    func append(_ set: Set<GlobalShortcutMatch>) {
        lock.lock()
        sets.append(set)
        lock.unlock()
    }

    func snapshot() -> [Set<GlobalShortcutMatch>] {
        lock.lock()
        defer { lock.unlock() }
        return sets
    }
}

final class GlobalDoubleTapPassThroughTests: XCTestCase {
    private let doubleTapWindowMs = DEFAULT_DOUBLE_TAP_WINDOW_MS
    private let startTestScript = "echo start"
    private let stopTestScript = "echo stop"

    private func makeUserDoubleTapBindings() -> [MacroBinding] {
        [
            MacroBinding(
                id: "user_global_double",
                name: "User Global Double",
                enabled: true,
                trigger: KeybindTrigger(scope: .global, key: "f16", modifiers: ["cmd"], gesture: .doubleTap),
                action: .shellScript(startTestScript)
            ),
            MacroBinding(
                id: "user_global_single",
                name: "User Global Single",
                enabled: true,
                trigger: KeybindTrigger(scope: .global, key: "f16", modifiers: ["cmd"], gesture: .singleTap),
                action: .shellScript(stopTestScript)
            ),
        ]
    }

    private func makeDispatcher(executor: RepostSpyExecutor) -> MacroDispatcher {
        MacroDispatcher(
            clock: ManualClock(),
            baseBindings: makeUserDoubleTapBindings(),
            sink: PassThroughSink(),
            actionExecutor: executor
        )
    }

    private func press(
        _ dispatcher: MacroDispatcher,
        key: String,
        modifiers: Set<String>,
        downMs: UInt64,
        upMs: UInt64
    ) throws {
        _ = try dispatcher.processInput(
            UnifiedInputEvent(source: .globalHotkey, key: key, modifiers: modifiers, phase: .down, timestampMs: downMs)
        )
        _ = try dispatcher.processInput(
            UnifiedInputEvent(source: .globalHotkey, key: key, modifiers: modifiers, phase: .up, timestampMs: upMs)
        )
    }

    func testSingleTapWithPassThroughExitCodeRepostsExactlyOnceAfterWindow() throws {
        let executor = RepostSpyExecutor(shellResult: .success(MacroDispatcher.passThroughExitCode))
        let dispatcher = makeDispatcher(executor: executor)

        try press(dispatcher, key: "f16", modifiers: ["cmd"], downMs: 0, upMs: 40)
        _ = try dispatcher.tick(atMs: 40 + doubleTapWindowMs)
        XCTAssertEqual(executor.shellCommandCount(), 0, "must wait the whole double-tap window")
        XCTAssertEqual(executor.repostedKeys(), [])

        _ = try dispatcher.tick(atMs: 40 + doubleTapWindowMs + 1)
        _ = try dispatcher.tick(atMs: 5_000)
        XCTAssertEqual(executor.shellScripts(), [stopTestScript])
        XCTAssertEqual(executor.repostedKeys(), ["cmd+f16"])
    }

    func testSingleTapWithSuccessExitCodeConsumesKeyAndRepostsNothing() throws {
        let executor = RepostSpyExecutor(shellResult: .success(0))
        let dispatcher = makeDispatcher(executor: executor)

        try press(dispatcher, key: "f16", modifiers: ["cmd"], downMs: 0, upMs: 40)
        _ = try dispatcher.tick(atMs: 5_000)

        XCTAssertEqual(executor.shellScripts(), [stopTestScript])
        XCTAssertEqual(executor.repostedKeys(), [])
    }

    func testSingleTapWhoseScriptCannotLaunchRepostsExactlyOnce() throws {
        let executor = RepostSpyExecutor(shellResult: .failure(FakeLaunchError()))
        let dispatcher = makeDispatcher(executor: executor)

        try press(dispatcher, key: "f16", modifiers: ["cmd"], downMs: 0, upMs: 40)
        _ = try dispatcher.tick(atMs: 5_000)

        XCTAssertEqual(executor.repostedKeys(), ["cmd+f16"])
    }

    func testGlobalSingleTapScriptFailingWithOtherExitCodesKeepsTheKey() throws {
        let executor = RepostSpyExecutor(shellResult: .success(1))
        let dispatcher = makeDispatcher(executor: executor)

        try press(dispatcher, key: "f16", modifiers: ["cmd"], downMs: 0, upMs: 40)
        _ = try dispatcher.tick(atMs: 5_000)

        XCTAssertEqual(executor.shellCommandCount(), 1)
        XCTAssertEqual(executor.repostedKeys(), [], "only the pass-through exit code gives the key back")
    }

    func testDoubleTapRunsDoubleActionOnceEvenWhenItExitsWithPassThroughCode() throws {
        let executor = RepostSpyExecutor(shellResult: .success(MacroDispatcher.passThroughExitCode))
        let dispatcher = makeDispatcher(executor: executor)

        try press(dispatcher, key: "f16", modifiers: ["cmd"], downMs: 0, upMs: 40)
        try press(dispatcher, key: "f16", modifiers: ["cmd"], downMs: 150, upMs: 190)
        _ = try dispatcher.tick(atMs: 5_000)

        XCTAssertEqual(executor.shellScripts(), [startTestScript])
        XCTAssertEqual(executor.repostedKeys(), [])
    }

    func testLongHoldOnUnboundHoldRepostsExactlyOnce() throws {
        let executor = RepostSpyExecutor()
        let dispatcher = makeDispatcher(executor: executor)

        _ = try dispatcher.processInput(
            UnifiedInputEvent(source: .globalHotkey, key: "f16", modifiers: ["cmd"], phase: .down, timestampMs: 0)
        )
        _ = try dispatcher.tick(atMs: DEFAULT_HOLD_THRESHOLD_MS)
        XCTAssertEqual(executor.repostedKeys(), ["cmd+f16"])

        _ = try dispatcher.processInput(
            UnifiedInputEvent(source: .globalHotkey, key: "f16", modifiers: ["cmd"], phase: .down, timestampMs: 700)
        )
        _ = try dispatcher.processInput(
            UnifiedInputEvent(source: .globalHotkey, key: "f16", modifiers: ["cmd"], phase: .up, timestampMs: 900)
        )
        _ = try dispatcher.tick(atMs: 5_000)
        XCTAssertEqual(executor.repostedKeys(), ["cmd+f16"])
        XCTAssertEqual(executor.shellCommandCount(), 0)
    }

    func testPauseStopsSwallowingImmediately() throws {
        let dispatcher = makeDispatcher(executor: RepostSpyExecutor())
        let shortcut = GlobalShortcutMatch(key: "f16", modifiers: ["cmd"])
        let pushedSets = LockedSwallowSets()
        dispatcher.onBindingsChanged = { [weak dispatcher] _ in
            pushedSets.append(dispatcher?.globalSwallowedShortcuts() ?? [])
        }

        dispatcher.setPaused(true)
        XCTAssertEqual(dispatcher.globalSwallowedShortcuts(), [])
        dispatcher.setPaused(true)
        dispatcher.setPaused(false)
        XCTAssertEqual(dispatcher.globalSwallowedShortcuts(), [shortcut])
        XCTAssertEqual(pushedSets.snapshot(), [[], [shortcut]])
    }

    func testUnboundKeysAreNeverSwallowedOrReposted() throws {
        let executor = RepostSpyExecutor()
        let dispatcher = makeDispatcher(executor: executor)
        let tap = CGEventTapHotkeySource(trustChecker: { false }, inputMonitoringChecker: { false })
        tap.updateSwallowedShortcuts(dispatcher.globalSwallowedShortcuts())

        XCTAssertTrue(tap.shouldSwallow(key: "f16", modifiers: ["cmd"]))
        XCTAssertFalse(tap.shouldSwallow(key: "o", modifiers: ["cmd"]), "Cmd+O must NEVER be hijacked")
        XCTAssertFalse(tap.shouldSwallow(key: "o", modifiers: []))

        try press(dispatcher, key: "o", modifiers: ["cmd"], downMs: 0, upMs: 40)
        _ = try dispatcher.tick(atMs: 5_000)
        XCTAssertEqual(executor.repostedKeys(), [])
    }

    // MARK: - Default Bindings & Migration Remove Global ⌘O Hijack (#36)

    func testDefaultFirstRunBindingsNeverHijackCmdO() throws {
        let root = URL(fileURLWithPath: "/private/tmp/owo-no-cmdo-\(UUID().uuidString.prefix(8))", isDirectory: true)
        addTeardownBlock { try? FileManager.default.removeItem(at: root) }
        let vault = MacroVault(directoryURL: root.appendingPathComponent("products/macros", isDirectory: true))

        let seeded = try vault.loadOrSeedDefaultBindings()
        XCTAssertEqual(seeded, MacroDispatcher.defaultWootingUwUBindings())
        XCTAssertFalse(seeded.contains { $0.trigger?.scope == .global && $0.key == "o" && $0.modifiers.contains("cmd") })

        let dispatcher = MacroDispatcher(clock: ManualClock(), baseBindings: seeded, sink: PassThroughSink())
        XCTAssertTrue(dispatcher.globalSwallowedShortcuts().isEmpty, "default install swallows zero global shortcuts")
    }

    func testSchemaTwoVaultMigrationStripsLegacyCmdOCompareHijackAndPreservesUserBindings() throws {
        let root = URL(fileURLWithPath: "/private/tmp/owo-strip-cmdo-\(UUID().uuidString.prefix(8))", isDirectory: true)
        addTeardownBlock { try? FileManager.default.removeItem(at: root) }
        let vault = MacroVault(directoryURL: root.appendingPathComponent("products/macros", isDirectory: true))

        let custom = MacroBinding(
            id: "user-key",
            name: "User Custom",
            key: "f18",
            gesture: .singleTap,
            action: .observeOnly(label: "custom")
        )
        let legacyStart = MacroBinding(
            id: "global_cmd_o_compare_wispr",
            name: "Compare Wispr start (⌘O ×2)",
            trigger: KeybindTrigger(scope: .global, key: "o", modifiers: ["cmd"], gesture: .doubleTap),
            action: .shellScript("echo old")
        )
        let legacyStop = MacroBinding(
            id: "global_cmd_o_compare_wispr_stop",
            name: "Compare Wispr stop (⌘O)",
            trigger: KeybindTrigger(scope: .global, key: "o", modifiers: ["cmd"], gesture: .singleTap),
            action: .shellScript("echo stop")
        )

        try vault.saveBindings([])
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let v2Data = try encoder.encode(MacroVaultDocument(
            schemaVersion: 2,
            bindings: MacroDispatcher.defaultWootingUwUBindings() + [custom, legacyStart, legacyStop]
        ))
        try v2Data.write(to: vault.macrosFileURL)

        let migrated = try vault.loadOrSeedDefaultBindings()
        let expected = MacroDispatcher.defaultWootingUwUBindings() + [custom]
        XCTAssertEqual(migrated, expected)
        XCTAssertFalse(migrated.contains { $0.id.hasPrefix("global_cmd_o_compare_wispr") })

        // Once upgraded to schema 3, a user who explicitly creates a custom binding keeps it untouched.
        let userExplicit = MacroBinding(
            id: "global_cmd_o_compare_wispr",
            name: "Explicit User Choice",
            trigger: KeybindTrigger(scope: .global, key: "f17", modifiers: ["cmd"], gesture: .singleTap),
            action: .observeOnly(label: "explicit")
        )
        try vault.saveBindings([custom, userExplicit])
        XCTAssertEqual(try vault.loadOrSeedDefaultBindings(), [custom, userExplicit])
    }
}
