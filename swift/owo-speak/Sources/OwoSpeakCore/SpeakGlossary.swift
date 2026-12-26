import Darwin
import Foundation

/// Built-in default and optional user-extensible vocabulary hints for on-device Apple ASR
/// (`SFSpeechAudioBufferRecognitionRequest.contextualStrings`).
///
/// Optional user glossary file: `~/.owo/products/speak/glossary.txt` (`0700` dir, `0600` file).
/// Format: UTF-8 plain text, one term or phrase per line (`#` comments and blank lines ignored).
public enum SpeakGlossary {
    public static let glossaryFileName = "glossary.txt"
    public static let maxGlossaryBytes = 64 * 1024
    public static let maxTermLength = 128
    public static let maxContextualStrings = 256

    /// Focused built-in OwO, hardware, and technical terms (zero personal/machine paths per ADR-0002).
    public static let defaultTerms: [String] = [
        // OwO ecosystem & hardware
        "OwO",
        "OwO Speak",
        "OwO Mux",
        "OwO Workshop",
        "owod",
        "owo-ctl",
        "Wooting",
        "Wooting UwU",
        "UwU",
        "ESP32",
        "Wispr Flow",
        // Core acronyms & Apple Silicon / macOS stack
        "UI",
        "UX",
        "API",
        "CLI",
        "CPU",
        "GPU",
        "ANE",
        "CoreML",
        "Swift",
        "SwiftUI",
        "macOS",
        "Xcode",
        "Keychain",
        "Homebrew",
        "Tailscale",
        // Audio / ASR / IPC / systems terms
        "ASR",
        "VAD",
        "PCM",
        "WAV",
        "XPC",
        "TCC",
        "SHM",
        "RMS",
        "AF_UNIX",
        "MCP",
        // Common developer terms
        "GitHub",
        "JSON",
        "YAML",
        "TOML",
        "SQL",
        "SQLite",
        "PostgreSQL",
        "SSH",
        "OAuth",
        "Rust",
        "TypeScript",
        "Docker",
        "Kubernetes",
        "UUID",
        "UTF-8",
        "AES-256-GCM",
    ]

    public enum ParseError: Error, Sendable, Equatable {
        case invalidUTF8
        case containsNullByte
    }

    public static func defaultGlossaryURL(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        SpeakPathPolicy.resolveOWOHome(environment: environment)
            .appendingPathComponent("products", isDirectory: true)
            .appendingPathComponent("speak", isDirectory: true)
            .appendingPathComponent(glossaryFileName, isDirectory: false)
    }

    /// Pure parser for UTF-8 line-delimited glossary bytes (`#` comments, blank lines, and invalid lines ignored).
    public static func parseTerms(from data: Data) throws -> [String] {
        guard !data.contains(0) else {
            throw ParseError.containsNullByte
        }
        guard let text = String(data: data, encoding: .utf8) else {
            throw ParseError.invalidUTF8
        }
        return parseTerms(from: text)
    }

    /// Pure parser for UTF-8 line-delimited glossary text.
    public static func parseTerms(from text: String) -> [String] {
        let normalized = text.hasPrefix("\u{FEFF}") ? String(text.dropFirst()) : text
        return normalized
            .split(whereSeparator: \.isNewline)
            .compactMap { rawLine in
                let trimmed = rawLine.trimmingCharacters(in: .whitespaces)
                guard !trimmed.isEmpty, !trimmed.hasPrefix("#") else { return nil }
                guard trimmed.count <= maxTermLength else { return nil }
                let hasControl = trimmed.unicodeScalars.contains { $0.value < 0x20 || $0.value == 0x7F }
                guard !hasControl else { return nil }
                return trimmed
            }
    }

    /// Deterministically merges `defaults` and `userTerms`, deduplicating case-insensitively while preserving order.
    public static func mergedTerms(
        defaults: [String] = defaultTerms,
        userTerms: [String],
        maxCount: Int = maxContextualStrings
    ) -> [String] {
        let cap = max(0, maxCount)
        guard cap > 0 else { return [] }
        var seen = Set<String>()
        var result: [String] = []
        result.reserveCapacity(min(cap, defaults.count + userTerms.count))
        for raw in defaults + userTerms {
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty, trimmed.count <= maxTermLength else { continue }
            if seen.insert(trimmed.lowercased()).inserted {
                result.append(trimmed)
                if result.count >= cap { break }
            }
        }
        return result
    }

    /// Loads `defaultTerms` merged with optional `~/.owo/products/speak/glossary.txt`.
    /// Enforces `0700` directory, `0600` file, and symlink-safe reads; degrades cleanly to `defaultTerms` on failure.
    public static func loadContextualStrings(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> [String] {
        loadContextualStrings(from: defaultGlossaryURL(environment: environment))
    }

    /// Loads `defaultTerms` merged with an optional user glossary at `url` (`0700` dir, `0600` file, symlink-safe).
    /// Degrades cleanly to `defaultTerms` if missing, empty, insecure, symlinked, or malformed.
    public static func loadContextualStrings(from url: URL) -> [String] {
        do {
            let data = try SpeakVault.safeReadNoFollow(
                at: url,
                maxBytes: maxGlossaryBytes,
                requirePrivateOwnerOnly: true
            )
            try SpeakPathPolicy.verifySecureDirectory(url.deletingLastPathComponent().path)
            let userTerms = try parseTerms(from: data)
            return mergedTerms(defaults: defaultTerms, userTerms: userTerms)
        } catch OwoeVaultError.ioError(_, let code) where code == ENOENT || code == ENOTDIR {
            return defaultTerms
        } catch {
            let msg = "[owo-speak] WARNING: ignoring user glossary '\(url.lastPathComponent)' (\(error)); using built-in defaults.\n"
            FileHandle.standardError.write(Data(msg.utf8))
            return defaultTerms
        }
    }
}
