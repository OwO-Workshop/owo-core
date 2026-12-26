import Darwin
import Foundation
import OwoSpeakCore
import Speech
import XCTest

final class SpeakGlossaryTests: XCTestCase {
    private func makeSecureTempDir(_ prefix: String) throws -> URL {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("\(prefix)-\(UUID().uuidString.lowercased())", isDirectory: true)
        try SpeakPathPolicy.ensureSecureDirectory(dir.path)
        return dir
    }

    func testDefaultGlossaryContainsCoreTermsWithoutDuplicates() {
        let defaults = SpeakGlossary.defaultTerms
        XCTAssertFalse(defaults.isEmpty)

        let requiredTerms = [
            "OwO",
            "OwO Speak",
            "OwO Mux",
            "Wooting UwU",
            "ESP32",
            "UI",
            "owod",
            "owo-ctl",
            "CoreML",
        ]
        for term in requiredTerms {
            XCTAssertTrue(defaults.contains(term), "default glossary missing required term '\(term)'")
        }

        let lowercased = defaults.map { $0.lowercased() }
        XCTAssertEqual(Set(lowercased).count, defaults.count, "default glossary must not contain case-insensitive duplicates")
        XCTAssertTrue(defaults.allSatisfy { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty })
    }

    func testParseTermsHandlesCommentsBlankLinesTrimmingBOMAndControlChars() throws {
        let raw = "\u{FEFF}# Header comment\n\n  OwO Speak  \r\n\t# indented comment\nCustomTerm\n   \nBad\u{0007}BellTerm\n\(String(repeating: "a", count: SpeakGlossary.maxTermLength + 1))\nFinal Phrase\n"
        let parsed = try SpeakGlossary.parseTerms(from: Data(raw.utf8))
        XCTAssertEqual(parsed, ["OwO Speak", "CustomTerm", "Final Phrase"])
    }

    func testParseTermsRejectsInvalidUTF8AndNullBytes() {
        let invalidUTF8 = Data([0xFF, 0xFE, 0x80, 0x81])
        XCTAssertThrowsError(try SpeakGlossary.parseTerms(from: invalidUTF8)) { error in
            XCTAssertEqual(error as? SpeakGlossary.ParseError, .invalidUTF8)
        }

        let withNull = Data("OwO\0Speak\n".utf8)
        XCTAssertThrowsError(try SpeakGlossary.parseTerms(from: withNull)) { error in
            XCTAssertEqual(error as? SpeakGlossary.ParseError, .containsNullByte)
        }
    }

    func testMergedTermsDeduplicatesCaseInsensitivelyPreservingOrderAndCap() {
        let merged = SpeakGlossary.mergedTerms(
            defaults: ["OwO Speak", "ESP32", "UI"],
            userTerms: ["owo speak", "esp32", "MyCustomChip", "mycustomchip", "  Another Term  ", ""],
            maxCount: 10
        )
        XCTAssertEqual(merged, ["OwO Speak", "ESP32", "UI", "MyCustomChip", "Another Term"])

        let capped = SpeakGlossary.mergedTerms(
            defaults: ["A", "B", "C"],
            userTerms: ["D", "E"],
            maxCount: 4
        )
        XCTAssertEqual(capped, ["A", "B", "C", "D"])
    }

    func testLoadContextualStringsMergesValid0600UserGlossaryIn0700Dir() throws {
        let owoHome = try makeSecureTempDir("glossary-valid-home")
        defer { try? FileManager.default.removeItem(at: owoHome) }

        let glossaryURL = SpeakGlossary.defaultGlossaryURL(environment: ["OWO_HOME": owoHome.path])
        let content = """
        # Custom personal domain terms
        owo speak
        Wooting 60HE
        ZMK Firmware
        zmk firmware
        """
        try SpeakVault.atomicWrite0600(data: Data(content.utf8), to: glossaryURL)

        let loaded = SpeakGlossary.loadContextualStrings(environment: ["OWO_HOME": owoHome.path])
        XCTAssertTrue(loaded.contains("OwO Speak"))
        XCTAssertFalse(loaded.contains("owo speak"), "case-insensitive duplicate must preserve canonical default")
        XCTAssertTrue(loaded.contains("Wooting 60HE"))
        XCTAssertTrue(loaded.contains("ZMK Firmware"))
        XCTAssertEqual(loaded.count, SpeakGlossary.defaultTerms.count + 2)
    }

