import AppKit
import Darwin
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
import SpeakCameraContract
@testable import SpeakSkin
import XCTest

/// Pure in-memory `SpeakStudioBackend` fake for deterministic unit testing with zero
/// `SpeakServiceDispatcher`, `SpeakVault`, `NSWindow`, or Unix socket dependencies.
@MainActor
final class FakeSpeakStudioBackend: SpeakStudioBackend {
    struct SettingCall: Equatable {
        let key: String
        let value: JSONValue
        let expectedRev: UInt64?
    }

    struct BiomeCall: Equatable {
        let biome: String
        let entries: [ConfigSetEntry]
        let expectedRev: UInt64?
    }

    struct DeleteCall: Equatable {
        let action: String
        let id: String
    }

    struct PermissionCall: Equatable {
        let target: SpeakSetupTarget
        let mode: SpeakPermissionMode
    }

    var currentSnapshot: SpeakStudioDaemonSnapshot
    var onSnapshot: (@MainActor (SpeakStudioDaemonSnapshot) -> Void)?

    var refreshLiveStatusCount = 0
    var fetchVaultCount = 0
    var deleteCalls: [DeleteCall] = []
    var addedSnippets: [(trigger: String, expansion: String)] = []
    var uiEvents: [SpeakInteractionEvent] = []
    var settingCalls: [SettingCall] = []
    var biomeCalls: [BiomeCall] = []
    var overlayCalls: [Bool] = []
    var permissionCalls: [PermissionCall] = []
    var copiedStrings: [String] = []
    var revealVaultCount = 0

    var copyToClipboardResult = true
    var dictationsResult: Result<[SpeakRecord], Error> = .success([])
    var meetingsResult: Result<[SpeakRecord], Error> = .success([])
    var snippetsResult: Result<[SpeakSnippetRecord], Error> = .success([])

    var fetchVaultHandler: (@MainActor () async -> SpeakStudioVaultRefreshResult)?
    var deleteHandler: (@MainActor (String, String) async throws -> Bool)?
    var addSnippetHandler: (@MainActor (String, String) async throws -> SpeakSnippetRecord)?
    var settingHandler: (@MainActor (String, JSONValue, UInt64?) async throws -> SpeakStudioSettingUpdateResult)?
    var biomeHandler: (@MainActor (String, [ConfigSetEntry], UInt64?) async throws -> SpeakStudioSettingUpdateResult)?
    var overlayHandler: (@MainActor (Bool) async throws -> Void)?
    var permissionHandler: (@MainActor (SpeakSetupTarget, SpeakPermissionMode) async throws -> Void)?
    var liveStatusHandler: (@MainActor (FakeSpeakStudioBackend) -> SpeakStudioLiveStatus)?

    init(initialSnapshot: SpeakStudioDaemonSnapshot = SpeakStudioDaemonSnapshot()) {
        self.currentSnapshot = initialSnapshot
    }

    func push(_ mutate: (inout SpeakStudioDaemonSnapshot) -> Void) {
        var next = currentSnapshot
        mutate(&next)
        currentSnapshot = next
        onSnapshot?(next)
    }

    func syncSnapshot(_ snapshot: SpeakStudioDaemonSnapshot) {
        currentSnapshot = snapshot
    }

    func currentLiveStatus() -> SpeakStudioLiveStatus {
        refreshLiveStatusCount += 1
        if let liveStatusHandler {
            return liveStatusHandler(self)
        }
        return SpeakStudioLiveStatus(
            permissions: currentSnapshot.permissions,
            cameraExtensionStatus: currentSnapshot.cameraExtensionStatus,
            isSyncedToOwod: currentSnapshot.isSyncedToOwod,
            appliedConfigRev: currentSnapshot.appliedConfigRev
        )
    }

    func fetchVaultLists() async -> SpeakStudioVaultRefreshResult {
        fetchVaultCount += 1
        if let fetchVaultHandler {
            return await fetchVaultHandler()
        }
        return SpeakStudioVaultRefreshResult(
            dictations: dictationsResult,
            meetings: meetingsResult,
            snippets: snippetsResult
        )
    }

    func deleteVaultItem(action: String, id: String) async throws -> Bool {
        deleteCalls.append(DeleteCall(action: action, id: id))
        if let deleteHandler {
            return try await deleteHandler(action, id)
        }
        switch action {
        case "dictation_delete":
            if case .success(var list) = dictationsResult {
                let before = list.count
                list.removeAll { $0.id == id }
                dictationsResult = .success(list)
                return list.count < before
            }
        case "meeting_delete":
            if case .success(var list) = meetingsResult {
                let before = list.count
                list.removeAll { $0.id == id }
                meetingsResult = .success(list)
                return list.count < before
            }
        case "snippet_delete":
            if case .success(var list) = snippetsResult {
                let before = list.count
                list.removeAll { $0.id == id }
                snippetsResult = .success(list)
                return list.count < before
            }
        default:
            break
        }
        return false
    }

    func addSnippet(trigger: String, expansion: String) async throws -> SpeakSnippetRecord {
        addedSnippets.append((trigger: trigger, expansion: expansion))
        if let addSnippetHandler {
            return try await addSnippetHandler(trigger, expansion)
        }
        let ts = Int64(1_700_000_000_000 + addedSnippets.count)
        let rec = SpeakSnippetRecord(
            id: "snip-\(addedSnippets.count)",
            trigger: trigger,
            expansion: expansion,
            created_at_ms: ts,
            updated_at_ms: ts
        )
        if case .success(var list) = snippetsResult {
            list.append(rec)
            snippetsResult = .success(list)
        }
        return rec
    }

    func sendUIEvent(_ event: SpeakInteractionEvent) {
        uiEvents.append(event)
    }

    func updateSetting(
        key: String,
        value: JSONValue,
        expectedRev: UInt64?
    ) async throws -> SpeakStudioSettingUpdateResult {
        settingCalls.append(SettingCall(key: key, value: value, expectedRev: expectedRev))
        if let settingHandler {
            return try await settingHandler(key, value, expectedRev)
        }
        if currentSnapshot.isSyncedToOwod {
            return SpeakStudioSettingUpdateResult(savedConfigRev: currentSnapshot.appliedConfigRev + 1)
        }
        let updated = try currentSnapshot.config.updatingSpeakSetting(key: key, value: value, markStandaloneDirty: true)
        let minimalOnly = updated.nativeMinimalOnly || SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly
        let registry = SpeakSkinRegistry(
            skinGuard: SpeakSkinGuard(runtimeNativeMinimalOnly: minimalOnly, environment: [:])
        )
        let skin = registry.applyConfig(updated, catalog: .shared)
        let nextTheme = SpeakStudioThemeState(from: skin)
        return SpeakStudioSettingUpdateResult(
            savedConfigRev: nil,
            appliedConfig: updated,
            appliedTheme: nextTheme,
            appliedNativeMinimalOnlyEnforced: registry.isNativeMinimalOnlyEnforced
        )
    }

    func updateDisplayBiome(
        _ biome: String,
        entries: [ConfigSetEntry],
        expectedRev: UInt64?
    ) async throws -> SpeakStudioSettingUpdateResult {
        biomeCalls.append(BiomeCall(biome: biome, entries: entries, expectedRev: expectedRev))
        if let biomeHandler {
            return try await biomeHandler(biome, entries, expectedRev)
        }
        if currentSnapshot.isSyncedToOwod {
            return SpeakStudioSettingUpdateResult(savedConfigRev: currentSnapshot.appliedConfigRev + 1)
        }
        let updated = try currentSnapshot.config.updatingDisplayBiome(biome, catalog: .shared)
        let minimalOnly = currentSnapshot.isNativeMinimalOnlyEnforced || updated.nativeMinimalOnly
        let registry = SpeakSkinRegistry(
            skinGuard: SpeakSkinGuard(runtimeNativeMinimalOnly: minimalOnly, environment: [:])
        )
        let skin = registry.applyConfig(updated, catalog: .shared)
        let nextTheme = SpeakStudioThemeState(from: skin)
        return SpeakStudioSettingUpdateResult(
            savedConfigRev: nil,
            appliedConfig: updated,
            appliedTheme: nextTheme,
            appliedNativeMinimalOnlyEnforced: registry.isNativeMinimalOnlyEnforced
        )
    }

    func setCameraOverlay(_ enabled: Bool) async throws {
        overlayCalls.append(enabled)
        if let overlayHandler {
            try await overlayHandler(enabled)
            return
        }
        if !currentSnapshot.isSyncedToOwod {
            let updated = try currentSnapshot.config.updatingSpeakSetting(
                key: "speak.camera_overlay",
                value: .bool(enabled),
                markStandaloneDirty: true
            )
            push { $0.config = updated }
        }
    }

