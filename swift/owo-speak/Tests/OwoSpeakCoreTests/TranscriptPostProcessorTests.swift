import Foundation
import OwoSpeakCore
import XCTest

final class TranscriptPostProcessorTests: XCTestCase {

    // MARK: - 1. Function Keys (F1-F24)

    func testNormalizeFunctionKeysPositiveCases() {
        XCTAssertEqual(TranscriptPostProcessor.process("Press F 14 to start"), "Press F14 to start.")
        XCTAssertEqual(TranscriptPostProcessor.process("Bind F 14, F 15, and F 16."), "Bind F14, F15, and F16.")
        XCTAssertEqual(TranscriptPostProcessor.process("Hit f 1 through f 24"), "Hit F1 through F24.")
        XCTAssertEqual(TranscriptPostProcessor.process("F 12"), "F12")
        XCTAssertEqual(TranscriptPostProcessor.process("F   19"), "F19")
    }

    func testNormalizeFunctionKeysNegativeProseAndBounds() {
        let unchanged = [
            "F 0 is out of bounds",
            "F 25 is out of bounds",
            "F 150 truck",
            "F 01 padded",
            "if 14 people arrive",
            "of 12 items",
            "shelf 3 on the wall",
            "shot at f 1.4 and F 2.8 aperture",
            "F 14th floor",
            "F14 already normalized",
            "line one F\n14 line two",
        ]
        for input in unchanged {
            XCTAssertEqual(
                TranscriptPostProcessor.normalizeFunctionKeys(input),
                input,
                "Function key stage should not modify: \(input)"
            )
        }
    }

    // MARK: - 2. Hardware Tokens

    func testNormalizeHardwareTokensPositiveCases() {
        XCTAssertEqual(TranscriptPostProcessor.process("Flash the ESP 32 board"), "Flash the ESP32 board.")
        XCTAssertEqual(TranscriptPostProcessor.process("Using esp 32 s 3 and ESP 32 C3"), "Using ESP32-S3 and ESP32-C3.")
        XCTAssertEqual(TranscriptPostProcessor.process("Upgrade ESP 32 C 6 and ESP 8266"), "Upgrade ESP32-C6 and ESP8266.")
        XCTAssertEqual(TranscriptPostProcessor.process("Debug STM 32, RP 2040, and RP 2350"), "Debug STM32, RP2040, and RP2350.")
        XCTAssertEqual(TranscriptPostProcessor.process("Pair nRF 52 and nrf 52840 over I 2 C"), "Pair nRF52 and nRF52840 over I2C.")
        XCTAssertEqual(TranscriptPostProcessor.process("Plug into USB C or RS 232 and RS 485"), "Plug into USB-C or RS-232 and RS-485.")
    }

    func testNormalizeHardwareTokensNegativeCases() {
        let unchanged = [
            "I use USB a lot at work",
            "ESP 320 is not a standard chip",
            "myESP 32 identifier",
            "ESP32 already normalized",
            "USB-C already normalized",
            "I2C already normalized",
        ]
        for input in unchanged {
            XCTAssertEqual(
                TranscriptPostProcessor.normalizeHardwareTokens(input),
                input,
                "Hardware token stage should not modify: \(input)"
            )
        }
    }

    // MARK: - 3. Spoken Modifier Chords

    func testNormalizeModifierChordsPositiveCases() {
        XCTAssertEqual(TranscriptPostProcessor.process("command oh"), "Command-O")
        XCTAssertEqual(TranscriptPostProcessor.process("press command oh to open"), "press Command-O to open.")
        XCTAssertEqual(TranscriptPostProcessor.process("command o"), "Command-O")
        XCTAssertEqual(TranscriptPostProcessor.process("command space"), "Command-Space")
        XCTAssertEqual(TranscriptPostProcessor.process("Press command space, then type."), "Press Command-Space, then type.")
        XCTAssertEqual(TranscriptPostProcessor.process("control option w"), "Control-Option-W")
        XCTAssertEqual(TranscriptPostProcessor.process("command shift p"), "Command-Shift-P")
        XCTAssertEqual(TranscriptPostProcessor.process("command shift 4"), "Command-Shift-4")
        XCTAssertEqual(TranscriptPostProcessor.process("command option escape"), "Command-Option-Escape")
        XCTAssertEqual(TranscriptPostProcessor.process("control shift i"), "Control-Shift-I")
        XCTAssertEqual(TranscriptPostProcessor.process("command shift a"), "Command-Shift-A")
        XCTAssertEqual(TranscriptPostProcessor.process("command option shift f 16"), "Command-Option-Shift-F16")
        XCTAssertEqual(TranscriptPostProcessor.process("press command f 14"), "press Command-F14.")
        XCTAssertEqual(TranscriptPostProcessor.process("hit command c and command v"), "hit Command-C and Command-V.")
        XCTAssertEqual(TranscriptPostProcessor.process("use cmd k or ctrl d"), "use Command-K or Control-D.")
        XCTAssertEqual(TranscriptPostProcessor.process("use option space and shift tab"), "use Option-Space and Shift-Tab.")
        XCTAssertEqual(TranscriptPostProcessor.process("press alt tab and shift enter"), "press Alt-Tab and Shift-Enter.")
        XCTAssertEqual(TranscriptPostProcessor.process("command delete and command backspace"), "Command-Delete and Command-Backspace.")
        XCTAssertEqual(TranscriptPostProcessor.process("command left arrow and option right arrow"), "Command-Left and Option-Right.")
        XCTAssertEqual(TranscriptPostProcessor.process("command double u and command cue"), "Command-W and Command-Q.")
        XCTAssertEqual(TranscriptPostProcessor.process("command zee and command zed"), "Command-Z and Command-Z.")
        XCTAssertEqual(TranscriptPostProcessor.process("press command a to select all"), "press Command-A to select all.")
        XCTAssertEqual(TranscriptPostProcessor.process("select all with command a"), "select all with Command-A.")
        XCTAssertEqual(TranscriptPostProcessor.process("use command a, then command c."), "use Command-A, then Command-C.")
        XCTAssertEqual(TranscriptPostProcessor.process("hit command i"), "hit Command-I.")
        XCTAssertEqual(TranscriptPostProcessor.process("press option c"), "press Option-C.")
        XCTAssertEqual(TranscriptPostProcessor.process("hit shift a"), "hit Shift-A.")
    }