    func testLoadContextualStringsFallsBackCleanlyWhenMissingEmptyOrMalformed() throws {
        let owoHome = try makeSecureTempDir("glossary-fallback-home")
        defer { try? FileManager.default.removeItem(at: owoHome) }

        // 1. Missing directory and file -> default terms.
        let missing = SpeakGlossary.loadContextualStrings(environment: ["OWO_HOME": owoHome.path])
        XCTAssertEqual(missing, SpeakGlossary.defaultTerms)

        let glossaryURL = SpeakGlossary.defaultGlossaryURL(environment: ["OWO_HOME": owoHome.path])

        // 2. Empty / comments-only file -> default terms.
        try SpeakVault.atomicWrite0600(data: Data("# only comments\n\n   \n".utf8), to: glossaryURL)
        XCTAssertEqual(
            SpeakGlossary.loadContextualStrings(environment: ["OWO_HOME": owoHome.path]),
            SpeakGlossary.defaultTerms
        )

        // 3. Invalid UTF-8 bytes -> graceful fallback to defaults.
        try SpeakVault.atomicWrite0600(data: Data([0xFF, 0xFE, 0x80, 0x81]), to: glossaryURL)
        XCTAssertEqual(
            SpeakGlossary.loadContextualStrings(environment: ["OWO_HOME": owoHome.path]),
            SpeakGlossary.defaultTerms
        )

        // 4. NUL byte in file -> graceful fallback to defaults.
        try SpeakVault.atomicWrite0600(data: Data("OwO\0Speak\n".utf8), to: glossaryURL)
        XCTAssertEqual(
            SpeakGlossary.loadContextualStrings(environment: ["OWO_HOME": owoHome.path]),
            SpeakGlossary.defaultTerms
        )

        // 5. Oversized file (> maxGlossaryBytes) -> graceful fallback to defaults.
        let oversized = Data(repeating: UInt8(ascii: "a"), count: SpeakGlossary.maxGlossaryBytes + 1)
        try SpeakVault.atomicWrite0600(data: oversized, to: glossaryURL)
        XCTAssertEqual(
            SpeakGlossary.loadContextualStrings(environment: ["OWO_HOME": owoHome.path]),
            SpeakGlossary.defaultTerms
        )
    }