    func requestPermission(_ target: SpeakSetupTarget, mode: SpeakPermissionMode) async throws {
        permissionCalls.append(PermissionCall(target: target, mode: mode))
        if let permissionHandler {
            try await permissionHandler(target, mode)
        }
    }

    func copyToClipboard(_ text: String) -> Bool {
        copiedStrings.append(text)
        return copyToClipboardResult
    }

    func revealVault() {
        revealVaultCount += 1
    }
}

final class SpeakStudioArchitectureTests: XCTestCase {
    private func packageRoot() -> URL {
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent() // SpeakSkinTests
            .deletingLastPathComponent() // Tests
            .deletingLastPathComponent() // owo-speak
    }

    private func makeTempDir(_ prefix: String) throws -> URL {
        let dir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: dir.path)
        return dir
    }

    /// Strips Swift `//` line comments and nested `/* ... */` block comments while accurately lexing
    /// regular strings, multiline strings, raw strings (`#"..."#`, `#"""..."""#`), and nested string
    /// interpolations (`"\( ... )"`, `\#( ... )`). Fails closed if unterminated state reaches EOF.
    private static func stripSwiftComments(_ source: String) throws -> String {
        enum Mode {
            case code(parenDepth: Int, isInterpolation: Bool)
            case string(hashes: Int, multiline: Bool)
        }

        let chars = Array(source)
        let count = chars.count
        var out: [Character] = []
        out.reserveCapacity(count)
        var stack: [Mode] = [.code(parenDepth: 0, isInterpolation: false)]
        var blockDepth = 0
        var i = 0

        func countHashes(from idx: Int) -> Int {
            var n = 0
            while idx + n < count, chars[idx + n] == "#" { n += 1 }
            return n
        }

        func matchesHashes(from idx: Int, expected: Int) -> Bool {
            guard idx + expected <= count else { return false }
            for k in 0..<expected where chars[idx + k] != "#" { return false }
            return true
        }

        func isTripleQuote(at idx: Int) -> Bool {
            idx + 2 < count && chars[idx] == "\"" && chars[idx + 1] == "\"" && chars[idx + 2] == "\""
        }

        while i < count {
            if blockDepth > 0 {
                if i + 1 < count, chars[i] == "/", chars[i + 1] == "*" {
                    blockDepth += 1
                    i += 2
                } else if i + 1 < count, chars[i] == "*", chars[i + 1] == "/" {
                    blockDepth -= 1
                    i += 2
                } else {
                    if chars[i] == "\n" { out.append("\n") }
                    i += 1
                }
                continue
            }

            switch stack[stack.count - 1] {
            case .code(let parenDepth, let isInterpolation):
                if i + 1 < count, chars[i] == "/", chars[i + 1] == "/" {
                    i += 2
                    while i < count, chars[i] != "\n" { i += 1 }
                    continue
                }
                if i + 1 < count, chars[i] == "/", chars[i + 1] == "*" {
                    blockDepth = 1
                    i += 2
                    continue
                }
                if chars[i] == "#" {
                    let hashes = countHashes(from: i)
                    let qIdx = i + hashes
                    if qIdx < count, chars[qIdx] == "\"" {
                        if isTripleQuote(at: qIdx) {
                            for k in i..<(qIdx + 3) { out.append(chars[k]) }
                            stack.append(.string(hashes: hashes, multiline: true))
                            i = qIdx + 3
                        } else {
                            for k in i...qIdx { out.append(chars[k]) }
                            stack.append(.string(hashes: hashes, multiline: false))
                            i = qIdx + 1
                        }
                        continue
                    }
                }
                if chars[i] == "\"" {
                    if isTripleQuote(at: i) {
                        out.append(contentsOf: [chars[i], chars[i + 1], chars[i + 2]])
                        stack.append(.string(hashes: 0, multiline: true))
                        i += 3
                    } else {
                        out.append(chars[i])
                        stack.append(.string(hashes: 0, multiline: false))
                        i += 1
                    }
                    continue
                }
                if isInterpolation {
                    if chars[i] == "(" {
                        stack[stack.count - 1] = .code(parenDepth: parenDepth + 1, isInterpolation: true)
                    } else if chars[i] == ")" {
                        out.append(chars[i])
                        i += 1
                        if parenDepth == 0 {
                            stack.removeLast()
                        } else {
                            stack[stack.count - 1] = .code(parenDepth: parenDepth - 1, isInterpolation: true)
                        }
                        continue
                    }
                }
                out.append(chars[i])
                i += 1

            case .string(let hashes, let multiline):
                // Escape sequence in Swift string: `\` followed by exact `hashes` `#` characters.
                if chars[i] == "\\", matchesHashes(from: i + 1, expected: hashes) {
                    let afterHashes = i + 1 + hashes
                    if afterHashes < count, chars[afterHashes] == "(" {
                        for k in i...afterHashes { out.append(chars[k]) }
                        stack.append(.code(parenDepth: 0, isInterpolation: true))
                        i = afterHashes + 1
                        continue
                    }
                    if afterHashes < count {
                        for k in i...afterHashes { out.append(chars[k]) }
                        i = afterHashes + 1
                        continue
                    }
                }
                if multiline {
                    if isTripleQuote(at: i), matchesHashes(from: i + 3, expected: hashes) {
                        for k in i..<(i + 3 + hashes) { out.append(chars[k]) }
                        stack.removeLast()
                        i += 3 + hashes
                        continue
                    }
                } else {
                    if chars[i] == "\"", matchesHashes(from: i + 1, expected: hashes) {
                        for k in i..<(i + 1 + hashes) { out.append(chars[k]) }
                        stack.removeLast()
                        i += 1 + hashes
                        continue
                    }
                }
                out.append(chars[i])
                i += 1
            }
        }

        guard blockDepth == 0, stack.count == 1 else {
            throw OwoCtlError.invalidParams("stripSwiftComments ended in unbalanced lexer state (blockDepth=\(blockDepth), stackDepth=\(stack.count))")
        }
        return String(out)
    }

    private func swiftFilesRecursively(inRelativeDir relPath: String) throws -> [(relPath: String, name: String, code: String)] {
        let dir = packageRoot().appendingPathComponent(relPath, isDirectory: true)
        guard let enumerator = FileManager.default.enumerator(
            at: dir,
            includingPropertiesForKeys: [.isRegularFileKey]
        ) else {
            throw OwoCtlError.invalidParams("failed to enumerate \(dir.path)")
        }
        var urls: [URL] = []
        for case let url as URL in enumerator where url.pathExtension == "swift" {
            urls.append(url)
        }
        urls.sort { $0.path < $1.path }
        let basePath = dir.path.hasSuffix("/") ? dir.path : (dir.path + "/")
        return try urls.map { url in
            let raw = try String(contentsOf: url, encoding: .utf8)
            let stripped = try Self.stripSwiftComments(raw)
            let relative = url.path.hasPrefix(basePath) ? String(url.path.dropFirst(basePath.count)) : url.lastPathComponent
            return (relative, url.lastPathComponent, stripped)
        }
    }

    // MARK: - Lexer Unit Tests for Comment Stripper

    func testStripSwiftCommentsLexerHandlesRawStringsInterpolationsAndNestedBlocks() throws {
        // Raw string containing quote + `/*` must NOT hide subsequent live code.
        let rawBypass = """
        let a = #"hi "/*""#
        dispatcher.applyLocalUserSetting(key: "speak.auto_paste", value: .bool(true))
        let b = #"*/""#
        """
        let strippedRaw = try Self.stripSwiftComments(rawBypass)
        XCTAssertTrue(strippedRaw.contains("dispatcher.applyLocalUserSetting"))

        // Trailing backslash in raw string (`#"path\"#`) must not swallow closing quote.
        let trailingBackslash = """
        let p = #"path\\"# // trailing comment
        let ok = true
        """
        let strippedTrailing = try Self.stripSwiftComments(trailingBackslash)
        XCTAssertFalse(strippedTrailing.contains("trailing comment"))
        XCTAssertTrue(strippedTrailing.contains("let ok = true"))

        // Raw multiline string `#""" ... """#` containing `"""` must stay inside string.
        let rawMultiline = """
        let doc = #\"\"\"
        contains \"\"\" and /* not a comment
        \"\"\"#
        let after = "ok"
        """
        let strippedMulti = try Self.stripSwiftComments(rawMultiline)
        XCTAssertTrue(strippedMulti.contains("let after = \"ok\""))

        // String interpolation with quotes and `/*` must not expose `/*` as a comment.
        let interpBypass = """
        let s = "\\(flag ? "/*" : "ok")"
        dispatcher.applyGlobalDisplayBiome("cyber-arcade")
        let end = "\\("*/")"
        """
        let strippedInterp = try Self.stripSwiftComments(interpBypass)
        XCTAssertTrue(strippedInterp.contains("dispatcher.applyGlobalDisplayBiome"))

        // Nested block comments strip cleanly.
        let nestedBlock = """
        let before = 1 /* outer /* inner SpeakStudioViewModel */ still comment */ let after = 2
        """
        let strippedNested = try Self.stripSwiftComments(nestedBlock)
        XCTAssertFalse(strippedNested.contains("SpeakStudioViewModel"))
        XCTAssertTrue(strippedNested.contains("let before = 1"))
        XCTAssertTrue(strippedNested.contains("let after = 2"))

        // Unbalanced comment fails closed.
        XCTAssertThrowsError(try Self.stripSwiftComments("let x = 1 /* unterminated"))
    }

    // MARK: - Static Comment-Stripped Architecture Ratchet

    func testSpeakStudioCommentStrippedSourceRatchet() throws {
        let skinFiles = try swiftFilesRecursively(inRelativeDir: "Sources/SpeakSkin")
        let appFiles = try swiftFilesRecursively(inRelativeDir: "Sources/OwoSpeakApp")
        let coreFiles = try swiftFilesRecursively(inRelativeDir: "Sources/OwoSpeakCore")
        XCTAssertFalse(skinFiles.isEmpty)
        XCTAssertFalse(appFiles.isEmpty)
        XCTAssertFalse(coreFiles.isEmpty)

        var violations: [String] = []

        // 1. Deleted legacy types, manual signature hash, and plaintext lastCopiedText retention across all targets.
        let globallyForbidden = [
            "SpeakStudioViewModel",
            "computeContentSignature",
            "lastRenderedRecordSignature",
            "SpeakStudioCaptureSnapshot",
            "lastCopiedText",
        ]
        for file in skinFiles + appFiles {
            for token in globallyForbidden where file.code.contains(token) {
                violations.append("\(file.relPath): contains forbidden symbol '\(token)'")
            }
        }

        // 2. Every file in Sources/OwoSpeakApp must route Studio edits strictly through SpeakStudioBackend
        //    and never bypass it to mutate SpeakServiceDispatcher or vault directly.
        let appForbidden = [
            "applyLocalUserSetting",
            "applyGlobalDisplayBiome",
            "onUpdateSetting",
            "onUpdateDisplayBiome",
            "dispatchRequest",
            "applyRuntimeConfig",
            "writeSpeakConfig",
            "writeGlobalConfig",
            ".vault.",
        ]
        for file in appFiles {
            for token in appForbidden where file.code.contains(token) {
                violations.append("OwoSpeakApp/\(file.relPath): bypasses SpeakStudioBackend via '\(token)'")
            }
        }
        let mainEntry = try XCTUnwrap(appFiles.first(where: { $0.relPath == "main.swift" }))
        for required in ["SpeakStudioControlBackend.live", "SpeakStudioStore"] where !mainEntry.code.contains(required) {
            violations.append("OwoSpeakApp/main.swift: missing required Studio seam '\(required)'")
        }

        // 3. SpeakStudioStore.swift must stay decoupled from concrete Control plane / daemon / backend types.
        let storeFile = try XCTUnwrap(skinFiles.first(where: { $0.relPath == "SpeakStudioStore.swift" }))
        for forbidden in [
            "SpeakServiceDispatcher",
            "OwodProductLink",
            "SpeakUIActions",
            "SpeakVault",
            "SpeakController",
            "SpeakStudioControlBackend",
        ] where storeFile.code.contains(forbidden) {
            violations.append("SpeakStudioStore.swift: couples directly to '\(forbidden)' instead of SpeakStudioBackend")
        }

        // 4. SpeakStudioWindowController must be a thin render-state adapter with zero domain/backend/host leaks.
        let windowCtrl = try XCTUnwrap(skinFiles.first(where: { $0.relPath == "SpeakStudioWindowController.swift" }))
        for forbidden in [
            "BiomeCatalog",
            "SpeakDisplayPolicy",
            "SpeakUIActions",
            "SpeakServiceDispatcher",
            "SpeakStudioControlBackend",
            "OwodProductLink",
            "SpeakVault",
            "SpeakController",
            "SpeakPermissions",
            "NSPasteboard",
            "NSWorkspace",
            "currentSnapshot",
            "currentUIState",
            "copiedResetGeneration",
        ] where windowCtrl.code.contains(forbidden) {
            violations.append("SpeakStudioWindowController.swift: leaks domain/backend detail '\(forbidden)'")
        }

        // 5. SpeakOffscreenRenderer must render Studio strictly from SpeakStudioRenderState with zero domain drift.
        let offscreen = try XCTUnwrap(skinFiles.first(where: { $0.relPath == "SpeakOffscreenRenderer.swift" }))
        for forbidden in [
            "BiomeCatalog",
            "SpeakDisplayPolicy",
            "SpeakRuntimeConfig",
            "SpeakPermissionsSnapshot",
            "CameraExtensionStatus",
            "(\"Mic\",",
        ] where offscreen.code.contains(forbidden) {
            violations.append("SpeakOffscreenRenderer.swift: drifts from SpeakStudioRenderState via '\(forbidden)'")
        }
        for required in [
            "renderStudioPanelPrimitives(\n        layout: SpeakStudioLayout,\n        renderState: SpeakStudioRenderState",
            "renderStudioPanelPNGBytes(\n        renderState: SpeakStudioRenderState",
        ] where !offscreen.code.contains(required) {
            violations.append("SpeakOffscreenRenderer.swift: missing strict SpeakStudioRenderState signature '\(required)'")
        }

        // 6. SpeakUIActions.swift must not keep orphaned duplicate Studio vault helpers.
        let uiActions = try XCTUnwrap(skinFiles.first(where: { $0.relPath == "SpeakUIActions.swift" }))
        for forbidden in [
            "func list<",
            "func delete(",
            "func addSnippet(",
            "var vaultDirectory",
        ] where uiActions.code.contains(forbidden) {
            violations.append("SpeakUIActions.swift: retains orphaned Studio helper '\(forbidden)'")
        }

        // 7. OwoSpeakCore remains 100% AppKit-free recursively.
        for file in coreFiles where file.code.contains("import AppKit") {
            violations.append("OwoSpeakCore/\(file.relPath): must not import AppKit")
        }

        XCTAssertTrue(
            violations.isEmpty,
            "Speak Studio architectural ratchet violations:\n" + violations.joined(separator: "\n")
        )
    }

    // MARK: - Lost-Reply Contract & Control-Plane Setting Mutations

    @MainActor
    func testConnectedSettingRejectionTimeoutAndAuthoritativeSnapshotSync() async {
        let initialConfig = SpeakRuntimeConfig(
            displayBiome: "minimal",
            displayColorScheme: "slate-dark",
            panelPosition: "bottom",
            autoPaste: true,
            catalog: .shared
        )
        let backend = FakeSpeakStudioBackend(initialSnapshot: SpeakStudioDaemonSnapshot(
            config: initialConfig,
            theme: SpeakStudioThemeState(from: NativeMinimalSkin(palette: .slateDark)),
            isNativeMinimalOnlyEnforced: false,
            isSyncedToOwod: true,
            appliedConfigRev: 4,
            permissions: SpeakPermissionsSnapshot(micGranted: true, speechGranted: true, accessibilityTrusted: true, cameraGranted: true)
        ))
        let store = SpeakStudioStore(backend: backend, catalogProvider: { .shared }, copiedFeedbackDurationNs: nil)
        XCTAssertTrue(store.renderState.settingsTab.autoPaste)
        XCTAssertEqual(store.appliedConfigRev, 4)
        XCTAssertNil(store.savedConfigRev)

        // (a) Rejected connected write (CONFLICT) preserves LKG, surfaces error banner, zero retries.
        backend.settingHandler = { _, _, _ in
            throw OwoCtlError.remoteError(ErrorObject(code: .conflict, message: "stale expected_rev"))
        }
        let rejected = await store.updateSetting(key: "speak.auto_paste", value: .bool(false), expectedRev: 4)
        XCTAssertFalse(rejected)
        XCTAssertEqual(
            backend.settingCalls,
            [FakeSpeakStudioBackend.SettingCall(key: "speak.auto_paste", value: .bool(false), expectedRev: 4)]
        )
        XCTAssertTrue(store.renderState.settingsTab.autoPaste, "Rejected write must preserve LKG autoPaste")
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .error)
        XCTAssertTrue(store.renderState.chrome.headerFeedbackText.contains("stale expected_rev"))
        XCTAssertNil(store.savedConfigRev)
        XCTAssertFalse(store.hasPendingConfigApply)

        // (b) Timed-out / lost-reply write preserves LKG, surfaces error banner, zero retries and zero optimistic mutation.
        backend.settingHandler = { _, _, _ in
            throw OwoCtlError.ioError(context: "config.set", code: ETIMEDOUT, message: "reply timed out")
        }
        let timedOut = await store.updateSetting(key: "speak.auto_paste", value: .bool(false))
        XCTAssertFalse(timedOut)
        XCTAssertEqual(backend.settingCalls.count, 2, "Lost-reply write must never auto-retry")
        XCTAssertNil(backend.settingCalls.last?.expectedRev)
        XCTAssertTrue(store.renderState.settingsTab.autoPaste, "Timed-out write must preserve LKG autoPaste")
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .error)
        XCTAssertTrue(store.renderState.chrome.headerFeedbackText.contains("reply timed out"))

        // (c) Accepted connected write waits for authoritative config.changed snapshot (no optimistic local mutation).
        backend.settingHandler = { _, _, _ in
            SpeakStudioSettingUpdateResult(savedConfigRev: 5, appliedConfig: nil, appliedTheme: nil)
        }
        let accepted = await store.updateSetting(key: "speak.auto_paste", value: .bool(false))
        XCTAssertTrue(accepted)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .none)
        XCTAssertTrue(store.renderState.settingsTab.autoPaste, "Connected mode must wait for daemon snapshot")
        XCTAssertEqual(store.savedConfigRev, 5)
        XCTAssertTrue(store.hasPendingConfigApply)

        // (d) Authoritative snapshot confirms rev 5 -> updates render state and clears pending state.
        let committedConfig = SpeakRuntimeConfig(
            displayBiome: "minimal",
            displayColorScheme: "slate-dark",
            panelPosition: "bottom",
            autoPaste: false,
            catalog: .shared
        )
        backend.push {
            $0.config = committedConfig
            $0.appliedConfigRev = 5
        }
        XCTAssertFalse(store.renderState.settingsTab.autoPaste)
        XCTAssertEqual(store.appliedConfigRev, 5)
        XCTAssertNil(store.savedConfigRev)
        XCTAssertFalse(store.hasPendingConfigApply)

        // (e) Invalid keys/values fail closed BEFORE invoking backend.
        let callsBeforeInvalid = backend.settingCalls.count
        let badKey = await store.updateSetting(key: "display.biome", value: .string("cyber-arcade"))
        XCTAssertFalse(badKey)
        XCTAssertEqual(backend.settingCalls.count, callsBeforeInvalid)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .error)

        let badSkin = await store.updateSetting(key: "speak.skin", value: .string("pixel-biome"))
        XCTAssertFalse(badSkin)
        XCTAssertEqual(backend.settingCalls.count, callsBeforeInvalid)
    }

    // MARK: - Display Biome Clamping (NATIVE_MINIMAL_ONLY) & Lost-Reply Contract

    @MainActor
    func testDisplayBiomeClampingAndConnectedLostReplyContract() async {
        let initialConfig = SpeakRuntimeConfig(
            skinOverride: "native-minimal",
            displayBiome: "minimal",
            displayColorScheme: "nord-clean",
            catalog: .shared
        )
        let backend = FakeSpeakStudioBackend(initialSnapshot: SpeakStudioDaemonSnapshot(
            config: initialConfig,
            theme: SpeakStudioThemeState(from: NativeMinimalSkin(palette: .nordClean)),
            isNativeMinimalOnlyEnforced: false,
            isSyncedToOwod: true,
            appliedConfigRev: 2
        ))
        let store = SpeakStudioStore(backend: backend, catalogProvider: { .shared }, copiedFeedbackDurationNs: nil)

        if !SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly {
            XCTAssertEqual(store.renderState.settingsTab.availableThemeOptions.count, 15)
            XCTAssertEqual(store.renderState.settingsTab.activeThemeSlug, "nord-clean")
            XCTAssertEqual(store.renderState.settingsTab.activeThemeLabel, "Nord Clean")

            backend.biomeHandler = { _, _, _ in
                throw OwoCtlError.ioError(context: "config.set", code: ETIMEDOUT, message: "biome timeout")
            }
            let failed = await store.updateDisplayBiome("cyber-arcade")
            XCTAssertFalse(failed)
            XCTAssertEqual(backend.biomeCalls.count, 1)
            XCTAssertEqual(backend.biomeCalls[0].entries, [
                ConfigSetEntry(key: "display.biome", value: .string("cyber-arcade")),
                ConfigSetEntry(key: "speak.skin", value: .string("auto")),
            ])
            XCTAssertEqual(store.renderState.settingsTab.activeThemeSlug, "nord-clean")
            XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .error)
            XCTAssertTrue(store.renderState.chrome.headerFeedbackText.contains("biome timeout"))

            backend.biomeHandler = { _, _, _ in
                SpeakStudioSettingUpdateResult(savedConfigRev: 3)
            }
            let ok = await store.updateDisplayBiome("cyber-arcade")
            XCTAssertTrue(ok)
            XCTAssertEqual(store.renderState.settingsTab.activeThemeSlug, "nord-clean")
            XCTAssertTrue(store.hasPendingConfigApply)

            backend.push {
                $0.config = SpeakRuntimeConfig(
                    displayBiome: "cyber-arcade",
                    displayColorScheme: "nord-clean",
                    catalog: .shared
                )
                $0.theme = SpeakStudioThemeState(from: PixelBiomeSkin(biome: .cyberArcade))
                $0.appliedConfigRev = 3
            }
            XCTAssertEqual(store.renderState.settingsTab.activeThemeSlug, "cyber-arcade")
            XCTAssertEqual(store.renderState.settingsTab.activeThemeLabel, "Cyber Arcade")
            XCTAssertFalse(store.hasPendingConfigApply)
        }

        // Enforcing NATIVE_MINIMAL_ONLY restricts theme options to Biome #1 schemes and blocks pixel writes before backend.
        backend.push {
            $0.config = SpeakRuntimeConfig(
                displayBiome: "cyber-arcade",
                displayColorScheme: "nord-clean",
                nativeMinimalOnly: true,
                catalog: .shared
            )
            $0.theme = SpeakStudioThemeState(from: NativeMinimalSkin(palette: .nordClean))
            $0.isNativeMinimalOnlyEnforced = true
        }
        XCTAssertEqual(
            store.renderState.settingsTab.availableThemeOptions.map(\.slug),
            BiomeCatalog.canonicalColorSchemeIDs
        )
        XCTAssertEqual(store.renderState.settingsTab.activeThemeSlug, "nord-clean")
        XCTAssertEqual(store.renderState.settingsTab.activeThemeLabel, "Nord Clean")

        let callsBeforePixel = backend.biomeCalls.count
        let blockedPixel = await store.updateDisplayBiome("cyber-arcade")
        XCTAssertFalse(blockedPixel)
        XCTAssertEqual(backend.biomeCalls.count, callsBeforePixel)

        let invalidBiome = await store.updateDisplayBiome("does-not-exist")
        XCTAssertFalse(invalidBiome)
        XCTAssertEqual(backend.biomeCalls.count, callsBeforePixel)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .error)

        backend.biomeHandler = { _, _, _ in SpeakStudioSettingUpdateResult(savedConfigRev: 4) }
        let minimalOk = await store.updateDisplayBiome("paper-light")
        XCTAssertTrue(minimalOk)
        XCTAssertEqual(backend.biomeCalls.last?.entries, [
            ConfigSetEntry(key: "display.biome", value: .string("minimal")),
            ConfigSetEntry(key: "display.color_scheme", value: .string("paper-light")),
        ])

        // Custom color scheme appends read-only "Custom Scheme" option (isSelectable == false).
        backend.push {
            $0.config = SpeakRuntimeConfig(
                displayBiome: "minimal",
                displayColorScheme: BiomeCatalog.customColorSchemeID,
                catalog: .shared
            )
        }
        XCTAssertEqual(store.renderState.settingsTab.activeThemeSlug, BiomeCatalog.customColorSchemeID)
        XCTAssertTrue(store.renderState.settingsTab.availableThemeOptions.contains(where: {
            $0.slug == BiomeCatalog.customColorSchemeID
                && $0.displayName == "Custom Scheme"
                && $0.isSelected
                && !$0.isSelectable
        }))
    }

    // MARK: - Control Backend Fail-Closed Discipline (Never Falls Back to Standalone When Connected)

    @MainActor
    func testControlBackendFailsClosedWhenConnectedAndNeverFallsBackToStandalone() async {
        var standaloneSettingCalls = 0
        var standaloneBiomeCalls = 0
        var standaloneServiceCalls = 0
        let syncedSnapshot = SpeakStudioDaemonSnapshot(
            config: .defaultConfig,
            theme: .defaultMinimal,
            isSyncedToOwod: true,
            appliedConfigRev: 9
        )

        // 1. Default unconfigured control backend fails closed without dialing live host owod.sock.
        let unconfigured = SpeakStudioControlBackend(initialSnapshot: syncedSnapshot)
        let unconfiguredStore = SpeakStudioStore(backend: unconfigured, catalogProvider: { .shared }, copiedFeedbackDurationNs: nil)
        let unconfiguredOk = await unconfiguredStore.updateSetting(key: "speak.auto_paste", value: .bool(false))
        XCTAssertFalse(unconfiguredOk)
        XCTAssertTrue(unconfiguredStore.renderState.settingsTab.autoPaste)
        XCTAssertEqual(unconfiguredStore.renderState.chrome.headerFeedbackTone, .error)

        // 2. Connected timeout/disconnect MUST NOT invoke standalone setting, biome, or service fallbacks.
        let backend = SpeakStudioControlBackend(
            initialSnapshot: syncedSnapshot,
            configSet: { _, _ in
                throw OwoCtlError.ioError(context: "config.set", code: ETIMEDOUT, message: "lost reply")
            },
            serviceCall: { action, _ in
                throw OwoCtlError.ioError(context: action, code: ENOTCONN, message: "owod disconnected")
            },
            standaloneServiceCall: { _, _ in
                standaloneServiceCalls += 1
                return ["deleted": .bool(true)]
            },
            standaloneUpdateSetting: { _, _ in
                standaloneSettingCalls += 1
                return SpeakStudioSettingUpdateResult(appliedConfig: .defaultConfig)
            },
            standaloneUpdateDisplayBiome: { _ in
                standaloneBiomeCalls += 1
                return SpeakStudioSettingUpdateResult(appliedConfig: .defaultConfig)
            }
        )
        let store = SpeakStudioStore(backend: backend, catalogProvider: { .shared }, copiedFeedbackDurationNs: nil)
        let sOk = await store.updateSetting(key: "speak.auto_paste", value: .bool(false))
        let bOk = await store.updateDisplayBiome("nord-clean")
        let dOk = await store.deleteDictation(id: "d-1")
        let snip = await store.addSnippet(trigger: "hi", expansion: "hello")
        let oOk = await store.setOverlay(true)
        let pOk = await store.requestSetup(.microphone)

        XCTAssertFalse(sOk)
        XCTAssertFalse(bOk)
        XCTAssertFalse(dOk)
        XCTAssertNil(snip)
        XCTAssertFalse(oOk)
        XCTAssertFalse(pOk)
        XCTAssertEqual(standaloneSettingCalls, 0)
        XCTAssertEqual(standaloneBiomeCalls, 0)
        XCTAssertEqual(standaloneServiceCalls, 0)
        XCTAssertTrue(store.renderState.settingsTab.autoPaste)
        XCTAssertEqual(store.renderState.settingsTab.activeThemeSlug, "slate-dark")
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .error)
    }

    // MARK: - Live Production Control Backend & OwodProductLink Disconnected Fail-Closed Test

    @MainActor
    func testLiveBackendStandaloneLifecycleAndDisconnectedConfigSetFailClosed() async throws {
        let tmp = try makeTempDir("owo-live-backend")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let missingSock = tmp.appendingPathComponent("missing-owod.sock").path
        let vaultRoot = tmp.appendingPathComponent("vault", isDirectory: true)
        let lkgURL = vaultRoot.appendingPathComponent("lkg-config.json")

        let link = try OwodProductLink.assemble(
            options: try SpeakCLIOptions.parse(["owo-speak", "--headless", "--fixture-audio"]),
            socketPath: missingSock,
            vaultRoot: vaultRoot,
            lkgConfigURL: lkgURL,
            keyStore: InMemoryKeyStore(),
            environment: ["OWO_HOME": tmp.path]
        )
        defer { link.close() }

        XCTAssertTrue(link.isStandalone)
        XCTAssertEqual(link.currentAppliedConfigRev, 0)
        // setConfigAsUIClient fails closed with ENOTCONN when disconnected.
        XCTAssertThrowsError(try link.setConfigAsUIClient(entries: [
            ConfigSetEntry(key: "speak.auto_paste", value: .bool(false)),
        ])) { error in
            guard case OwoCtlError.ioError(_, let code, _) = error else {
                XCTFail("expected ENOTCONN ioError, got \(error)")
                return
            }
            XCTAssertEqual(code, ENOTCONN)
        }

        let liveBackend = SpeakStudioControlBackend.live(
            stack: link,
            permissions: nil,
            cameraExtension: StaticCameraExtensionPort(snapshot: CameraExtensionSnapshot(extensionStatus: .notInstalled)),
            fallbackTccAdapter: FakeTccOsAdapter(microphone: .granted, speech: .granted, camera: .granted)
        )
        let store = SpeakStudioStore(backend: liveBackend, catalogProvider: { .shared }, copiedFeedbackDurationNs: nil)
        XCTAssertFalse(store.isSyncedToOwod)
        XCTAssertTrue(store.renderState.settingsTab.autoPaste)

        // Standalone edits execute off @MainActor through SpeakStudioControlBackend.live and persist LKG.
        let settingOk = await store.updateSetting(key: "speak.auto_paste", value: .bool(false))
        XCTAssertTrue(settingOk)
        XCTAssertFalse(store.renderState.settingsTab.autoPaste)
        let savedLKG = try XCTUnwrap(SpeakRuntimeConfig.loadLKG(from: lkgURL))
        XCTAssertFalse(savedLKG.autoPaste)

        // Standalone snippet CRUD runs cleanly through SpeakStudioControlBackend.live.
        let added = await store.addSnippet(trigger: "live", expansion: "expanded")
        let addedUnwrapped = try XCTUnwrap(added)
        XCTAssertEqual(store.renderState.snippetsTab.rows.map(\.id), [addedUnwrapped.id])
        let deleted = await store.deleteSnippet(id: addedUnwrapped.id)
        XCTAssertTrue(deleted)
        XCTAssertTrue(store.renderState.snippetsTab.rows.isEmpty)

        // Simulate connected-mode disconnect race: store believes it is synced while link is standalone ->
        // delete/snippet/setting/overlay MUST fail closed with ENOTCONN and NEVER fall back to local vault/LKG.
        try link.controller.vault.writeRecord(SpeakRecord(id: "guard-d1", kind: .dictation, text: "keep me", createdAtMs: 1_700_000_000_000, durationMs: 500))
        store.applyConnection(isSyncedToOwod: true)
        let raceDelete = await store.deleteDictation(id: "guard-d1")
        let raceSetting = await store.updateSetting(key: "speak.auto_paste", value: .bool(true))
        let raceOverlay = await store.setOverlay(true)
        XCTAssertFalse(raceDelete)
        XCTAssertFalse(raceSetting)
        XCTAssertFalse(raceOverlay)
        XCTAssertEqual(try link.controller.vault.listRecords(kind: .dictation).map(\.id), ["guard-d1"], "Connected disconnect race must not mutate local vault")
        XCTAssertFalse(link.dispatcher.latestConfig.autoPaste, "Connected disconnect race must not mutate local config")
        XCTAssertFalse(link.dispatcher.latestConfig.cameraOverlay, "Connected disconnect race must not mutate local camera overlay")
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .error)
    }

    // MARK: - Review Catch Regressions (PendingCommand Serialization, Snapshot Unity, Rev Ordering, Error Provenance, Timer, Truncation)

    @MainActor
    func testPendingCommandRemainsHeldThroughPostDeleteRefreshVault() async {
        let backend = FakeSpeakStudioBackend(initialSnapshot: SpeakStudioDaemonSnapshot(
            dictations: [SpeakRecord(id: "d-1", kind: .dictation, text: "Item", createdAtMs: 1_700_000_000_000, durationMs: 500)]
        ))
        backend.dictationsResult = .success([
            SpeakRecord(id: "d-1", kind: .dictation, text: "Item", createdAtMs: 1_700_000_000_000, durationMs: 500),
        ])

        var resumeRefresh: CheckedContinuation<SpeakStudioVaultRefreshResult, Never>?
        let refreshEntered = expectation(description: "post-delete refreshVault suspended")
        backend.fetchVaultHandler = {
            await withCheckedContinuation { cont in
                resumeRefresh = cont
                refreshEntered.fulfill()
            }
        }

        let store = SpeakStudioStore(backend: backend, catalogProvider: { .shared }, copiedFeedbackDurationNs: nil)
        store.submitDeleteDictation(id: "d-1")
        await fulfillment(of: [refreshEntered], timeout: 2.0)

        // While post-delete refreshVault is still suspended, pendingCommand MUST remain held and reject concurrent writes.
        XCTAssertNotNil(store.pendingCommand)
        let concurrentOk = await store.updateSetting(key: "speak.auto_paste", value: .bool(false))
        XCTAssertFalse(concurrentOk)
        XCTAssertTrue(backend.settingCalls.isEmpty)
        XCTAssertTrue(store.renderState.chrome.headerFeedbackText.contains("Wait for the current Studio action"))

        resumeRefresh?.resume(returning: SpeakStudioVaultRefreshResult(
            dictations: .success([]),
            meetings: .success([]),
            snippets: .success([])
        ))
        await store.waitForPendingCommand()
        XCTAssertNil(store.pendingCommand)
        XCTAssertTrue(store.renderState.dictationsTab.rows.isEmpty)
    }

    @MainActor
    func testApplyAndBackendPushStaySingleSourceOfTruthWithoutTornNotifications() {
        let backend = FakeSpeakStudioBackend(initialSnapshot: SpeakStudioDaemonSnapshot(
            speakState: .idle,
            config: .defaultConfig,
            isSyncedToOwod: false,
            appliedConfigRev: 1
        ))
        let store = SpeakStudioStore(backend: backend, catalogProvider: { .shared }, copiedFeedbackDurationNs: nil)

        // 1. store.apply(state: .listening) followed by backend.push { $0.speakState = .idle } must NOT drop the idle push.
        store.apply(state: .listening(rmsBands: [0.4], elapsedMs: 1_000, activeTarget: "test"), activeMeeting: nil)
        XCTAssertTrue(store.renderState.chrome.isDictating)
        backend.push { $0.speakState = .idle }
        XCTAssertFalse(store.renderState.chrome.isDictating)
        XCTAssertEqual(store.currentSnapshot.speakState, .idle)

        // 2. store.apply(config:..., isSyncedToOwod: true, appliedConfigRev: 10) emits exactly ONE consistent notification.
        var notifications: [(autoPaste: Bool, rev: UInt64)] = []
        store.onRenderStateChanged = { [weak store] next in
            guard let store else { return }
            notifications.append((next.settingsTab.autoPaste, store.appliedConfigRev))
        }
        let nextCfg = SpeakRuntimeConfig(autoPaste: false, catalog: .shared)
        store.apply(config: nextCfg, isNativeMinimalOnlyEnforced: false, isSyncedToOwod: true, appliedConfigRev: 10)
        XCTAssertEqual(notifications.count, 1)
        XCTAssertEqual(notifications[0].autoPaste, false)
        XCTAssertEqual(notifications[0].rev, 10)

        // 3. Non-rendered rev tick alone must NOT trigger a redundant renderState change on Settings tab.
        let prevCount = notifications.count
        store.apply(config: nextCfg, isNativeMinimalOnlyEnforced: false, isSyncedToOwod: true, appliedConfigRev: 11)
        XCTAssertEqual(notifications.count, prevCount, "Pure appliedConfigRev increment with unchanged visuals must not rebuild Settings UI")
        XCTAssertEqual(store.appliedConfigRev, 11)
    }

    func testRefreshRuntimeConfigBeforeCallbacksAdvancesRevBeforeOnConfigApplied() throws {
        let tmp = try makeTempDir("owo-rev-order")
        defer { try? FileManager.default.removeItem(at: tmp) }
        let vault = try SpeakVault(rootDirectory: tmp.appendingPathComponent("vault"), encrypt: false, keyStore: InMemoryKeyStore())
        let clock = ManualSpeakClock(initialMs: 1_000)
        let controller = SpeakController(
            vault: vault,
            hardMute: HardMuteCoordinator(broker: StandaloneHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig()),
            audioSource: FixtureAudioCaptureSource(),
            asrEngine: FixtureASREngine(),
            clock: clock
        )
        let registry = SpeakSkinRegistry(initialSkin: "native-minimal")
        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: registry,
            injector: SpeakInputInjector(controller: controller, skinRegistry: registry),
            lkgConfigURL: tmp.appendingPathComponent("lkg.json")
        )
        SpeakTestPlanes.bind(dispatcher, SpeakFakeControlPlane(
            standalone: false,
            onFetch: { SpeakRuntimeConfig(autoPaste: false, catalog: .shared) }
        ))

        final class RevProbe: @unchecked Sendable {
            private let lock = NSLock()
            private var rev: UInt64 = 4
            private var observed: UInt64 = 0
            func setRev(_ next: UInt64) { lock.withLock { rev = next } }
            func capture() { lock.withLock { observed = rev } }
            var observedRev: UInt64 { lock.withLock { observed } }
        }
        let probe = RevProbe()
        dispatcher.onConfigApplied = { _ in
            probe.capture()
        }
        _ = try dispatcher.refreshRuntimeConfig {
            probe.setRev(5)
        }
        XCTAssertEqual(probe.observedRev, 5, "appliedConfigRev must advance strictly before onConfigApplied fires")
    }

    @MainActor
    func testInFlightVaultRefreshDoesNotClobberActionOrStateErrorBanners() async {
        let backend = FakeSpeakStudioBackend()
        var resumeRefresh: CheckedContinuation<SpeakStudioVaultRefreshResult, Never>?
        let refreshStarted = expectation(description: "tab switch vault refresh started")
        backend.fetchVaultHandler = {
            await withCheckedContinuation { cont in
                resumeRefresh = cont
                refreshStarted.fulfill()
            }
        }

        let store = SpeakStudioStore(backend: backend, catalogProvider: { .shared }, copiedFeedbackDurationNs: nil)
        store.selectTab(.snippets)
        await fulfillment(of: [refreshStarted], timeout: 2.0)

        // Trigger a user validation error while background refreshVault() is still in flight.
        let invalid = await store.addSnippet(trigger: "   ", expansion: "ignored")
        XCTAssertNil(invalid)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .error)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackText, "Trigger cannot be empty.")

        // Background refreshVault() succeeds cleanly -> MUST NOT erase the active action error banner!
        resumeRefresh?.resume(returning: SpeakStudioVaultRefreshResult(
            dictations: .success([]),
            meetings: .success([]),
            snippets: .success([])
        ))
        await Task.yield()
        await Task.yield()
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .error)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackText, "Trigger cannot be empty.")
    }

    @MainActor
    func testCopiedFeedbackAutoClearTimerAndGenerationCancellation() async {
        let backend = FakeSpeakStudioBackend(initialSnapshot: SpeakStudioDaemonSnapshot(
            dictations: [
                SpeakRecord(id: "d-1", kind: .dictation, text: "First", createdAtMs: 1_700_000_001_000, durationMs: 500),
                SpeakRecord(id: "d-2", kind: .dictation, text: "Second", createdAtMs: 1_700_000_002_000, durationMs: 500),
            ]
        ))
        let store = SpeakStudioStore(backend: backend, catalogProvider: { .shared }, copiedFeedbackDurationNs: 80_000_000)

        XCTAssertTrue(store.copyDictation(id: "d-1"))
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .ok)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackText, "Copied")

        // Re-copy halfway through -> cancels generation 1 timer so badge stays alive past original deadline.
        try? await Task.sleep(nanoseconds: 45_000_000)
        XCTAssertTrue(store.copyDictation(id: "d-2"))
        try? await Task.sleep(nanoseconds: 50_000_000)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .ok, "Generation 1 timer must not clear generation 2 copied badge")

        // After generation 2 deadline expires, copied feedback clears automatically.
        try? await Task.sleep(nanoseconds: 60_000_000)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .none)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackText, "")
    }

    // MARK: - Vault Reveal, Permissions Rows, Header Error/Copied Banners, and Vault CRUD

    @MainActor
    func testVaultRevealPermissionsRowsHeaderFeedbackAndVaultCRUD() async {
        let initialPerms = SpeakPermissionsSnapshot(
            microphone: .denied,
            speech: .notDetermined,
            accessibility: .granted,
            camera: .granted
        )
        let backend = FakeSpeakStudioBackend(initialSnapshot: SpeakStudioDaemonSnapshot(
            config: .defaultConfig,
            theme: SpeakStudioThemeState(from: NativeMinimalSkin(palette: .slateDark)),
            permissions: initialPerms,
            cameraExtensionStatus: .notInstalled,
            vaultDisplayPath: "~/.owo/products/speak"
        ))
        backend.dictationsResult = .success([
            SpeakRecord(id: "d-1", kind: .dictation, text: "Alpha", createdAtMs: 1_700_000_001_000, durationMs: 1_000),
            SpeakRecord(id: "d-2", kind: .dictation, text: "Beta", createdAtMs: 1_700_000_005_000, durationMs: 2_000),
        ])
        backend.meetingsResult = .failure(OwoCtlError.invalidParams("meeting vault locked"))
        backend.snippetsResult = .success([
            SpeakSnippetRecord(id: "s-1", trigger: "sig", expansion: "Best regards", created_at_ms: 1_700_000_002_000, updated_at_ms: 1_700_000_002_000),
        ])

        let store = SpeakStudioStore(backend: backend, catalogProvider: { .shared }, copiedFeedbackDurationNs: nil)

        XCTAssertEqual(store.renderState.settingsTab.vaultRow.displayPath, "~/.owo/products/speak")
        XCTAssertEqual(store.renderState.settingsTab.vaultRow.actionTitle, "Reveal")
        store.revealVault()
        XCTAssertEqual(backend.revealVaultCount, 1)

        let rows = store.renderState.settingsTab.permissionRows
        XCTAssertEqual(rows.map(\.title), [
            "Virtual Camera",
            "Camera",
            "Microphone",
            "Speech Recognition",
            "Accessibility",
        ])
        XCTAssertEqual(rows[0].status, "Not Installed")
        XCTAssertEqual(rows[0].actionTitle, "Enable")
        XCTAssertEqual(rows[1].status, "Allowed")
        XCTAssertNil(rows[1].actionTitle)
        XCTAssertEqual(rows[2].status, "Off")
        XCTAssertEqual(rows[2].actionTitle, "Settings")
        XCTAssertEqual(rows[3].status, "Not requested")
        XCTAssertEqual(rows[3].actionTitle, "Allow")
        XCTAssertEqual(rows[4].status, "Allowed")
        XCTAssertNil(rows[4].actionTitle)
        XCTAssertTrue(store.renderState.settingsTab.scrollToPermissionsOnOpen)

        let setupOk = await store.requestSetup(.microphone)
        XCTAssertTrue(setupOk)
        XCTAssertEqual(backend.permissionCalls, [FakeSpeakStudioBackend.PermissionCall(target: .microphone, mode: .auto)])
        XCTAssertEqual(backend.refreshLiveStatusCount, 1)

        await store.refreshVault()
        XCTAssertEqual(store.renderState.dictationsTab.rows.map(\.id), ["d-2", "d-1"])
        XCTAssertEqual(store.renderState.snippetsTab.rows.map(\.id), ["s-1"])
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .error)
        XCTAssertTrue(store.renderState.chrome.headerFeedbackText.contains("Meetings"))

        XCTAssertTrue(store.copyDictation(id: "d-2"))
        XCTAssertEqual(backend.copiedStrings.last, "Beta")
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .ok)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackText, "Copied")

        backend.push { $0.theme = SpeakStudioThemeState(from: PixelBiomeSkin(biome: .cyberArcade)) }
        XCTAssertEqual(store.renderState.chrome.headerFeedbackText, "COPIED")

        store.clearCopiedFeedback()
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .none)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackText, "")

        backend.copyToClipboardResult = false
        XCTAssertFalse(store.copySnippet(id: "s-1"))
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .error)
        XCTAssertTrue(store.renderState.chrome.headerFeedbackText.contains("Clipboard"))

        let emptyResult = await store.addSnippet(trigger: "   ", expansion: "ignored")
        XCTAssertNil(emptyResult)
        XCTAssertTrue(backend.addedSnippets.isEmpty)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .error)

        store.apply(state: .error(code: .permissionDenied, plainMessage: "Allow Microphone"), activeMeeting: nil)
        store.selectTab(.settings)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .error)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackText, "Allow Microphone")
        store.apply(state: .idle, activeMeeting: nil)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .none)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackText, "")
    }

    // MARK: - AppKit WindowController vs SpeakOffscreenRenderer Structural Parity

    @MainActor
    func testAppKitAndOffscreenRendererStructuralParity() async throws {
        let perms = SpeakPermissionsSnapshot(
            microphone: .denied,
            speech: .notDetermined,
            accessibility: .granted,
            camera: .granted
        )
        let config = SpeakRuntimeConfig(
            displayBiome: "cyber-arcade",
            displayColorScheme: "nord-clean",
            encrypt: true,
            computeUnits: CoreMLANEASREngine.ComputeMode.cpuAndGPU.rawValue,
            nativeMinimalOnly: true,
            panelPosition: "top",
            autoPaste: false,
            cameraOverlay: true,
            catalog: .shared
        )
        let backend = FakeSpeakStudioBackend(initialSnapshot: SpeakStudioDaemonSnapshot(
            speakState: .idle,
            dictations: [
                SpeakRecord(id: "d-1", kind: .dictation, text: "Parity dictation line", createdAtMs: 1_700_000_005_000, durationMs: 1_400),
            ],
            meetings: [
                SpeakRecord(id: "m-1", kind: .meeting, text: "Parity meeting line", createdAtMs: 1_700_000_009_000, durationMs: 90_000),
            ],
            snippets: [
                SpeakSnippetRecord(id: "s-1", trigger: "addr", expansion: "123 Parity Way", created_at_ms: 1_700_000_003_000, updated_at_ms: 1_700_000_003_000),
            ],
            config: config,
            theme: SpeakStudioThemeState(from: NativeMinimalSkin(palette: .nordClean)),
            isNativeMinimalOnlyEnforced: true,
            isSyncedToOwod: true,
            appliedConfigRev: 7,
            permissions: perms,
            cameraExtensionStatus: .notInstalled,
            vaultDisplayPath: "~/ParityVault/speak"
        ))

        let store = SpeakStudioStore(backend: backend, catalogProvider: { .shared }, copiedFeedbackDurationNs: nil)
        let controller = SpeakStudioWindowController(store: store)
        let root = try XCTUnwrap(controller.windowContentView)

        func collectViews<V: NSView>(_ type: V.Type, in view: NSView) -> [V] {
            var out: [V] = []
            if let v = view as? V { out.append(v) }
            for sub in view.subviews { out.append(contentsOf: collectViews(type, in: sub)) }
            return out
        }

        func collectAppKitTexts(in view: NSView) -> [String] {
            var out: [String] = []
            if let field = view as? NSTextField {
                let s = field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
                if !s.isEmpty { out.append(s) }
            } else if let popup = view as? NSPopUpButton {
                if let title = popup.selectedItem?.title, !title.isEmpty {
                    out.append(title)
                }
            } else if let seg = view as? NSSegmentedControl {
                if seg.selectedSegment >= 0, let lbl = seg.label(forSegment: seg.selectedSegment) {
                    out.append(lbl)
                }
            } else if let btn = view as? NSButton {
                let s = btn.title.trimmingCharacters(in: .whitespacesAndNewlines)
                if !s.isEmpty { out.append(s) }
            }
            for sub in view.subviews {
                out.append(contentsOf: collectAppKitTexts(in: sub))
            }
            return out
        }

        func collectOffscreenTexts(_ state: SpeakStudioRenderState) -> [String] {
            SpeakOffscreenRenderer.renderStudioPanelPrimitives(
                layout: SpeakStudioLayout(),
                renderState: state
            ).compactMap { prim in
                if case .text(_, _, _, _, let content, _, _, _, _, _) = prim { return content }
                return nil
            }
        }

        // 1. Settings tab with active long error banner, clamped Nord Clean theme, 3 checkbox states,
        //    5 canonical permissions rows, and Vault reveal row.
        store.selectTab(.settings)
        backend.settingHandler = { _, _, _ in
            throw OwoCtlError.remoteError(ErrorObject(
                code: .conflict,
                message: "parity-err: very long error banner text exceeding one hundred eighty pixels width"
            ))
        }
        _ = await store.updateSetting(key: "speak.auto_paste", value: .bool(true))

        let settingsAppKit = collectAppKitTexts(in: root)
        let settingsOffscreen = collectOffscreenTexts(store.renderState)
        let requiredSettingsTokens = [
            "Speak",
            "Settings",
            "Pin",
            "Pill Position",
            "Top",
            "Auto-Paste",
            "Encrypt Vault (.owoe)",
            "Compute Engine",
            "GPU",
            "Theme",
            "Nord Clean",
            "Camera Overlay",
            "Virtual Camera",
            "Not Installed",
            "Enable",
            "Camera",
            "Allowed",
            "Microphone",
            "Off",
            "Speech Recognition",
            "Not requested",
            "Allow",
            "Accessibility",
            "~/ParityVault/speak",
            "Reveal",
        ]
        for token in requiredSettingsTokens {
            XCTAssertTrue(settingsAppKit.contains(token), "AppKit Settings missing '\(token)' in \(settingsAppKit)")
            XCTAssertTrue(settingsOffscreen.contains(token), "Offscreen Settings missing '\(token)' in \(settingsOffscreen)")
        }
        // Explicitly verify all 3 AppKit checkbox states match settingsTab and offscreen "On"/"Off" labels.
        let checkboxes = collectViews(NSButton.self, in: root).filter { $0.frame.width == 22 && $0.frame.height == 20 }
        XCTAssertEqual(checkboxes.count, 3)
        XCTAssertEqual(checkboxes[0].state, .off, "Auto-Paste checkbox must match false")
        XCTAssertEqual(checkboxes[1].state, .on, "Encrypt checkbox must match true")
        XCTAssertEqual(checkboxes[2].state, .on, "Camera Overlay checkbox must match true")
        XCTAssertEqual(
            store.renderState.settingsTab.settingValueRows.map(\.valueLabel),
            ["Top", "Off", "On", "GPU", "Nord Clean", "On"]
        )
        XCTAssertTrue(settingsOffscreen.contains("On"))

        // Verify headerFeedbackLabel truncates tail cleanly on single line matching SpeakOffscreenRenderer.
        let feedbackField = try XCTUnwrap(collectViews(NSTextField.self, in: root).first(where: { $0.stringValue.contains("parity-err") }))
        XCTAssertEqual(feedbackField.lineBreakMode, .byTruncatingTail)
        XCTAssertEqual(feedbackField.maximumNumberOfLines, 1)
        XCTAssertTrue(settingsOffscreen.contains(where: { $0.contains("parity-err") }))

        // Render long error banner PNG to verify CoreText .right truncation succeeds cleanly.
        let (settingsPNG, settingsLayout, _) = try SpeakOffscreenRenderer.renderStudioPanelPNGBytes(renderState: store.renderState)
        XCTAssertEqual(settingsLayout.width, 660)
        XCTAssertEqual(settingsLayout.height, 462)
        XCTAssertEqual(settingsPNG.prefix(8), Data([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]))

        XCTAssertFalse(settingsOffscreen.contains("Mic"), "Drifted 4-dot 'Mic' bar must not exist in offscreen Settings")
        XCTAssertFalse(settingsOffscreen.contains("Speech"), "Drifted 4-dot 'Speech' bar must not exist in offscreen Settings")

        // 2. Dictations tab with Copied feedback banner -> exact parity.
        store.selectTab(.dictations)
        XCTAssertTrue(store.copyDictation(id: "d-1"))
        let dictAppKit = collectAppKitTexts(in: root)
        let dictOffscreen = collectOffscreenTexts(store.renderState)
        for token in ["Dictations", "Copied", "Parity dictation line", "Copy", "Delete"] {
            XCTAssertTrue(dictAppKit.contains(token), "AppKit Dictations missing '\(token)'")
            XCTAssertTrue(dictOffscreen.contains(token), "Offscreen Dictations missing '\(token)'")
        }

        // 3. Meetings tab while actively recording -> exact parity on Meeting badge + Recording banner.
        store.selectTab(.meetings)
        let mtg = MeetingSession(id: "live-m", title: "Sync", startedAtMs: 1_700_000_000_000)
        store.apply(state: .listening(rmsBands: [0.5], elapsedMs: 125_000, activeTarget: "meeting:Sync"), activeMeeting: mtg)
        let mtgAppKit = collectAppKitTexts(in: root)
        let mtgOffscreen = collectOffscreenTexts(store.renderState)
        for token in ["Meetings", "Meeting 02:05", "Recording 02:05", "End Meeting", "Parity meeting line"] {
            XCTAssertTrue(mtgAppKit.contains(token), "AppKit Meetings missing '\(token)'")
            XCTAssertTrue(mtgOffscreen.contains(token), "Offscreen Meetings missing '\(token)'")
        }

        // 4. Snippets tab -> exact parity on Add bar + snippet rows.
        store.apply(state: .idle, activeMeeting: nil)
        store.selectTab(.snippets)
        let snipAppKit = collectAppKitTexts(in: root)
        let snipOffscreen = collectOffscreenTexts(store.renderState)
        for token in ["Snippets", "Add", "addr", "123 Parity Way", "Copy", "Delete"] {
            XCTAssertTrue(snipAppKit.contains(token), "AppKit Snippets missing '\(token)'")
            XCTAssertTrue(snipOffscreen.contains(token), "Offscreen Snippets missing '\(token)'")
        }
    }

    @MainActor
    func testAppKitSettingsControlsSnapBackToLKGOnRejectedOrTimedOutConnectedWrite() async throws {
        let initialConfig = SpeakRuntimeConfig(
            displayBiome: "minimal",
            displayColorScheme: "nord-clean",
            panelPosition: "bottom",
            autoPaste: true,
            catalog: .shared
        )
        let backend = FakeSpeakStudioBackend(initialSnapshot: SpeakStudioDaemonSnapshot(
            config: initialConfig,
            theme: SpeakStudioThemeState(from: NativeMinimalSkin(palette: .nordClean)),
            isNativeMinimalOnlyEnforced: true,
            isSyncedToOwod: true,
            appliedConfigRev: 10
        ))
        backend.settingHandler = { _, _, _ in
            throw OwoCtlError.ioError(context: "config.set", code: ETIMEDOUT, message: "lost setting reply")
        }
        backend.biomeHandler = { _, _, _ in
            throw OwoCtlError.remoteError(ErrorObject(code: .conflict, message: "biome conflict"))
        }

        let store = SpeakStudioStore(backend: backend, catalogProvider: { .shared }, copiedFeedbackDurationNs: nil)
        store.selectTab(.settings)
        let controller = SpeakStudioWindowController(store: store)
        let root = try XCTUnwrap(controller.windowContentView)

        func collectViews<V: NSView>(_ type: V.Type, in view: NSView) -> [V] {
            var out: [V] = []
            if let v = view as? V { out.append(v) }
            for sub in view.subviews { out.append(contentsOf: collectViews(type, in: sub)) }
            return out
        }

        let checkboxes = collectViews(NSButton.self, in: root).filter { $0.frame.width == 22 && $0.frame.height == 20 }
        let autoPasteBox = try XCTUnwrap(checkboxes.first)
        XCTAssertEqual(autoPasteBox.state, .on)
        autoPasteBox.state = .off
        if let action = autoPasteBox.action {
            _ = autoPasteBox.target?.perform(action, with: autoPasteBox)
        }
        XCTAssertEqual(autoPasteBox.state, .on, "AppKit control must never display optimistic unconfirmed state")
        await store.waitForPendingCommand()
        XCTAssertEqual(autoPasteBox.state, .on)
        XCTAssertTrue(store.renderState.settingsTab.autoPaste)
        XCTAssertEqual(store.renderState.chrome.headerFeedbackTone, .error)
        XCTAssertTrue(store.renderState.chrome.headerFeedbackText.contains("lost setting reply"))

        let popup = try XCTUnwrap(collectViews(NSPopUpButton.self, in: root).first)
        let paperIdx = try XCTUnwrap(popup.itemArray.firstIndex(where: { ($0.representedObject as? String) == "paper-light" }))
        popup.selectItem(at: paperIdx)
        if let action = popup.action {
            _ = popup.target?.perform(action, with: popup)
        }
        XCTAssertEqual(popup.selectedItem?.representedObject as? String, "nord-clean")
        await store.waitForPendingCommand()
        XCTAssertEqual(popup.selectedItem?.representedObject as? String, "nord-clean")
        XCTAssertEqual(store.renderState.settingsTab.activeThemeSlug, "nord-clean")
        XCTAssertTrue(store.renderState.chrome.headerFeedbackText.contains("biome conflict"))
    }
}