    func testNormalizeModifierChordsNegativeProseCases() {
        let unchanged = [
            "run the command in the terminal",
            "give the command a quick test",
            "give the command a name",
            "the command I ran failed",
            "the control I had was limited",
            "we want to control a drone",
            "shift a little to the left",
            "shift left on security testing",
            "that was the only option left",
            "the option I picked works well",
            "choose option A or option B",
            "option C is the fallback",
            "command and control server",
            "the command queue is full",
            "let the command return early",
            "check the command return code",
            "oh, that command worked great",
            "open the command line tool",
            "he lost control 3 times yesterday",
            "took control 5 minutes ago",
            "we need more space for the command",
            "command command a",
            "the control option a user chose",
            "command 1.5 seconds ago",
            "the control panel is open",
            "a shift in focus",
        ]
        for input in unchanged {
            XCTAssertEqual(
                TranscriptPostProcessor.normalizeModifierChords(input),
                input,
                "Modifier chord stage should not corrupt prose: \(input)"
            )
        }
    }

    // MARK: - 4. Hyphenated Numeric & Spatial Modifiers

    func testNormalizeHyphenatedModifiersPositiveCases() {
        XCTAssertEqual(TranscriptPostProcessor.process("the 3 key pad works"), "the 3-key pad works.")
        XCTAssertEqual(TranscriptPostProcessor.process("use a 3 key macro pad"), "use a 3-key macro pad.")
        XCTAssertEqual(TranscriptPostProcessor.process("build a 6 key macropad"), "build a 6-key macropad.")
        XCTAssertEqual(TranscriptPostProcessor.process("map the 12 key deck"), "map the 12-key deck.")
        XCTAssertEqual(TranscriptPostProcessor.process("a 2 key shortcut and 3 key chord"), "a 2-key shortcut and 3-key chord.")
        XCTAssertEqual(TranscriptPostProcessor.process("32 bit audio and 64 bit build"), "32-bit audio and 64-bit build.")
        XCTAssertEqual(TranscriptPostProcessor.process("32 band RMS and 8 pin header"), "32-band RMS and 8-pin header.")
        XCTAssertEqual(TranscriptPostProcessor.process("14 inch display"), "14-inch display.")
        XCTAssertEqual(TranscriptPostProcessor.process("in the top right corner"), "in the top-right corner.")
        XCTAssertEqual(TranscriptPostProcessor.process("click the top left button"), "click the top-left button.")
        XCTAssertEqual(TranscriptPostProcessor.process("the bottom right icon"), "the bottom-right icon.")
        XCTAssertEqual(TranscriptPostProcessor.process("open the bottom left menu"), "open the bottom-left menu.")
        XCTAssertEqual(TranscriptPostProcessor.process("Top right key"), "Top-right key.")
    }

    func testNormalizeHyphenatedModifiersNegativeProseCases() {
        let unchanged = [
            "there are 3 key points to discuss",
            "the 2 key features shipped today",
            "press the 3 key to continue",
            "only 1 bit is set",
            "toggle 1 pin on the board",
            "it uses 1 core to run",
            "move it to the top right.",
            "in the top right of the screen",
            "from top left to bottom right",
            "on top right away",
            "3-key pad already hyphenated",
            "top-right corner already hyphenated",
        ]
        for input in unchanged {
            XCTAssertEqual(
                TranscriptPostProcessor.normalizeHyphenatedModifiers(input),
                input,
                "Hyphenated modifier stage should not corrupt prose: \(input)"
            )
        }
    }

    // MARK: - 5. Combined Utterances, Idempotency & Pipeline Composability

    func testCombinedTechnicalUtteranceAndIdempotency() {
        let input = "Bind F 14, F 15, and F 16 on the 3 key pad with an ESP 32 using command oh and control option w in the top right corner."
        let expected = "Bind F14, F15, and F16 on the 3-key pad with an ESP32 using Command-O and Control-Option-W in the top-right corner."
        let once = TranscriptPostProcessor.process(input)
        XCTAssertEqual(once, expected)
        XCTAssertEqual(TranscriptPostProcessor.process(once), expected, "Pipeline must be idempotent")
        XCTAssertEqual(TranscriptPostProcessor.process(""), "")
        XCTAssertEqual(TranscriptPostProcessor.process("   "), "   ")
    }

    func testCustomStageCompositionForFollowUpPipelines() {
        let customStage: TranscriptPostProcessor.Stage = { text, _ in
            text.hasSuffix(".") ? text : "\(text)."
        }
        let result = TranscriptPostProcessor.process(
            "flash ESP 32 with command space",
            stages: TranscriptPostProcessor.defaultStages + [customStage]
        )
        XCTAssertEqual(result, "flash ESP32 with Command-Space.")
    }

    // MARK: - 6. End-to-End SpeakController Integration After expandSnippets()