    func testLoadContextualStringsRejectsSymlinksAndInsecurePermissionsFailClosed() throws {
        let owoHome = try makeSecureTempDir("glossary-sec-home")
        let outsideDir = try makeSecureTempDir("glossary-sec-outside")
        defer {
            try? FileManager.default.removeItem(at: owoHome)
            try? FileManager.default.removeItem(at: outsideDir)
        }

        let speakDir = owoHome
            .appendingPathComponent("products", isDirectory: true)
            .appendingPathComponent("speak", isDirectory: true)
        try SpeakPathPolicy.ensureSecureDirectory(speakDir.path)
        let glossaryURL = speakDir.appendingPathComponent(SpeakGlossary.glossaryFileName, isDirectory: false)

        // 1. Insecure 0644 file permissions -> rejected, falls back to defaults.
        try SpeakVault.atomicWrite0600(data: Data("UntrustedPermTerm\n".utf8), to: glossaryURL)
        XCTAssertEqual(Darwin.chmod(glossaryURL.path, 0o644), 0)
        let fromInsecureFile = SpeakGlossary.loadContextualStrings(from: glossaryURL)
        XCTAssertEqual(fromInsecureFile, SpeakGlossary.defaultTerms)
        XCTAssertFalse(fromInsecureFile.contains("UntrustedPermTerm"))

        // 2. Insecure 0755 parent directory -> rejected, falls back to defaults.
        XCTAssertEqual(Darwin.chmod(glossaryURL.path, 0o600), 0)
        XCTAssertEqual(Darwin.chmod(speakDir.path, 0o755), 0)
        let fromInsecureDir = SpeakGlossary.loadContextualStrings(from: glossaryURL)
        XCTAssertEqual(fromInsecureDir, SpeakGlossary.defaultTerms)
        XCTAssertFalse(fromInsecureDir.contains("UntrustedPermTerm"))
        XCTAssertEqual(Darwin.chmod(speakDir.path, 0o700), 0)

        // 3. Symlinked glossary file -> rejected, falls back to defaults.
        try FileManager.default.removeItem(at: glossaryURL)
        let realTarget = outsideDir.appendingPathComponent("target.txt", isDirectory: false)
        try SpeakVault.atomicWrite0600(data: Data("SymlinkedTerm\n".utf8), to: realTarget)
        try FileManager.default.createSymbolicLink(at: glossaryURL, withDestinationURL: realTarget)
        let fromSymlink = SpeakGlossary.loadContextualStrings(from: glossaryURL)
        XCTAssertEqual(fromSymlink, SpeakGlossary.defaultTerms)
        XCTAssertFalse(fromSymlink.contains("SymlinkedTerm"))

        // 4. Symlinked parent directory -> rejected, falls back to defaults.
        let realSpeakDir = outsideDir.appendingPathComponent("real-speak", isDirectory: true)
        try SpeakPathPolicy.ensureSecureDirectory(realSpeakDir.path)
        let nestedGlossary = realSpeakDir.appendingPathComponent(SpeakGlossary.glossaryFileName, isDirectory: false)
        try SpeakVault.atomicWrite0600(data: Data("AncestorSymlinkTerm\n".utf8), to: nestedGlossary)
        let symlinkParent = owoHome.appendingPathComponent("linked-speak", isDirectory: true)
        try FileManager.default.createSymbolicLink(at: symlinkParent, withDestinationURL: realSpeakDir)
        let fromSymlinkParent = SpeakGlossary.loadContextualStrings(
            from: symlinkParent.appendingPathComponent(SpeakGlossary.glossaryFileName, isDirectory: false)
        )
        XCTAssertEqual(fromSymlinkParent, SpeakGlossary.defaultTerms)
        XCTAssertFalse(fromSymlinkParent.contains("AncestorSymlinkTerm"))
    }

    func testAppleOnDeviceASREngineMakeRecognitionRequestConfiguresDictationHintAndContextualStrings() {
        let customTerms = SpeakGlossary.mergedTerms(
            defaults: SpeakGlossary.defaultTerms,
            userTerms: ["OwO Custom Signal"]
        )
        let request = AppleOnDeviceASREngine.makeRecognitionRequest(contextualStrings: customTerms)
        XCTAssertTrue(request.requiresOnDeviceRecognition)
        XCTAssertTrue(request.shouldReportPartialResults)
        XCTAssertTrue(request.addsPunctuation)
        XCTAssertEqual(request.taskHint, .dictation)
        XCTAssertEqual(request.contextualStrings, customTerms)
        XCTAssertTrue(request.contextualStrings.contains("OwO Speak"))
        XCTAssertTrue(request.contextualStrings.contains("OwO Custom Signal"))

        let defaultRequest = AppleOnDeviceASREngine.makeRecognitionRequest()
        XCTAssertEqual(defaultRequest.taskHint, .dictation)
        XCTAssertTrue(defaultRequest.requiresOnDeviceRecognition)
        XCTAssertTrue(defaultRequest.contextualStrings.contains("OwO Speak"))
        XCTAssertTrue(defaultRequest.contextualStrings.contains("ESP32"))
    }
}
