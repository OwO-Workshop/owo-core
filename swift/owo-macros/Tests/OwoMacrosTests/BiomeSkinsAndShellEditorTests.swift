import AppKit
import Darwin
import Foundation
import OwoKit
import XCTest
@testable import OwoCtlSwift
@testable import OwoMacros
@testable import OwoMacrosUI

private final class ThemeTestSink: ControlPlaneSink, @unchecked Sendable {
    let clientId: String? = "cli_theme_shell_test"
    func emitObservationLog(_ params: LogEmitParams) throws {}
    func invokeServiceCall(_ params: ServiceCallParams) throws -> [String: JSONValue] {
        ["ok": .bool(true)]
    }
}

final class BiomeSkinsAndShellEditorTests: XCTestCase {
    private func makeTempDir(prefix: String) throws -> URL {
        let dir = URL(fileURLWithPath: "/private/tmp/\(prefix)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    // MARK: - Ticket #51: Unified display.biome Pack Resolution & Config Hydration

    func testAllCleanMinimalPacksAndTenPixelBiomesResolveDirectlyViaDisplayBiome() {
        let minimalPacks: [MacrosBiomeID] = [
            .slateDark, .graphite, .paperLight, .nordClean, .highContrast,
        ]
        let pixelBiomes: [MacrosBiomeID] = [
            .ancientTemple, .space, .christmas, .cozyStudio, .deepOcean,
            .sakuraShrine, .cyberArcade, .enchantedForest, .fourthOfJuly, .halloween,
        ]
        XCTAssertEqual(MacrosBiomeID.allCases.count, minimalPacks.count + pixelBiomes.count)

        var signatures = Set<String>()

        for pack in minimalPacks {
            let resolved = MacrosBiomePalette.resolve(biome: pack.rawValue)
            XCTAssertFalse(resolved.usesPixelChrome)
            XCTAssertEqual(resolved.windowCornerRadius, 10.0)
            XCTAssertEqual(resolved.controlCornerRadius, 6.0)
            XCTAssertEqual(resolved.id, pack.rawValue)
            XCTAssertEqual(resolved.isLight, pack == .paperLight)
            let sig = "\(resolved.bg.r),\(resolved.bg.g),\(resolved.bg.b)|\(resolved.accent.r),\(resolved.accent.g),\(resolved.accent.b)"
            XCTAssertTrue(signatures.insert(sig).inserted, "Duplicate palette tokens for \(pack.rawValue)")
        }

        // Exact token parity spot-checks against owo-speak / owo-mux palette.rs.
        let slate = MacrosBiomePalette.pack(.slateDark)
        XCTAssertEqual(slate.bg, MacrosRGBA8(r: 0x0F, g: 0x11, b: 0x17))
        XCTAssertEqual(slate.accent, MacrosRGBA8(r: 0x5B, g: 0x8D, b: 0xEF))
        let paper = MacrosBiomePalette.pack(.paperLight)
        XCTAssertEqual(paper.bg, MacrosRGBA8(r: 0xF3, g: 0xF4, b: 0xF6))
        XCTAssertEqual(paper.accent, MacrosRGBA8(r: 0x25, g: 0x63, b: 0xEB))
        XCTAssertTrue(paper.isLight)
        XCTAssertEqual(paper.accentInk, MacrosRGBA8(r: 0xFF, g: 0xFF, b: 0xFF))

        for biome in pixelBiomes {
            let resolved = MacrosBiomePalette.resolve(biome: biome.rawValue)
            XCTAssertTrue(resolved.usesPixelChrome)
            XCTAssertEqual(resolved.windowCornerRadius, 0.0)
            XCTAssertEqual(resolved.controlCornerRadius, 0.0)
            XCTAssertEqual(resolved.id, biome.rawValue)
            XCTAssertFalse(resolved.isLight)
            let sig = "\(resolved.bg.r),\(resolved.bg.g),\(resolved.bg.b)|\(resolved.accent.r),\(resolved.accent.g),\(resolved.accent.b)"
            XCTAssertTrue(signatures.insert(sig).inserted, "Duplicate biome tokens for \(biome.rawValue)")
        }

        let aliasChecks: [(String, MacrosBiomeID)] = [
            ("default", .slateDark),
            ("slate", .slateDark),
            ("paper", .paperLight),
            ("light", .paperLight),
            ("nord", .nordClean),
            ("arctic", .nordClean),
            ("hc", .highContrast),
            ("temple", .ancientTemple),
            ("desert", .ancientTemple),
            ("studio", .cozyStudio),
            ("cozy-studio", .cozyStudio),
            ("underwater", .deepOcean),
            ("ocean", .deepOcean),
            ("sea", .deepOcean),
            ("reef", .deepOcean),
            ("cherry-blossom", .sakuraShrine),
            ("sakura", .sakuraShrine),
            ("cyberpunk", .cyberArcade),
            ("retro-arcade", .cyberArcade),
            ("arcade", .cyberArcade),
            ("neon", .cyberArcade),
            ("synthwave", .cyberArcade),
            ("forest", .enchantedForest),
            ("july-4", .fourthOfJuly),
            ("4th-of-july", .fourthOfJuly),
            ("july4", .fourthOfJuly),
            ("xmas", .christmas),
            ("spooky", .halloween),
            ("space", .space),
            ("PAPER_LIGHT", .paperLight),
            ("  CYBER_ARCADE ", .cyberArcade),
        ]
        for (alias, expected) in aliasChecks {
            let resolved = MacrosBiomePalette.resolve(biome: alias)
            XCTAssertEqual(resolved.id, expected.rawValue, "Alias '\(alias)' should resolve to '\(expected.rawValue)'")
            XCTAssertEqual(resolved.usesPixelChrome, expected.usesPixelChrome)
        }
    }

    func testNilEmptyAndUnknownDisplayBiomeFallBackToSlateDark() {
        XCTAssertEqual(MacrosBiomeID.resolve(nil), .slateDark)
        XCTAssertEqual(MacrosBiomeID.resolve(""), .slateDark)
        XCTAssertEqual(MacrosBiomeID.resolve("   "), .slateDark)
        XCTAssertEqual(MacrosBiomeID.resolve("mars-colony-99"), .slateDark)

        XCTAssertEqual(MacrosBiomePalette.resolve(biome: nil), .slateDark)
        XCTAssertEqual(MacrosBiomePalette.resolve(biome: ""), .slateDark)
        XCTAssertEqual(MacrosBiomePalette.resolve(biome: "mars-colony-99"), .slateDark)
        XCTAssertEqual(MacroLKGConfig.default.displayBiome, "minimal")
        XCTAssertEqual(MacroLKGConfig.default.displayColorScheme, "slate-dark")

        // #596: Biome #1 (`minimal`) + custom WCAG AA color scheme hydrates & resolves cleanly;
        // low-contrast custom palette fails closed to `slate-dark`.
        let customCfg = MacroLKGConfig.parse(fromConfigResult: [
            "config_rev": .int(42),
            "config": .object([
                "display.biome": .string("minimal"),
                "display.color_scheme": .string("custom"),
                "display.custom_palette": .object([
                    "bg": .string("#0b1020"),
                    "surface": .string("#12182b"),
                    "chrome": .string("#182038"),
                    "term_bg": .string("#080c18"),
                    "border": .string("#2a3556"),
                    "text": .string("#f1f5f9"),
                    "muted": .string("#94a3b8"),
                    "accent": .string("#38bdf8"),
                    "accent2": .string("#a78bfa"),
                ]),
            ]),
        ])
        let customPal = MacrosBiomePalette.resolve(from: customCfg)
        XCTAssertEqual(customPal.id, "custom")
        XCTAssertFalse(customPal.usesPixelChrome)
        XCTAssertEqual(customPal.bg, MacrosRGBA8(r: 0x0B, g: 0x10, b: 0x20))
        XCTAssertEqual(customPal.accent, MacrosRGBA8(r: 0x38, g: 0xBD, b: 0xF8))

        let badCustomCfg = MacroLKGConfig.parse(fromConfigResult: [
            "config_rev": .int(43),
            "config": .object([
                "display.biome": .string("minimal"),
                "display.color_scheme": .string("custom"),
                "display.custom_palette": .object([
                    "bg": .string("#111111"),
                    "text": .string("#222222"),
                ]),
            ]),
        ])
        XCTAssertEqual(MacrosBiomePalette.resolve(from: badCustomCfg), .slateDark)

        // Step 4 regression: MacroLKGConfig copy helpers and legacy pre-#596 LKG upgrade must preserve
        // displayColorScheme and displayCustomPalette without silently downgrading to slate-dark.
        let bumped = customCfg.withConfigRev(99)
        XCTAssertEqual(bumped.displayColorScheme, "custom")
        XCTAssertNotNil(bumped.displayCustomPalette)
        let cleared = bumped.withStandaloneDirtyKeys(["macros.hold_threshold_ms"]).clearingStandaloneDirtyKeys()
        XCTAssertEqual(cleared.displayColorScheme, "custom")
        XCTAssertNotNil(cleared.displayCustomPalette)
        let legacyPaperLKG = try? JSONDecoder().decode(
            MacroLKGConfig.self,
            from: Data(#"{"config_rev":12,"display_biome":"paper-light"}"#.utf8)
        )
        XCTAssertEqual(legacyPaperLKG?.displayColorScheme, "paper-light")
        if let legacyPaperLKG {
            XCTAssertEqual(MacrosBiomePalette.resolve(from: legacyPaperLKG), MacrosBiomePalette.pack(.paperLight))
        }
    }

    @MainActor
    func testLegacyCacheAndLiveControlAppearanceReachNativeControls() throws {
        let legacyEmpty = try JSONDecoder().decode(MacroLKGConfig.self, from: Data(#"{"config_rev":302}"#.utf8))
        XCTAssertEqual(legacyEmpty.configRev, 302)
        XCTAssertEqual(legacyEmpty.displayBiome, "minimal")
        XCTAssertEqual(legacyEmpty.displayColorScheme, "slate-dark")

        let legacyPaletteOnly = try JSONDecoder().decode(
            MacroLKGConfig.self,
            from: Data(#"{"config_rev":303,"display_mode":"boring","display_palette":"paper-light"}"#.utf8)
        )
        XCTAssertEqual(legacyPaletteOnly.displayBiome, "paper-light")

        let authoritativeBiome = try JSONDecoder().decode(
            MacroLKGConfig.self,
            from: Data(#"{"config_rev":304,"display_mode":"boring","display_palette":123,"display_biome":"cyber-arcade"}"#.utf8)
        )
        XCTAssertEqual(authoritativeBiome.displayBiome, "cyber-arcade")

        let emptyBiomeLegacyFallback = try JSONDecoder().decode(
            MacroLKGConfig.self,
            from: Data(#"{"config_rev":305,"display_biome":"  ","display_palette":"nord-clean"}"#.utf8)
        )
        XCTAssertEqual(emptyBiomeLegacyFallback.displayBiome, "nord-clean")

        let encoded = try JSONEncoder().encode(authoritativeBiome)
        let encodedObj = try XCTUnwrap(try JSONSerialization.jsonObject(with: encoded) as? [String: Any])
        XCTAssertEqual(encodedObj["display_biome"] as? String, "cyber-arcade")
        XCTAssertNil(encodedObj["display_mode"])
        XCTAssertNil(encodedObj["display_palette"])

        let backend = FakeMacrosStudioBackend(initialSnapshot: MacrosStudioDaemonSnapshot(
            appliedConfig: legacyEmpty
        ))
        let store = MacrosStudioStore(backend: backend)
        XCTAssertEqual(store.currentSnapshot.appliedConfig.configRev, 302)

        let palettes = MacrosBiomeID.allCases.map(MacrosBiomePalette.pack)
        for theme in palettes {
            XCTAssertGreaterThanOrEqual(theme.accentInk.contrast(with: theme.accent), 4.5)
            XCTAssertGreaterThanOrEqual(theme.err.contrastingInk.contrast(with: theme.err), 4.5)
            for token in [theme.accent, theme.muted, theme.err] {
                XCTAssertGreaterThanOrEqual(theme.labelInk(token, on: theme.panel2).contrast(with: theme.panel2), 4.5)
            }
            // display.biome is authoritative even when legacy display.mode / display.palette disagree.
            backend.push { snap in
                snap.appliedConfig = .parse(fromConfigResult: ["config": .object([
                    "display.mode": .string("boring"),
                    "display.palette": .string("graphite"),
                    "display.biome": .string(theme.id),
                ])])
            }
            XCTAssertEqual(store.renderState.chrome.theme, theme)
            XCTAssertEqual(store.renderState.chrome.isLightAppearance, theme.isLight)
            XCTAssertEqual(store.renderState.settingsTab.themeLabelText, "Theme: \(theme.label) (\(theme.id))")
            XCTAssertFalse(store.renderState.settingsTab.themeLabelText.contains("Enterprise Boring"))
            XCTAssertFalse(store.renderState.settingsTab.themeLabelText.contains("Fun Biome"))
        }
    }

    @MainActor
    func testLiveThemeTransitionsUpdateStudioControllerPaletteAndNSAppearance() throws {
        let backend = FakeMacrosStudioBackend(initialSnapshot: MacrosStudioDaemonSnapshot(
            bindings: MacroDispatcher.defaultWootingUwUBindings(),
            appliedConfig: .default
        ))
        let store = MacrosStudioStore(backend: backend)
        let controller = MacrosStudioWindowController(store: store)

        // Initial default -> slate-dark + darkAqua + rounded minimal chrome.
        XCTAssertEqual(controller.currentTheme.id, "slate-dark")
        XCTAssertFalse(controller.currentTheme.usesPixelChrome)
        XCTAssertEqual(controller.currentTheme.windowCornerRadius, 10.0)
        XCTAssertEqual(controller.effectiveAppearanceName, .darkAqua)

        // Switch live to paper-light -> light aqua NSAppearance.
        backend.push { $0.appliedConfig = MacroLKGConfig(displayBiome: "paper-light") }
        XCTAssertEqual(controller.currentTheme.id, "paper-light")
        XCTAssertTrue(controller.currentTheme.isLight)
        XCTAssertFalse(controller.currentTheme.usesPixelChrome)
        XCTAssertEqual(controller.effectiveAppearanceName, .aqua)

        // Switch live to cyber-arcade -> darkAqua + 3px neon border + pixel chrome.
        controller.applyTheme(biome: "cyber-arcade")
        XCTAssertEqual(controller.currentTheme.id, "cyber-arcade")
        XCTAssertTrue(controller.currentTheme.usesPixelChrome)
        XCTAssertEqual(controller.currentTheme.windowCornerRadius, 0.0)
        XCTAssertEqual(controller.currentTheme.borderPx, 3.0)
        XCTAssertEqual(controller.effectiveAppearanceName, .darkAqua)

        // Switch to high-contrast -> clean minimal accessibility pack.
        controller.applyTheme(biome: "high-contrast")
        XCTAssertEqual(controller.currentTheme.id, "high-contrast")
        XCTAssertFalse(controller.currentTheme.usesPixelChrome)
        XCTAssertEqual(controller.effectiveAppearanceName, .darkAqua)

        // Nil, whitespace, and unknown biome fall back to slate-dark cleanly.
        controller.applyTheme(biome: nil)
        XCTAssertEqual(controller.currentTheme.id, "slate-dark")
        XCTAssertEqual(controller.effectiveAppearanceName, .darkAqua)

        controller.applyTheme(biome: "unknown-pack")
        XCTAssertEqual(controller.currentTheme.id, "slate-dark")
        controller.applyTheme(biome: "   ")
        XCTAssertEqual(controller.currentTheme.id, "slate-dark")
        XCTAssertEqual(controller.effectiveAppearanceName, .darkAqua)
    }

    func testGlobalConfigFileAndOwodThemeEventHydration() throws {
        // Verify owod config.get parsing with display.biome authoritative over legacy display.mode / display.palette.
        let parsed = MacroLKGConfig.parse(fromConfigResult: [
            "config_rev": .int(9),
            "config": .object([
                "display.mode": .string("boring"),
                "display.biome": .string("deep-ocean"),
                "display.palette": .string("graphite"),
            ]),
        ])
        XCTAssertEqual(parsed.displayBiome, "deep-ocean")
        XCTAssertEqual(parsed.configRev, 9)

        // Empty flat display.biome does not shadow nested display.biome.
        let nestedParsed = MacroLKGConfig.parse(fromConfigResult: [
            "config": .object([
                "display.biome": .string("   "),
                "display": .object(["biome": .string("space")]),
                "appearance.biome": .string("halloween"),
            ])
        ])
        XCTAssertEqual(nestedParsed.displayBiome, "space")

        // Legacy config.get lacking display.biome falls back to display.palette, else slate-dark.
        let legacyParsed = MacroLKGConfig.parse(fromConfigResult: [
            "config": .object([
                "display.mode": .string("boring"),
                "display.palette": .string("paper-light"),
            ])
        ])
        XCTAssertEqual(legacyParsed.displayBiome, "paper-light")

        let emptyParsed = MacroLKGConfig.parse(fromConfigResult: ["config": .object([:])])
        XCTAssertEqual(emptyParsed.displayBiome, "minimal")
        XCTAssertEqual(emptyParsed.displayColorScheme, "slate-dark")

        // Verify HelloSnapshot themePreset hint helper routes both minimal and pixel packs onto display.biome.
        XCTAssertEqual(MacroDaemonRunner.applyHelloThemeHint("cozy-studio", to: .default).displayBiome, "cozy-studio")
        XCTAssertEqual(MacroDaemonRunner.applyHelloThemeHint("paper-light", to: .default).displayBiome, "paper-light")
        XCTAssertEqual(MacroDaemonRunner.applyHelloThemeHint("high-contrast", to: .default).displayBiome, "high-contrast")
        XCTAssertEqual(MacroDaemonRunner.applyHelloThemeHint("owo_brass", to: .default), .default)
        XCTAssertEqual(MacroDaemonRunner.applyHelloThemeHint("owo-brass", to: .default), .default)
        XCTAssertEqual(MacroDaemonRunner.applyHelloThemeHint("default", to: .default), .default)

        // Verify custom user biome pack installed in $OWO_HOME/packs/biomes/ resolves cleanly without fallback.
        let customHome = try makeTempDir(prefix: "owo-macros-custom-biome")
        defer { try? FileManager.default.removeItem(at: customHome) }
        let packDir = customHome.appendingPathComponent("packs/biomes/custom-sunset", isDirectory: true)
        try FileManager.default.createDirectory(at: packDir, withIntermediateDirectories: true)
        try """
        {
          "schema": "owo.biome-pack.v2",
          "id": "custom-sunset",
          "name": "Custom Sunset",
          "mode": "pixel",
          "chrome_style": "pixel",
          "show_habitat": true,
          "palette": {
            "bg": "rgb(28, 16, 36)",
            "surface": "rgb(42, 24, 54)",
            "chrome": "rgb(56, 32, 72)",
            "border": "#a855f7",
            "accent": "#fb7185",
            "glow": "rgba(251, 113, 133, 0.5)",
            "text": "#fff1f2",
            "muted": "#f9a8d4"
          }
        }
        """.write(to: packDir.appendingPathComponent("biome.json"), atomically: true, encoding: .utf8)
        let customCatalog = BiomeCatalog.load(owoHome: customHome)
        let customResolved = MacrosBiomePalette.resolve(biome: "custom-sunset", catalog: customCatalog)
        XCTAssertEqual(customResolved.id, "custom-sunset")
        XCTAssertEqual(customResolved.label, "Custom Sunset")
        XCTAssertTrue(customResolved.usesPixelChrome)
        XCTAssertEqual(customResolved.bg, MacrosRGBA8(r: 28, g: 16, b: 36))
        XCTAssertEqual(customResolved.panel, MacrosRGBA8(r: 42, g: 24, b: 54))
        XCTAssertEqual(customResolved.accent, MacrosRGBA8(r: 0xFB, g: 0x71, b: 0x85))
    }

    // MARK: - Ticket #19: Shell Script Macros, UI Edit Flow & Live `owo control` Sync

    func testShellScriptPersistenceRoundTripAndLegacyBackwardsCompat() throws {
        let root = try makeTempDir(prefix: "owo-shell-vault")
        defer { try? FileManager.default.removeItem(at: root) }

        let vault = MacroVault(directoryURL: root.appendingPathComponent("products/macros", isDirectory: true))
        let multiLineScript = """
        MSG="hello world"
        echo "$MSG" | tr a-z A-Z && printf 'ok'
        """

        let scriptBinding = MacroBinding(
            id: "script-roundtrip",
            name: "Uppercase Pipe",
            enabled: true,
            trigger: KeybindTrigger(scope: .global, key: "f14", modifiers: ["cmd"], gesture: .singleTap),
            action: .shellScript(multiLineScript, cwd: "/tmp")
        )
        let legacyBinding = MacroBinding(
            id: "legacy-echo",
            name: "Legacy Echo",
            enabled: true,
            trigger: KeybindTrigger(scope: .global, key: "f15", modifiers: ["cmd"], gesture: .singleTap),
            action: .shellCommand(command: "/bin/echo", args: ["hi", "there"], cwd: "/tmp")
        )

        try vault.saveBindings([scriptBinding, legacyBinding])
        let loaded = try XCTUnwrap(try vault.loadBindings())
        XCTAssertEqual(loaded, [scriptBinding, legacyBinding])
        XCTAssertEqual(loaded[0].action.editableShellText, multiLineScript)
        XCTAssertEqual(loaded[0].action.shellWorkingDirectory, "/tmp")
        XCTAssertEqual(loaded[0].action.resolvedShellInvocation?.command, "/bin/zsh")
        XCTAssertEqual(loaded[0].action.resolvedShellInvocation?.args, ["-lc", multiLineScript])

        XCTAssertEqual(loaded[1].action.resolvedShellInvocation?.command, "/bin/echo")
        XCTAssertEqual(loaded[1].action.resolvedShellInvocation?.args, ["hi", "there"])
        XCTAssertEqual(loaded[1].action.editableShellText, "/bin/echo hi there")

        // Decode minimal JSON with ONLY `kind: "shell_command"` + `script` + `cwd` (no command/args).
        let rawScriptJSON = """
        {
          "kind": "shell_command",
          "script": "echo \\"hello\\" | tr a-z A-Z",
          "cwd": "/tmp"
        }
        """
        let decodedScript = try JSONDecoder().decode(MacroAction.self, from: Data(rawScriptJSON.utf8))
        XCTAssertEqual(decodedScript.resolvedShellInvocation?.command, "/bin/zsh")
        XCTAssertEqual(decodedScript.resolvedShellInvocation?.args, ["-lc", "echo \"hello\" | tr a-z A-Z"])
        XCTAssertEqual(decodedScript.resolvedShellInvocation?.cwd, "/tmp")

        // Decode legacy JSON with ONLY `command` + `args`.
        let rawLegacyJSON = """
        {
          "kind": "shell_command",
          "command": "/usr/bin/env",
          "args": ["true"]
        }
        """
        let decodedLegacy = try JSONDecoder().decode(MacroAction.self, from: Data(rawLegacyJSON.utf8))
        XCTAssertEqual(decodedLegacy, .shellCommand(command: "/usr/bin/env", args: ["true"], cwd: nil, script: nil))
    }

    func testSystemMacroActionExecutorRunsMultiLinePipedQuotedZshScript() throws {
        let root = try makeTempDir(prefix: "owo-zsh-exec")
        defer { try? FileManager.default.removeItem(at: root) }

        let outFile = root.appendingPathComponent("result.txt", isDirectory: false)
        let cwdFile = root.appendingPathComponent("cwd.txt", isDirectory: false)
        let script = """
        GREETING="hello world"
        echo "$GREETING" | tr a-z A-Z > "\(outFile.path)" && pwd > "\(cwdFile.path)"
        """
        let action = MacroAction.shellScript(script, cwd: root.path)
        let invocation = try XCTUnwrap(action.resolvedShellInvocation)
        XCTAssertEqual(invocation.command, "/bin/zsh")
        XCTAssertEqual(invocation.args, ["-lc", script])

        let executor = SystemMacroActionExecutor()
        let exp = expectation(description: "zsh multi-line script executed")
        final class StatusBox: @unchecked Sendable {
            private let lock = NSLock()
            var status: Int32?
            var error: Error?
            func set(_ res: Result<Int32, Error>) {
                lock.lock()
                switch res {
                case .success(let s): status = s
                case .failure(let e): error = e
                }
                lock.unlock()
            }
            func get() -> (Int32?, Error?) { lock.lock(); defer { lock.unlock() }; return (status, error) }
        }
        let box = StatusBox()
        executor.executeShellCommand(command: invocation.command, args: invocation.args, cwd: invocation.cwd) { res in
            box.set(res)
            exp.fulfill()
        }
        wait(for: [exp], timeout: 5.0)

        let (status, err) = box.get()
        XCTAssertNil(err)
        XCTAssertEqual(status, 0)

        let outputText = try String(contentsOf: outFile, encoding: .utf8)
        XCTAssertEqual(outputText, "HELLO WORLD\n")
        let cwdText = try String(contentsOf: cwdFile, encoding: .utf8).trimmingCharacters(in: .whitespacesAndNewlines)
        XCTAssertEqual(URL(fileURLWithPath: cwdText).standardizedFileURL.path, root.standardizedFileURL.path)
    }

    @MainActor
    func testStudioUIEditFlowPreservesIdAndTogglesMultiLineShellEditor() async throws {
        let seeded = MacroDispatcher.defaultWootingUwUBindings()
        let backend = FakeMacrosStudioBackend(initialSnapshot: MacrosStudioDaemonSnapshot(
            bindings: seeded,
            isSyncedToOwod: false
        ))
        let store = MacrosStudioStore(backend: backend)

        // Initially not editing and default action kind is .owoAction (single-line field).
        XCTAssertFalse(store.renderState.macrosTab.editor.isEditing)
        XCTAssertEqual(store.renderState.macrosTab.editor.submitButtonTitle, "Add")
        XCTAssertFalse(store.renderState.macrosTab.editor.showsCancelButton)
        XCTAssertFalse(store.renderState.macrosTab.editor.showsShellScriptEditor)

        // Switching to .shell shows the multi-line shell editor state.
        store.selectDraftActionKind(.shell)
        XCTAssertTrue(store.renderState.macrosTab.editor.showsShellScriptEditor)
        store.selectDraftActionKind(.owoAction)
        XCTAssertFalse(store.renderState.macrosTab.editor.showsShellScriptEditor)

        // Begin editing existing `uwu_bottom_left_ticket` binding in-place.
        XCTAssertTrue(store.beginEditing(id: "uwu_bottom_left_ticket"))
        XCTAssertEqual(store.renderState.macrosTab.editor.mode, .edit(id: "uwu_bottom_left_ticket"))
        XCTAssertEqual(store.renderState.macrosTab.editor.submitButtonTitle, "Save Changes")
        XCTAssertTrue(store.renderState.macrosTab.editor.showsCancelButton)
        XCTAssertTrue(store.renderState.macrosTab.editor.showsShellScriptEditor)

        let script = "echo \"ticket sync\" | tr a-z A-Z\nprintf 'done'"
        store.updateDraftName("Ticket Script")
        store.selectDraftGesture(.doubleTap)
        store.selectDraftActionKind(.shell)
        store.updateDraftTarget(script)
        store.updateDraftShellCwd("/tmp")
        let saved = store.saveEditedBinding()
        await store.waitForPendingCommand()

        XCTAssertNotNil(saved)
        XCTAssertEqual(saved?.id, "uwu_bottom_left_ticket", "In-place edit must preserve existing binding id")
        XCTAssertEqual(store.renderState.macrosTab.rows.count, 5, "Editing must not create a duplicate binding")
        XCTAssertFalse(store.renderState.macrosTab.editor.isEditing)
        XCTAssertEqual(store.renderState.macrosTab.editor.submitButtonTitle, "Add")
        XCTAssertFalse(store.renderState.macrosTab.editor.showsCancelButton)

        // Reloading into editor projects full multi-line script + cwd purely in renderState.
        XCTAssertTrue(store.beginEditing(id: "uwu_bottom_left_ticket"))
        XCTAssertTrue(store.renderState.macrosTab.editor.showsShellScriptEditor)
        XCTAssertEqual(store.renderState.macrosTab.editor.draftActionTarget, script)
        XCTAssertEqual(store.renderState.macrosTab.editor.draftShellCwd, "/tmp")

        // Cancel exits edit mode cleanly without mutating bindings.
        store.cancelEditing()
        XCTAssertFalse(store.renderState.macrosTab.editor.isEditing)
        XCTAssertEqual(store.renderState.macrosTab.editor.submitButtonTitle, "Add")
    }

    @MainActor
    func testMacrosUpsertCreateEditAndLiveStudioUIReloadViaServiceCall() async throws {
        let root = try makeTempDir(prefix: "owo-upsert-live")
        defer { try? FileManager.default.removeItem(at: root) }

        let vault = MacroVault(directoryURL: root.appendingPathComponent("products/macros", isDirectory: true))
        let clock = ManualClock(initialMs: 3_000)
        let dispatcher = MacroDispatcher(clock: clock, baseBindings: [], sink: ThemeTestSink(), vault: vault)
        let backend = FakeMacrosStudioBackend(initialSnapshot: MacrosStudioDaemonSnapshot(bindings: []))
        let token = dispatcher.addBindingsObserver { updated in
            Task { @MainActor in
                backend.push { $0.bindings = updated }
            }
        }
        defer { dispatcher.removeBindingsObserver(token) }

        let store = MacrosStudioStore(backend: backend)
        XCTAssertEqual(store.renderState.macrosTab.rows.count, 0)

        var reloadCount = 0
        var lastReloadIds: [String] = []
        store.onBindingsReloaded = { updated in
            reloadCount += 1
            lastReloadIds = updated.map(\.id)
        }

        // 1. Create via `macros.upsert` WITHOUT explicit `id` using `script` + `cwd`.
        let createRes = try dispatcher.handleServiceCall(
            action: "upsert",
            arguments: [
                "name": .string("Copy Date"),
                "trigger": .object([
                    "scope": .string("global"),
                    "key": .string("f16"),
                    "modifiers": .array([.string("cmd"), .string("shift")]),
                    "gesture": .string("single_tap"),
                ]),
                "action": .object([
                    "kind": .string("shell_command"),
                    "script": .string("date -u +%Y-%m-%d | tr -d '\\n'"),
                    "cwd": .string("/tmp"),
                ]),
            ]
        )
        let createdId = try XCTUnwrap(createRes["binding"]?.objectValue?["id"]?.stringValue)
        XCTAssertTrue(createdId.hasPrefix("macro_copy_date_"))
        XCTAssertEqual(createRes["total"]?.intValue, 1)

        await Task.yield()
        try await Task.sleep(nanoseconds: 30_000_000)
        XCTAssertEqual(store.currentSnapshot.bindings.count, 1)
        XCTAssertEqual(store.currentSnapshot.bindings[0].id, createdId)
        XCTAssertEqual(store.currentSnapshot.bindings[0].action.editableShellText, "date -u +%Y-%m-%d | tr -d '\\n'")
        XCTAssertGreaterThanOrEqual(reloadCount, 1)
        XCTAssertEqual(lastReloadIds, [createdId])

        // 2. Partial edit existing macro by `id` via `macros.upsert` (updates name & script, preserves trigger!).
        let editRes = try dispatcher.handleServiceCall(
            action: "upsert",
            arguments: [
                "binding": .object([
                    "id": .string(createdId),
                    "name": .string("Copy ISO Timestamp"),
                    "action": .object([
                        "kind": .string("shell_command"),
                        "script": .string("date -u +%FT%TZ | pbcopy"),
                    ]),
                ])
            ]
        )
        XCTAssertEqual(editRes["total"]?.intValue, 1)
        await Task.yield()
        try await Task.sleep(nanoseconds: 30_000_000)
        XCTAssertEqual(store.currentSnapshot.bindings.count, 1)
        XCTAssertEqual(store.currentSnapshot.bindings[0].id, createdId)
        XCTAssertEqual(store.currentSnapshot.bindings[0].name, "Copy ISO Timestamp")
        XCTAssertEqual(store.currentSnapshot.bindings[0].key, "f16", "Partial edit must preserve existing trigger key")
        XCTAssertEqual(store.currentSnapshot.bindings[0].modifiers, ["cmd", "shift"], "Partial edit must preserve existing modifiers")
        XCTAssertEqual(store.currentSnapshot.bindings[0].action.editableShellText, "date -u +%FT%TZ | pbcopy")

        // Verify vault persisted the edited script atomically.
        let vaultBindings = try XCTUnwrap(try vault.loadBindings())
        XCTAssertEqual(vaultBindings.count, 1)
        XCTAssertEqual(vaultBindings[0].name, "Copy ISO Timestamp")

        // 3. External `macros.delete` live-updates Studio UI immediately and cancels edit mode if active.
        XCTAssertTrue(store.beginEditing(id: createdId))
        XCTAssertTrue(store.renderState.macrosTab.editor.isEditing)
        let delRes = try dispatcher.handleServiceCall(action: "delete", arguments: ["id": .string(createdId)])
        XCTAssertEqual(delRes["deleted"]?.boolValue, true)
        await Task.yield()
        try await Task.sleep(nanoseconds: 30_000_000)
        XCTAssertTrue(store.renderState.macrosTab.rows.isEmpty)
        XCTAssertFalse(store.renderState.macrosTab.editor.isEditing, "External delete of currently edited binding must clear edit state")
        XCTAssertEqual(store.renderState.macrosTab.editor.submitButtonTitle, "Add")

        // 4. AbilityManifest exposes clear schema for `macros.upsert` including `script` and `cwd`.
        let manifest = MacroDispatcher.defaultAbilityManifest()
        try manifest.validate()
        let upsertSpec = try XCTUnwrap(manifest.commands.first(where: { $0.name == "macros.upsert" }))
        let actionProps = upsertSpec.inputSchema["properties"]?.objectValue?["action"]?.objectValue?["properties"]?.objectValue
        XCTAssertNotNil(actionProps?["script"])
        XCTAssertNotNil(actionProps?["cwd"])
        XCTAssertNotNil(actionProps?["command"])
        XCTAssertNotNil(actionProps?["args"])
    }
}