    func testSpeakControllerRunsPostProcessorAfterSnippetExpansion() throws {
        let tmpRoot = FileManager.default.temporaryDirectory
            .appendingPathComponent("owo-speak-postproc-\(UUID().uuidString.lowercased())", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let clock = ManualSpeakClock(initialMs: 1_000)
        let broker = MockHardwareOverlayBroker()
        let coordinator = HardMuteCoordinator(broker: broker, clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot, encrypt: false, keyStore: InMemoryKeyStore())
        try vault.upsertSnippet(SpeakSnippetRecord(
            id: "snip-board",
            trigger: "my board",
            expansion: "ESP 32 on a 3 key pad",
            enabled: true,
            created_at_ms: 1_000,
            updated_at_ms: 1_000
        ))

        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: FixtureASREngine(
                transcript: "Program my board and press F 14 or command oh in the top right corner"
            ),
            clock: clock
        )

        _ = try controller.startDictation(activeTarget: "Editor")
        let samples = (0..<1_600).map { Float(sin(Double($0) * 0.15) * 0.4) }
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        let rec = try controller.stopDictation()

        let expected = "Program ESP32 on a 3-key pad and press F14 or Command-O in the top-right corner."
        XCTAssertEqual(rec.text, expected)
        let persisted = try vault.readRecord(id: rec.id, kind: .dictation)
        XCTAssertEqual(persisted.text, expected)

        // Meeting transcripts stay verbatim (only dictation runs snippet expansion + post-processing).
        let meetingController = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: FixtureASREngine(transcript: "ESP 32 and F 14 in meeting"),
            clock: clock
        )
        _ = try meetingController.startMeeting(title: "Sync")
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        let meetingRec = try meetingController.stopMeeting()
        XCTAssertEqual(meetingRec.text, "ESP 32 and F 14 in meeting")
    }

    // MARK: - 7. Terminal Punctuation Restoration (R-05 / #65)

    func testRestoreTerminalPunctuationStatementsAndQuestions() {
        // Short utterances missing terminal period
        XCTAssertEqual(TranscriptPostProcessor.process("Sounds good"), "Sounds good.")
        XCTAssertEqual(TranscriptPostProcessor.process("Got it"), "Got it.")
        XCTAssertEqual(TranscriptPostProcessor.process("Testing the microphone"), "Testing the microphone.")
        XCTAssertEqual(TranscriptPostProcessor.process("macOS runs locally"), "macOS runs locally.")
        XCTAssertEqual(TranscriptPostProcessor.process("Can you check the logs? Sounds good"), "Can you check the logs? Sounds good.")

        // Direct questions missing terminal question mark
        XCTAssertEqual(TranscriptPostProcessor.process("Can you check the build"), "Can you check the build?")
        XCTAssertEqual(TranscriptPostProcessor.process("Is it ready"), "Is it ready?")
        XCTAssertEqual(TranscriptPostProcessor.process("Are the tests passing"), "Are the tests passing?")
        XCTAssertEqual(TranscriptPostProcessor.process("Do you want me to merge it"), "Do you want me to merge it?")
        XCTAssertEqual(TranscriptPostProcessor.process("Does this run offline"), "Does this run offline?")
        XCTAssertEqual(TranscriptPostProcessor.process("Did CI finish"), "Did CI finish?")
        XCTAssertEqual(TranscriptPostProcessor.process("Have you tested F 14"), "Have you tested F14?")
        XCTAssertEqual(TranscriptPostProcessor.process("Would that break CoreML"), "Would that break CoreML?")
        XCTAssertEqual(TranscriptPostProcessor.process("Should we ship this"), "Should we ship this?")
        XCTAssertEqual(TranscriptPostProcessor.process("What time is it"), "What time is it?")
        XCTAssertEqual(TranscriptPostProcessor.process("What's the status"), "What's the status?")
        XCTAssertEqual(TranscriptPostProcessor.process("How does this work"), "How does this work?")
        XCTAssertEqual(TranscriptPostProcessor.process("How many tests failed"), "How many tests failed?")
        XCTAssertEqual(TranscriptPostProcessor.process("Where are the logs"), "Where are the logs?")
        XCTAssertEqual(TranscriptPostProcessor.process("Why did it fail"), "Why did it fail?")
        XCTAssertEqual(TranscriptPostProcessor.process("Which branch are we on"), "Which branch are we on?")
        XCTAssertEqual(TranscriptPostProcessor.process("Who owns this ticket"), "Who owns this ticket?")
        XCTAssertEqual(TranscriptPostProcessor.process("When does it run"), "When does it run?")
        XCTAssertEqual(TranscriptPostProcessor.process("Hey, how does this work"), "Hey, how does this work?")
        XCTAssertEqual(TranscriptPostProcessor.process("Wait, is it ready"), "Wait, is it ready?")
        XCTAssertEqual(TranscriptPostProcessor.process("It runs locally, right"), "It runs locally, right?")
        XCTAssertEqual(TranscriptPostProcessor.process("That works, doesn't it"), "That works, doesn't it?")
        XCTAssertEqual(TranscriptPostProcessor.process("It works. Can you check the logs"), "It works. Can you check the logs?")

        // Imperatives and subordinate clauses that start with question-like words must take `.` not `?`
        XCTAssertEqual(TranscriptPostProcessor.process("Do not press F 14"), "Do not press F14.")
        XCTAssertEqual(TranscriptPostProcessor.process("Don't forget to test"), "Don't forget to test.")
        XCTAssertEqual(TranscriptPostProcessor.process("Have a great day"), "Have a great day.")
        XCTAssertEqual(TranscriptPostProcessor.process("When the build finishes, let me know"), "When the build finishes, let me know.")
        XCTAssertEqual(TranscriptPostProcessor.process("What we need is a faster test"), "What we need is a faster test.")
        XCTAssertEqual(TranscriptPostProcessor.process("Where it fails, log an error"), "Where it fails, log an error.")
        XCTAssertEqual(TranscriptPostProcessor.process("Who we pick is up to you"), "Who we pick is up to you.")
    }

    func testRestoreTerminalPunctuationNoDoublePunctuationAndBareTokens() {
        let unchanged = [
            "Already done.",
            "Is it done?",
            "Ship it!",
            "Wait...",
            "Wait…",
            "He said \"hello.\"",
            "Check this (see docs.)",
            "Check this:",
            "F12",
            "ESP32",
            "Command-O",
            "Command-Space",
            "Visit https://example.com",
            "",
            "   ",
        ]
        for input in unchanged {
            XCTAssertEqual(
                TranscriptPostProcessor.restoreTerminalPunctuation(input),
                input,
                "Terminal punctuation stage should not modify: \(input)"
            )
        }
    }

    // MARK: - 8. False Mid-Sentence Capitalization Suppression (R-05 / #65)

    func testSuppressFalseMidSentenceCapitalization() {
        XCTAssertEqual(
            TranscriptPostProcessor.process("I want to check the build And then deploy it"),
            "I want to check the build and then deploy it."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("We can run the tests, But It's still slow"),
            "We can run the tests, but it's still slow."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("Press command oh To open the file"),
            "Press Command-O to open the file."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("Flash the ESP 32 With CoreML On macOS"),
            "Flash the ESP32 with CoreML on macOS."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("Let me check If That works Before We merge"),
            "Let me check if that works before we merge."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("I have A question About The API"),
            "I have a question about the API."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("We Will run the suite And Check the logs"),
            "We will run the suite and check the logs."
        )
    }

    func testSuppressFalseMidSentenceCapitalizationPreservesProperNounsAndTechnicalCasing() {
        XCTAssertEqual(
            TranscriptPostProcessor.process("Ask Sarah If She saw OwO Speak on GitHub."),
            "Ask Sarah if she saw OwO Speak on GitHub."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("In May We shipped Wispr Flow parity on Friday."),
            "In May we shipped Wispr Flow parity on Friday."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("Ask Will to review the PR."),
            "Ask Will to review the PR."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("I think I'm ready And I'll ship it Because I've tested it."),
            "I think I'm ready and I'll ship it because I've tested it."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process(
                "Check camelCase, PascalCase, CoreML, SwiftUI, macOS, OwO, UI, API, ESP32-S3, F14, Command-O, my_This_Var, foo-And-bar, and Sources/OwoSpeakCore/SpeakController.swift For issues."
            ),
            "Check camelCase, PascalCase, CoreML, SwiftUI, macOS, OwO, UI, API, ESP32-S3, F14, Command-O, my_This_Var, foo-And-bar, and Sources/OwoSpeakCore/SpeakController.swift for issues."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("Select Option A Or Plan B in Zone A."),
            "Select Option A or Plan B in Zone A."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("First sentence. And second sentence.\nThen third line.\nNote: This stays capitalized."),
            "First sentence. And second sentence.\nThen third line.\nNote: This stays capitalized."
        )
    }

    // MARK: - 9. Note: and Also note: Lead-Ins (R-05 / #65)

    func testFormatNoteAndAlsoNoteLeadIns() {
        XCTAssertEqual(TranscriptPostProcessor.process("Note, this only runs locally"), "Note: This only runs locally.")
        XCTAssertEqual(TranscriptPostProcessor.process("Note. This only runs locally."), "Note: This only runs locally.")
        XCTAssertEqual(TranscriptPostProcessor.process("note :   check F 14"), "Note: Check F14.")
        XCTAssertEqual(TranscriptPostProcessor.process("Note - check the logs"), "Note: Check the logs.")
        XCTAssertEqual(TranscriptPostProcessor.process("Note — check the logs"), "Note: Check the logs.")
        XCTAssertEqual(TranscriptPostProcessor.process("Note we should test this"), "Note: We should test this.")
        XCTAssertEqual(TranscriptPostProcessor.process("Also note, we need tests"), "Also note: We need tests.")
        XCTAssertEqual(TranscriptPostProcessor.process("Also note. We need tests."), "Also note: We need tests.")
        XCTAssertEqual(TranscriptPostProcessor.process("also note :  this is offline"), "Also note: This is offline.")
        XCTAssertEqual(TranscriptPostProcessor.process("Also note - this is offline"), "Also note: This is offline.")
        XCTAssertEqual(TranscriptPostProcessor.process("Also note we should test ESP 32"), "Also note: We should test ESP32.")
        XCTAssertEqual(
            TranscriptPostProcessor.process("It works. Also note, camelCase stays intact"),
            "It works. Also note: camelCase stays intact."
        )
        XCTAssertEqual(TranscriptPostProcessor.process("Note: owod runs locally"), "Note: owod runs locally.")
        XCTAssertEqual(TranscriptPostProcessor.process("Note: Can you verify this"), "Note: Can you verify this?")
        XCTAssertEqual(TranscriptPostProcessor.process("Note:this is local"), "Note: This is local.")

        // Non-lead-in uses of "note" must not be rewritten with a colon
        XCTAssertEqual(TranscriptPostProcessor.process("Check key: note, value"), "Check key: note, value.")
        XCTAssertEqual(TranscriptPostProcessor.process("Take a note about F 14."), "Take a note about F14.")
        XCTAssertEqual(TranscriptPostProcessor.process("Note that the build passed."), "Note that the build passed.")
        XCTAssertEqual(TranscriptPostProcessor.process("Also note that the build passed."), "Also note that the build passed.")
        XCTAssertEqual(TranscriptPostProcessor.process("Note to self: check logs."), "Note to self: check logs.")
        XCTAssertEqual(TranscriptPostProcessor.process("Note taking works well."), "Note taking works well.")
        XCTAssertEqual(TranscriptPostProcessor.process("Note"), "Note")
    }

    // MARK: - 10. Opt-In Contraction Normalization (R-05 / #65)

    func testNormalizeContractionsOptInDisabledVsEnabled() {
        let defaultCfg = TranscriptPostProcessorConfig()
        XCTAssertFalse(defaultCfg.normalizeContractions, "Contraction normalization must default to false (opt-in)")

        // Disabled (default): informal contractions remain verbatim
        XCTAssertEqual(
            TranscriptPostProcessor.process("I wanna test this and I'm gonna ship it", config: defaultCfg),
            "I wanna test this and I'm gonna ship it."
        )

        // Enabled: informal spoken contractions expand cleanly while standard English contractions and identifiers stay intact
        let enabledCfg = TranscriptPostProcessorConfig(normalizeContractions: true)
        XCTAssertEqual(
            TranscriptPostProcessor.process("I wanna test this", config: enabledCfg),
            "I want to test this."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("I'm gonna check F 14", config: enabledCfg),
            "I'm going to check F14."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("We gotta fix ESP 32", config: enabledCfg),
            "We got to fix ESP32."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("Gonna check the logs", config: enabledCfg),
            "Going to check the logs."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("It's kinda slow and sorta noisy", config: enabledCfg),
            "It's kind of slow and sort of noisy."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("I dunno why it's outta memory", config: enabledCfg),
            "I don't know why it's out of memory."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("Lemme check and gimme a second", config: enabledCfg),
            "Let me check and give me a second."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("I'm tryna see what coulda, woulda, shoulda happened", config: enabledCfg),
            "I'm trying to see what could have, would have, should have happened."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("I don't wanna break it, and that's one gotcha", config: enabledCfg),
            "I don't want to break it, and that's one gotcha."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("Run wanna_build or /tmp/gonna and gonna.txt", config: enabledCfg),
            "Run wanna_build or /tmp/gonna and gonna.txt."
        )
    }

    // MARK: - 11. Real Observed Utterances, Idempotency & Runtime Config Plumbing (R-05 / #65)

    func testRealObservedTranscriptsAndFullPipelineIdempotency() {
        let enabledCfg = TranscriptPostProcessorConfig(normalizeContractions: true)
        let cases: [(input: String, config: TranscriptPostProcessorConfig, expected: String)] = [
            (
                "I wanna bind F 14 on the 3 key pad And Then test command oh",
                enabledCfg,
                "I want to bind F14 on the 3-key pad and then test Command-O."
            ),
            (
                "Note, we're gonna flash the ESP 32 With CoreML On macOS",
                enabledCfg,
                "Note: We're going to flash the ESP32 with CoreML on macOS."
            ),
            (
                "Also note. Can you check camelCase and PascalCase In SpeakController.swift",
                TranscriptPostProcessorConfig(),
                "Also note: Can you check camelCase and PascalCase in SpeakController.swift?"
            ),
            (
                "Do you wanna keep F 15 mapped To command space",
                enabledCfg,
                "Do you want to keep F15 mapped to Command-Space?"
            ),
        ]

        for entry in cases {
            let once = TranscriptPostProcessor.process(entry.input, config: entry.config)
            XCTAssertEqual(once, entry.expected, "Unexpected result for: \(entry.input)")
            let twice = TranscriptPostProcessor.process(once, config: entry.config)
            XCTAssertEqual(twice, entry.expected, "Pipeline must be idempotent for: \(entry.input)")
        }
    }

    func testSpeakRuntimeConfigAndControllerContractionPlumbing() throws {
        // 1. Default config keeps normalizeContractions disabled
        XCTAssertFalse(SpeakRuntimeConfig.defaultConfig.normalizeContractions)
        XCTAssertFalse(SpeakRuntimeConfig.defaultConfig.postProcessorConfig.normalizeContractions)

        // 2. Flat and nested config.get parsing
        let flat = SpeakRuntimeConfig.parse(fromConfigResult: ["speak.normalize_contractions": .bool(true)])
        XCTAssertTrue(flat.normalizeContractions)
        let nested = SpeakRuntimeConfig.parse(fromConfigResult: [
            "config": .object(["speak": .object(["normalize_contractions": .bool(true)])]),
        ])
        XCTAssertTrue(nested.normalizeContractions)

        // 3. Validated updatingSpeakSetting + invalid type rejection
        let dirty = try SpeakRuntimeConfig.defaultConfig.updatingSpeakSetting(
            key: "speak.normalize_contractions",
            value: .bool(true),
            markStandaloneDirty: true
        )
        XCTAssertTrue(dirty.normalizeContractions)
        XCTAssertEqual(dirty.standaloneDirtyKeys, ["speak.normalize_contractions"])
        XCTAssertEqual(dirty.jsonValue(forSpeakKey: "speak.normalize_contractions"), .bool(true))
        XCTAssertThrowsError(
            try SpeakRuntimeConfig.defaultConfig.updatingSpeakSetting(
                key: "speak.normalize_contractions",
                value: .string("true"),
                markStandaloneDirty: false
            )
        )

        // 4. 0600 LKG persistence round-trip and standalone reconciliation
        let tmpRoot = FileManager.default.temporaryDirectory
            .appendingPathComponent("owo-speak-cfg-65-\(UUID().uuidString.lowercased())", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let lkgURL = tmpRoot.appendingPathComponent("lkg-config.json", isDirectory: false)
        try SpeakRuntimeConfig.saveLKG(dirty, to: lkgURL)
        let loaded = try XCTUnwrap(try SpeakRuntimeConfig.loadLKG(from: lkgURL))
        XCTAssertTrue(loaded.normalizeContractions)
        XCTAssertEqual(loaded.standaloneDirtyKeys, ["speak.normalize_contractions"])

        let seedPlan = SpeakRuntimeConfig.reconcileStandalone(localLKG: loaded, remoteConfigResult: [:])
        XCTAssertEqual(seedPlan.entriesToSeed, [SpeakConfigEntry(key: "speak.normalize_contractions", value: .bool(true))])
        XCTAssertTrue(seedPlan.mergedConfig.normalizeContractions)

        let remoteWins = SpeakRuntimeConfig.reconcileStandalone(
            localLKG: loaded,
            remoteConfigResult: ["speak.normalize_contractions": .bool(false)]
        )
        XCTAssertTrue(remoteWins.entriesToSeed.isEmpty)
        XCTAssertFalse(remoteWins.mergedConfig.normalizeContractions)

        // 5. owo-component.json declares speak.normalize_contractions boolean toggle defaulting to false
        let repoRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let rawComponent = try Data(contentsOf: repoRoot.appendingPathComponent("owo-component.json"))
        let compObj = try XCTUnwrap(try JSONDecoder().decode(JSONValue.self, from: rawComponent).objectValue)
        let props = try XCTUnwrap(compObj["settings_meta"]?.objectValue?["properties"]?.objectValue)
        let contractionMeta = try XCTUnwrap(props["speak.normalize_contractions"]?.objectValue)
        XCTAssertEqual(contractionMeta["type"]?.stringValue, "boolean")
        XCTAssertEqual(contractionMeta["default"]?.boolValue, false)

        // 6. SpeakController applies runtime postProcessorConfig to dictation only
        let clock = ManualSpeakClock(initialMs: 1_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot.appendingPathComponent("vault", isDirectory: true), encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: FixtureASREngine(transcript: "I wanna test F 14 And check it"),
            clock: clock
        )
        let samples = (0..<1_600).map { Float(sin(Double($0) * 0.15) * 0.4) }

        // Default off: wanna stays verbatim, F14/casing/punctuation still apply
        _ = try controller.startDictation(activeTarget: "Editor")
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        let offRec = try controller.stopDictation()
        XCTAssertEqual(offRec.text, "I wanna test F14 and check it.")

        // Enabled via setPostProcessorConfig: wanna expands to want to
        controller.setPostProcessorConfig(loaded.postProcessorConfig)
        XCTAssertTrue(controller.currentPostProcessorConfig.normalizeContractions)
        _ = try controller.startDictation(activeTarget: "Editor")
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        let onRec = try controller.stopDictation()
        XCTAssertEqual(onRec.text, "I want to test F14 and check it.")
    }

    // MARK: - 12. Opt-In Disfluency Filter (R-06 / #67)

    func testFilterDisfluenciesOptInDisabledVsEnabled() {
        let defaultCfg = TranscriptPostProcessorConfig()
        XCTAssertFalse(defaultCfg.filterDisfluencies, "Disfluency filtering must default to false (opt-in)")

        // Default off: fillers, stutters, and restarts remain verbatim
        XCTAssertEqual(
            TranscriptPostProcessor.process(
                "Um, I I think we should ship on Monday, or rather Tuesday",
                config: defaultCfg
            ),
            "Um, I I think we should ship on Monday, or rather Tuesday."
        )

        // Enabled: disfluency filter runs before token/chord/contraction/punctuation stages
        let disfluencyCfg = TranscriptPostProcessorConfig(filterDisfluencies: true)
        XCTAssertEqual(
            TranscriptPostProcessor.process(
                "Um, I I think we should ship on Monday, or rather Tuesday",
                config: disfluencyCfg
            ),
            "I think we should ship on Tuesday."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("Um, press command command space", config: disfluencyCfg),
            "Press Command-Space."
        )
        XCTAssertEqual(
            TranscriptPostProcessor.process("Um, note, I I think it works", config: disfluencyCfg),
            "Note: I think it works."
        )

        // Combined with opt-in contraction normalization
        let bothCfg = TranscriptPostProcessorConfig(normalizeContractions: true, filterDisfluencies: true)
        XCTAssertEqual(
            TranscriptPostProcessor.process("Um, I I wanna test F 14", config: bothCfg),
            "I want to test F14."
        )
    }

    func testFilterDisfluenciesStandaloneFillers() {
        // Sentence/line start fillers transfer capitalization and leave no stray punctuation/spaces
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Um, let's check the logs"), "Let's check the logs")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Uh check the logs"), "Check the logs")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Um, uh, we should deploy"), "We should deploy")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Um... let's check"), "Let's check")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Umm, erm, uhh, check this"), "Check this")
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("First sentence. Um, second sentence"),
            "First sentence. Second sentence"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("First line.\nUm, second line"),
            "First line.\nSecond line"
        )
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("um, let's check"), "let's check")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("  Um, let's check"), "  Let's check")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Um, owod is running"), "owod is running")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("(um, check this)"), "(check this)")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Check (um, the logs) now"), "Check (the logs) now")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Check (the logs, um) now"), "Check (the logs) now")

        // Mid-sentence fillers leave no stray commas or double spaces
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I think, um, we should ship"), "I think we should ship")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I think, um, uh, we should ship"), "I think we should ship")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I think um we should ship"), "I think we should ship")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I think, um we should ship"), "I think we should ship")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I think um, we should ship"), "I think we should ship")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Wait, um, what happened"), "Wait, what happened")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Well, uh, that works"), "Well, that works")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Note: um, check logs"), "Note: check logs")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("We tried; uh, it worked"), "We tried; it worked")

        // Trailing and filler-only utterances
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I wanted to check, um."), "I wanted to check.")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Is it ready, uh?"), "Is it ready?")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I wanted to check, um"), "I wanted to check")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I wanted to check um"), "I wanted to check")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Um"), "")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Um, uh."), "")

        // Negative cases: substrings, hyphenated interjections, acronyms, quotes, paths, discourse markers
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("Bring an umbrella and aluminum foil"),
            "Bring an umbrella and aluminum foil"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("Uh-oh, uh-huh, um-hmm"),
            "Uh-oh, uh-huh, um-hmm"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("Go to UM or UH campus"),
            "Go to UM or UH campus"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("She said \"um\" and 'uh' aloud"),
            "She said \"um\" and 'uh' aloud"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("Open um_test, /tmp/um, and um.txt"),
            "Open um_test, /tmp/um, and um.txt"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("Ah, well, like, you know, so it works"),
            "Ah, well, like, you know, so it works"
        )
    }

    func testFilterDisfluenciesImmediateStutters() {
        // Immediate accidental stutters collapse cleanly
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I I think so"), "I think so")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("the the file"), "the file")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("The the file"), "The file")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("the The file"), "the file")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("a a bug"), "a bug")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("we we should ship"), "we should ship")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I'm I'm ready"), "I'm ready")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("it's it's fine"), "it's fine")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("press command command space"), "press command space")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I, um, I think so"), "I think so")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("the, uh, the server"), "the server")

        // Negative cases: valid English doublings, emphasis, triplets, quotes, lists, numbers, spelled acronyms
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("She had had enough"), "She had had enough")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I know that that works"), "I know that that works")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("He gave her her book"), "He gave her her book")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I told you you could go"), "I told you you could go")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Test test test"), "Test test test")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("go go go"), "go go go")
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("He typed \"the the\" and \"I I\" as examples"),
            "He typed \"the the\" and \"I I\" as examples"
        )
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Say \"Test test test\""), "Say \"Test test test\"")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("It is very very fast"), "It is very very fast")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("That was really really good"), "That was really really good")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("No no I got it"), "No no I got it")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Wait wait stop"), "Wait wait stop")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Ha ha bye bye"), "Ha ha bye bye")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("No, no, wait, wait"), "No, no, wait, wait")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("test, test"), "test, test")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("My vision is 20 20"), "My vision is 20 20")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("It is fifty fifty"), "It is fifty fifty")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Code one one two"), "Code one one two")
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("Use H T T P and C S S over S S H"),
            "Use H T T P and C S S over S S H"
        )
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Ask Will will he join"), "Ask Will will he join")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Compare foo_foo and a/a"), "Compare foo_foo and a/a")
    }

    func testFilterDisfluenciesSimpleRestarts() {
        // `or rather` self-corrections
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Send it to Bob, or rather Alice"), "Send it to Alice")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Send it to Bob, or rather, Alice"), "Send it to Alice")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Meet on Tuesday, or rather Wednesday"), "Meet on Wednesday")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Deploy to staging or rather production"), "Deploy to production")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("We need three, or rather four servers"), "We need four servers")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Tuesday, or rather Wednesday"), "Wednesday")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Use a list, or rather a set"), "Use a set")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Use an array, or rather a map"), "Use a map")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Check the client, or rather the server"), "Check the server")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Ship on Monday, or rather on Tuesday"), "Ship on Tuesday")
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("We should ship, or rather we should wait"),
            "We should wait"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("First we test, and then we deploy to staging, or rather production"),
            "First we test, and then we deploy to production"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("Check the logs on the client, or rather the server"),
            "Check the logs on the server"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("Deploy to foo-bar, or rather baz-qux"),
            "Deploy to baz-qux"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("Open main.swift, or rather app.swift"),
            "Open app.swift"
        )

        // `I mean` self-corrections
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Meet at 3, I mean 4"), "Meet at 4")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Meet at 3 I mean 4"), "Meet at 4")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Call Bob, I mean Alice"), "Call Alice")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Use a list, I mean a set"), "Use a set")
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("Open the left tab, I mean the right tab"),
            "Open the right tab"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("Push to main, I mean, uh, staging"),
            "Push to staging"
        )

        // Negative cases: legitimate discourse uses, literal verb `mean`, trailing markers, quotes
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("I mean, that makes sense"),
            "I mean, that makes sense"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("I mean it works fine"),
            "I mean it works fine"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("Or rather, let's wait until tomorrow"),
            "Or rather, let's wait until tomorrow"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("Well, I mean, it's complicated"),
            "Well, I mean, it's complicated"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("Yeah, I mean, we could try that"),
            "Yeah, I mean, we could try that"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("I know, I mean, it's hard"),
            "I know, I mean, it's hard"
        )
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("You know what I mean"), "You know what I mean")
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("That's not what I mean by that"),
            "That's not what I mean by that"
        )
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("Sometimes I mean one thing and say another"),
            "Sometimes I mean one thing and say another"
        )
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I mean to finish today"), "I mean to finish today")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I mean no harm"), "I mean no harm")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("I mean it"), "I mean it")
        XCTAssertEqual(TranscriptPostProcessor.filterDisfluencies("Let's check, or rather."), "Let's check, or rather.")
        XCTAssertEqual(
            TranscriptPostProcessor.filterDisfluencies("He said \"go, or rather stop\" and \"Bob, I mean Alice\""),
            "He said \"go, or rather stop\" and \"Bob, I mean Alice\""
        )
    }

    func testFilterDisfluenciesIdempotencyAndRuntimeConfigPlumbing() throws {
        let cfg = TranscriptPostProcessorConfig(normalizeContractions: true, filterDisfluencies: true)
        let utterances: [(input: String, expected: String)] = [
            (
                "Um, I, uh, I wanna deploy to staging, or rather production",
                "I want to deploy to production."
            ),
            (
                "Uh, press command command oh on the the ESP 32",
                "Press Command-O on the ESP32."
            ),
            (
                "Wait, um, did you say had had or that that",
                "Wait, did you say had had or that that?"
            ),
        ]
        for entry in utterances {
            let once = TranscriptPostProcessor.process(entry.input, config: cfg)
            XCTAssertEqual(once, entry.expected, "Unexpected result for: \(entry.input)")
            let twice = TranscriptPostProcessor.process(once, config: cfg)
            XCTAssertEqual(twice, entry.expected, "Pipeline must be idempotent for: \(entry.input)")
        }

        // 1. Default runtime config keeps filterDisfluencies disabled
        XCTAssertFalse(SpeakRuntimeConfig.defaultConfig.filterDisfluencies)
        XCTAssertFalse(SpeakRuntimeConfig.defaultConfig.postProcessorConfig.filterDisfluencies)

        // 2. Flat and nested config.get parsing
        let flat = SpeakRuntimeConfig.parse(fromConfigResult: ["speak.filter_disfluencies": .bool(true)])
        XCTAssertTrue(flat.filterDisfluencies)
        let nested = SpeakRuntimeConfig.parse(fromConfigResult: [
            "config": .object(["speak": .object(["filter_disfluencies": .bool(true)])]),
        ])
        XCTAssertTrue(nested.filterDisfluencies)

        // 3. Validated updatingSpeakSetting + invalid type rejection
        let dirty = try SpeakRuntimeConfig.defaultConfig.updatingSpeakSetting(
            key: "speak.filter_disfluencies",
            value: .bool(true),
            markStandaloneDirty: true
        )
        XCTAssertTrue(dirty.filterDisfluencies)
        XCTAssertEqual(dirty.standaloneDirtyKeys, ["speak.filter_disfluencies"])
        XCTAssertEqual(dirty.jsonValue(forSpeakKey: "speak.filter_disfluencies"), .bool(true))
        XCTAssertThrowsError(
            try SpeakRuntimeConfig.defaultConfig.updatingSpeakSetting(
                key: "speak.filter_disfluencies",
                value: .string("true"),
                markStandaloneDirty: false
            )
        )

        // 4. 0600 LKG persistence round-trip and standalone reconciliation
        let tmpRoot = FileManager.default.temporaryDirectory
            .appendingPathComponent("owo-speak-cfg-67-\(UUID().uuidString.lowercased())", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmpRoot) }
        let lkgURL = tmpRoot.appendingPathComponent("lkg-config.json", isDirectory: false)
        try SpeakRuntimeConfig.saveLKG(dirty, to: lkgURL)
        let loaded = try XCTUnwrap(try SpeakRuntimeConfig.loadLKG(from: lkgURL))
        XCTAssertTrue(loaded.filterDisfluencies)
        XCTAssertEqual(loaded.standaloneDirtyKeys, ["speak.filter_disfluencies"])

        let seedPlan = SpeakRuntimeConfig.reconcileStandalone(localLKG: loaded, remoteConfigResult: [:])
        XCTAssertEqual(seedPlan.entriesToSeed, [SpeakConfigEntry(key: "speak.filter_disfluencies", value: .bool(true))])
        XCTAssertTrue(seedPlan.mergedConfig.filterDisfluencies)

        let remoteWins = SpeakRuntimeConfig.reconcileStandalone(
            localLKG: loaded,
            remoteConfigResult: ["speak.filter_disfluencies": .bool(false)]
        )
        XCTAssertTrue(remoteWins.entriesToSeed.isEmpty)
        XCTAssertFalse(remoteWins.mergedConfig.filterDisfluencies)

        // 5. owo-component.json declares speak.filter_disfluencies boolean toggle defaulting to false
        let repoRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let rawComponent = try Data(contentsOf: repoRoot.appendingPathComponent("owo-component.json"))
        let compObj = try XCTUnwrap(try JSONDecoder().decode(JSONValue.self, from: rawComponent).objectValue)
        let props = try XCTUnwrap(compObj["settings_meta"]?.objectValue?["properties"]?.objectValue)
        let disfluencyMeta = try XCTUnwrap(props["speak.filter_disfluencies"]?.objectValue)
        XCTAssertEqual(disfluencyMeta["type"]?.stringValue, "boolean")
        XCTAssertEqual(disfluencyMeta["default"]?.boolValue, false)

        // 6. SpeakController applies runtime filterDisfluencies to dictation only (meetings stay verbatim)
        let clock = ManualSpeakClock(initialMs: 1_000)
        let coordinator = HardMuteCoordinator(broker: MockHardwareOverlayBroker(), clock: clock, config: try OverlayLeaseConfig())
        let vault = try SpeakVault(rootDirectory: tmpRoot.appendingPathComponent("vault", isDirectory: true), encrypt: false, keyStore: InMemoryKeyStore())
        let audio = FixtureAudioCaptureSource()
        let controller = SpeakController(
            vault: vault,
            hardMute: coordinator,
            audioSource: audio,
            asrEngine: FixtureASREngine(transcript: "Um, I I think we should use Bob, or rather Alice"),
            clock: clock
        )
        let samples = (0..<1_600).map { Float(sin(Double($0) * 0.15) * 0.4) }

        // Default off: disfluencies remain verbatim
        _ = try controller.startDictation(activeTarget: "Editor")
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        let offRec = try controller.stopDictation()
        XCTAssertEqual(offRec.text, "Um, I I think we should use Bob, or rather Alice.")

        // Enabled via setPostProcessorConfig: disfluencies stripped on dictation
        controller.setPostProcessorConfig(loaded.postProcessorConfig)
        XCTAssertTrue(controller.currentPostProcessorConfig.filterDisfluencies)
        _ = try controller.startDictation(activeTarget: "Editor")
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        let onRec = try controller.stopDictation()
        XCTAssertEqual(onRec.text, "I think we should use Alice.")

        // Meeting transcript stays verbatim even when filterDisfluencies is enabled
        _ = try controller.startMeeting(title: "Sync")
        audio.feed(frame: AudioFrame(samples: samples, sampleRateHz: 16_000))
        let meetingRec = try controller.stopMeeting()
        XCTAssertEqual(meetingRec.text, "Um, I I think we should use Bob, or rather Alice")
    }
}
