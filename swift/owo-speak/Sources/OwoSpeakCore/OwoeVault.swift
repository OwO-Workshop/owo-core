import CryptoKit
import Darwin
import Foundation
import Security

/// Typed errors for `.owoe` encryption and local `0600` vault storage.
public enum OwoeVaultError: Error, Sendable, Equatable, CustomStringConvertible {
    case invalidRecordID(String)
    case invalidKeyLength(actual: Int, expected: Int)
    case legacyOWOTFormatRejected
    case invalidMagic
    case unsupportedVersion(UInt16)
    case unsupportedAlgorithm(UInt8)
    case truncatedEnvelope(Int)
    case authenticationFailed
    case keychainError(status: OSStatus)
    case symlinkRefused(String)
    case ioError(context: String, code: Int32)
    case recordNotFound(String)

    public var description: String {
        switch self {
        case .invalidRecordID(let id): return "invalid record_id '\(id)'"
        case .invalidKeyLength(let actual, let expected):
            return "invalid master key length \(actual) (expected \(expected))"
        case .legacyOWOTFormatRejected: return "legacy OWOT envelope format is rejected fail-closed"
        case .invalidMagic: return "invalid .owoe magic header"
        case .unsupportedVersion(let v): return "unsupported .owoe format version \(v)"
        case .unsupportedAlgorithm(let a): return "unsupported .owoe algorithm id \(a)"
        case .truncatedEnvelope(let len): return "truncated .owoe envelope (\(len) bytes)"
        case .authenticationFailed: return ".owoe AES-256-GCM authentication or AAD verification failed"
        case .keychainError(let status): return "Data Protection Keychain error (OSStatus=\(status))"
        case .symlinkRefused(let path): return "symlink refused at '\(path)'"
        case .ioError(let ctx, let code):
            return "vault I/O error in \(ctx): errno=\(code) (\(String(cString: strerror(code))))"
        case .recordNotFound(let id): return "record '\(id)' not found"
        }
    }
}

/// Injectable 256-bit master key store so tests verify full `.owoe` crypto without Keychain UI popups.
public protocol KeyStore: Sendable {
    func getOrCreateMasterKey() throws -> Data
    func loadMasterKey() throws -> Data?
}

/// Deterministic in-memory `KeyStore` for unit and integration tests.
public final class InMemoryKeyStore: KeyStore, @unchecked Sendable {
    private let lock = NSLock()
    private var keyData: Data?

    public init(initialKey: Data? = nil) {
        self.keyData = initialKey
    }

    public func getOrCreateMasterKey() throws -> Data {
        try lock.withLock {
            if let existing = keyData {
                guard existing.count == OwoeCipher.masterKeyLen else {
                    throw OwoeVaultError.invalidKeyLength(actual: existing.count, expected: OwoeCipher.masterKeyLen)
                }
                return existing
            }
            let generated = SymmetricKey(size: .bits256).withUnsafeBytes { Data($0) }
            keyData = generated
            return generated
        }
    }

    public func loadMasterKey() throws -> Data? {
        lock.withLock { keyData }
    }
}

/// macOS Data Protection Keychain store (`kSecUseDataProtectionKeychain`, `kSecAttrAccessibleWhenUnlockedThisDeviceOnly`).
public final class DataProtectionKeychainKeyStore: KeyStore {
    public let service: String
    public let account: String

    public init(
        service: String = "dev.owo-workshop.owo-speak-v2",
        account: String = "transcript-master-key-v1"
    ) {
        self.service = service
        self.account = account
    }

    public func getOrCreateMasterKey() throws -> Data {
        if let existing = try loadMasterKey() {
            return existing
        }
        let generated = SymmetricKey(size: .bits256).withUnsafeBytes { Data($0) }
        let query: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: service,
            kSecAttrAccount: account,
            kSecUseDataProtectionKeychain: true,
            kSecAttrAccessible: kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
            kSecValueData: generated,
        ]
        let status = SecItemAdd(query as CFDictionary, nil)
        if status == errSecDuplicateItem, let existing = try loadMasterKey() {
            return existing
        }
        guard status == errSecSuccess else {
            throw OwoeVaultError.keychainError(status: status)
        }
        return generated
    }

    public func loadMasterKey() throws -> Data? {
        let query: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: service,
            kSecAttrAccount: account,
            kSecUseDataProtectionKeychain: true,
            kSecReturnData: true,
            kSecMatchLimit: kSecMatchLimitOne,
        ]
        var item: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &item)
        if status == errSecItemNotFound {
            return nil
        }
        guard status == errSecSuccess, let data = item as? Data else {
            throw OwoeVaultError.keychainError(status: status)
        }
        guard data.count == OwoeCipher.masterKeyLen else {
            throw OwoeVaultError.invalidKeyLength(actual: data.count, expected: OwoeCipher.masterKeyLen)
        }
        return data
    }
}

/// Wire-compatible `owoe-v1` `AES-256-GCM` authenticated container (`OwO-Workshop/owo-speak` `crypto.rs` parity).
public enum OwoeCipher {
    public static let magic = Data("OWOE".utf8)
    public static let legacyOWOTMagic = Data("OWOT".utf8)
    public static let formatVersion: UInt16 = 1
    public static let algAES256GCM: UInt8 = 1
    public static let defaultKeyID: UInt8 = 1
    public static let nonceLen = 12
    public static let tagLen = 16
    public static let masterKeyLen = 32
    public static let headerLen = 20
    public static let minEnvelopeLen = headerLen + tagLen
    private static let aadPrefix = Data("OWOE-AAD".utf8)

    public static func validateRecordID(_ recordID: String) throws {
        let bytes = Array(recordID.utf8)
        guard !bytes.isEmpty, bytes.count <= 256 else {
            throw OwoeVaultError.invalidRecordID(recordID)
        }
        if bytes.contains(where: { $0 == 0 || $0 < 0x20 || $0 == 0x7F }) {
            throw OwoeVaultError.invalidRecordID(recordID)
        }
    }

    public static func buildAAD(
        recordID: String,
        formatVersion: UInt16 = Self.formatVersion,
        algID: UInt8 = Self.algAES256GCM,
        keyID: UInt8 = Self.defaultKeyID
    ) throws -> Data {
        try validateRecordID(recordID)
        let idBytes = Data(recordID.utf8)
        var aad = Data(capacity: aadPrefix.count + 2 + 1 + 1 + 4 + idBytes.count)
        aad.append(aadPrefix)
        var verBE = formatVersion.bigEndian
        withUnsafeBytes(of: &verBE) { aad.append(contentsOf: $0) }
        aad.append(algID)
        aad.append(keyID)
        var idLenBE = UInt32(idBytes.count).bigEndian
        withUnsafeBytes(of: &idLenBE) { aad.append(contentsOf: $0) }
        aad.append(idBytes)
        return aad
    }

    public static func encrypt(plaintext: Data, recordID: String, keyData: Data) throws -> Data {
        guard keyData.count == masterKeyLen else {
            throw OwoeVaultError.invalidKeyLength(actual: keyData.count, expected: masterKeyLen)
        }
        let aad = try buildAAD(recordID: recordID)
        let key = SymmetricKey(data: keyData)
        let nonce = AES.GCM.Nonce()
        let sealed = try AES.GCM.seal(plaintext, using: key, nonce: nonce, authenticating: aad)

        var out = Data(capacity: headerLen + sealed.ciphertext.count + tagLen)
        out.append(magic)
        var verBE = formatVersion.bigEndian
        withUnsafeBytes(of: &verBE) { out.append(contentsOf: $0) }
        out.append(algAES256GCM)
        out.append(defaultKeyID)
        out.append(contentsOf: nonce)
        out.append(sealed.ciphertext)
        out.append(sealed.tag)
        return out
    }

    public static func decrypt(envelope: Data, recordID: String, keyData: Data) throws -> Data {
        guard keyData.count == masterKeyLen else {
            throw OwoeVaultError.invalidKeyLength(actual: keyData.count, expected: masterKeyLen)
        }
        guard envelope.count >= 4 else {
            throw OwoeVaultError.truncatedEnvelope(envelope.count)
        }
        let prefix4 = envelope.prefix(4)
        if prefix4 == legacyOWOTMagic {
            throw OwoeVaultError.legacyOWOTFormatRejected
        }
        guard prefix4 == magic else {
            throw OwoeVaultError.invalidMagic
        }
        guard envelope.count >= minEnvelopeLen else {
            throw OwoeVaultError.truncatedEnvelope(envelope.count)
        }

        let start = envelope.startIndex
        let ver = (UInt16(envelope[start + 4]) << 8) | UInt16(envelope[start + 5])
        guard ver == formatVersion else {
            throw OwoeVaultError.unsupportedVersion(ver)
        }
        let algID = envelope[start + 6]
        guard algID == algAES256GCM else {
            throw OwoeVaultError.unsupportedAlgorithm(algID)
        }
        let keyID = envelope[start + 7]
        let nonceBytes = envelope[(start + 8)..<(start + headerLen)]
        let tagStart = envelope.endIndex - tagLen
        let ciphertext = envelope[(start + headerLen)..<tagStart]
        let tag = envelope[tagStart..<envelope.endIndex]

        let aad = try buildAAD(recordID: recordID, formatVersion: ver, algID: algID, keyID: keyID)
        let nonce: AES.GCM.Nonce
        do {
            nonce = try AES.GCM.Nonce(data: nonceBytes)
        } catch {
            throw OwoeVaultError.authenticationFailed
        }

        do {
            let box = try AES.GCM.SealedBox(nonce: nonce, ciphertext: ciphertext, tag: tag)
            return try AES.GCM.open(box, using: SymmetricKey(data: keyData), authenticating: aad)
        } catch {
            throw OwoeVaultError.authenticationFailed
        }
    }
}

/// Persisted dictation or meeting transcript record stored in `SpeakVault`.
public struct SpeakRecord: Sendable, Equatable, Codable {
    public enum Kind: String, Sendable, Equatable, Codable {
        case dictation
        case meeting
    }

    public let id: String
    public let kind: Kind
    public let text: String
    public let createdAtMs: UInt64
    public let durationMs: UInt64
    public let language: String
    public let activeTarget: String?

    enum CodingKeys: String, CodingKey {
        case id, kind, text
        case createdAtMs = "created_at_ms"
        case durationMs = "duration_ms"
        case language
        case activeTarget = "active_target"
    }

    public init(
        id: String,
        kind: Kind,
        text: String,
        createdAtMs: UInt64,
        durationMs: UInt64,
        language: String = "en",
        activeTarget: String? = nil
    ) {
        self.id = id
        self.kind = kind
        self.text = text
        self.createdAtMs = createdAtMs
        self.durationMs = durationMs
        self.language = language
        self.activeTarget = activeTarget
    }
}

/// Persisted local text-expansion snippet stored under `~/.owo/products/speak/snippets/`.
public struct SpeakSnippetRecord: Codable, Equatable, Sendable {
    public let id: String
    public let trigger: String
    public let expansion: String
    public let enabled: Bool
    public let created_at_ms: Int64
    public let updated_at_ms: Int64

    public init(
        id: String,
        trigger: String,
        expansion: String,
        enabled: Bool = true,
        created_at_ms: Int64,
        updated_at_ms: Int64
    ) {
        self.id = id
        self.trigger = trigger
        self.expansion = expansion
        self.enabled = enabled
        self.created_at_ms = created_at_ms
        self.updated_at_ms = updated_at_ms
    }
}

/// Deterministically expands enabled snippet triggers case-insensitively on word/phrase boundaries,
/// matching longest triggers first in a single pass (no recursive re-expansion, zero external calls).
public func expandSnippets(in text: String, snippets: [SpeakSnippetRecord]) -> String {
    guard !text.isEmpty else { return text }
    let active = snippets
        .filter { $0.enabled && !$0.trigger.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
        .sorted { lhs, rhs in
            if lhs.trigger.count != rhs.trigger.count {
                return lhs.trigger.count > rhs.trigger.count
            }
            return lhs.id < rhs.id
        }
    guard !active.isEmpty else { return text }

    func isWordChar(_ ch: Character) -> Bool {
        ch.isLetter || ch.isNumber || ch == "_"
    }

    var result = ""
    result.reserveCapacity(text.count)
    var cursor = text.startIndex

    while cursor < text.endIndex {
        var matched: (expansion: String, nextIndex: String.Index)?
        for snippet in active {
            guard let range = text.range(
                of: snippet.trigger,
                options: [.caseInsensitive, .anchored],
                range: cursor..<text.endIndex
            ) else {
                continue
            }
            let leadingOK: Bool
            if range.lowerBound == text.startIndex {
                leadingOK = true
            } else if let first = snippet.trigger.first, !isWordChar(first) {
                leadingOK = true
            } else {
                leadingOK = !isWordChar(text[text.index(before: range.lowerBound)])
            }
            let trailingOK: Bool
            if range.upperBound == text.endIndex {
                trailingOK = true
            } else if let last = snippet.trigger.last, !isWordChar(last) {
                trailingOK = true
            } else {
                trailingOK = !isWordChar(text[range.upperBound])
            }
            if leadingOK && trailingOK {
                matched = (snippet.expansion, range.upperBound)
                break
            }
        }
        if let matched {
            result.append(matched.expansion)
            cursor = matched.nextIndex
        } else {
            result.append(text[cursor])
            cursor = text.index(after: cursor)
        }
    }
    return result
}

/// Local product vault under `~/.owo/products/speak/`.
///
/// - Default (`encrypt == false`, `speak.encrypt = false`): stores plaintext JSON files with atomic `0600` permissions.
/// - Opt-in (`encrypt == true`, `speak.encrypt = true`): stores `.owoe` AES-256-GCM encrypted files with `0600` permissions.
public final class SpeakVault: @unchecked Sendable {
    private let lock = NSLock()
    public let rootDirectory: URL
    private var encryptEnabled: Bool
    private let keyStore: any KeyStore

    public init(
        rootDirectory: URL? = nil,
        encrypt: Bool = false,
        keyStore: any KeyStore = DataProtectionKeychainKeyStore()
    ) throws {
        let resolvedRoot = rootDirectory ?? SpeakPathPolicy.resolveOWOHome()
            .appendingPathComponent("products", isDirectory: true)
            .appendingPathComponent("speak", isDirectory: true)
        try SpeakPathPolicy.ensureSecureDirectory(resolvedRoot.path)
        self.rootDirectory = resolvedRoot
        self.encryptEnabled = encrypt
        self.keyStore = keyStore
    }

    public var isEncryptionEnabled: Bool {
        lock.withLock { encryptEnabled }
    }

    public func setEncryptionEnabled(_ enabled: Bool) {
        lock.withLock { encryptEnabled = enabled }
    }

    @discardableResult
    public func writeRecord(_ record: SpeakRecord) throws -> URL {
        try validateFilenameID(record.id)
        return try lock.withLock {
            let dir = try subdirectory(for: record.kind)
            return try writeVaultItemLocked(record, id: record.id, aadPrefix: record.kind.rawValue, in: dir)
        }
    }

    public func readRecord(id: String, kind: SpeakRecord.Kind) throws -> SpeakRecord {
        try validateFilenameID(id)
        return try lock.withLock {
            let dir = try subdirectory(for: kind)
            return try readVaultItemLocked(SpeakRecord.self, id: id, aadPrefix: kind.rawValue, in: dir)
        }
    }

    public func listRecords(kind: SpeakRecord.Kind) throws -> [SpeakRecord] {
        try lock.withLock {
            let dir = try subdirectory(for: kind)
            let records = try listVaultItemsLocked(SpeakRecord.self, aadPrefix: kind.rawValue, in: dir)
            return records.sorted { ($0.createdAtMs, $0.id) < ($1.createdAtMs, $1.id) }
        }
    }

    public func deleteRecord(id: String, kind: SpeakRecord.Kind) throws -> Bool {
        try validateFilenameID(id)
        return try lock.withLock {
            let dir = try subdirectory(for: kind)
            return try deleteVaultItemLocked(id: id, in: dir)
        }
    }

    @discardableResult
    public func upsertSnippet(_ snippet: SpeakSnippetRecord) throws -> URL {
        try validateFilenameID(snippet.id)
        return try lock.withLock {
            let dir = try snippetsDirectory()
            return try writeVaultItemLocked(snippet, id: snippet.id, aadPrefix: "snippet", in: dir)
        }
    }

    public func readSnippet(id: String) throws -> SpeakSnippetRecord {
        try validateFilenameID(id)
        return try lock.withLock {
            let dir = try snippetsDirectory()
            return try readVaultItemLocked(SpeakSnippetRecord.self, id: id, aadPrefix: "snippet", in: dir)
        }
    }

    public func listSnippets() throws -> [SpeakSnippetRecord] {
        try lock.withLock {
            let dir = try snippetsDirectory()
            let snippets = try listVaultItemsLocked(SpeakSnippetRecord.self, aadPrefix: "snippet", in: dir)
            return snippets.sorted { lhs, rhs in
                if lhs.created_at_ms != rhs.created_at_ms {
                    return lhs.created_at_ms < rhs.created_at_ms
                }
                return lhs.id < rhs.id
            }
        }
    }

    public func deleteSnippet(id: String) throws -> Bool {
        try validateFilenameID(id)
        return try lock.withLock {
            let dir = try snippetsDirectory()
            return try deleteVaultItemLocked(id: id, in: dir)
        }
    }

    /// Returns metadata-only record count by directory listing without reading or decrypting payloads.
    public func countRecords(kind: SpeakRecord.Kind) -> Int {
        lock.withLock {
            let name = kind == .dictation ? "dictations" : "meetings"
            return countVaultItemsLocked(in: rootDirectory.appendingPathComponent(name, isDirectory: true))
        }
    }

    /// Returns metadata-only snippet count by directory listing without reading or decrypting payloads.
    public func countSnippets() -> Int {
        lock.withLock {
            countVaultItemsLocked(in: rootDirectory.appendingPathComponent("snippets", isDirectory: true))
        }
    }

    /// Writes a `0600` PCM16 RIFF WAV recovery clip into `recovery/` (`0700`) and prunes oldest files beyond `maxRetained`.
    @discardableResult
    public func writeRecoveryWav(
        recordID: String,
        samples: [Float],
        sampleRateHz: Double,
        maxRetained: Int = 5
    ) throws -> URL {
        try validateFilenameID(recordID)
        guard sampleRateHz.isFinite else {
            throw OwoeVaultError.ioError(context: "invalid recovery WAV sample rate", code: EINVAL)
        }
        let rateInt = Int(sampleRateHz.rounded())
        guard (8_000...384_000).contains(rateInt) else {
            throw OwoeVaultError.ioError(context: "recovery WAV sample rate \(rateInt) out of range", code: EINVAL)
        }
        let maxRiffPCM16Samples = Int((UInt32.max - 36) / 2)
        guard samples.count <= maxRiffPCM16Samples else {
            throw OwoeVaultError.ioError(context: "recovery WAV exceeds RIFF 4GiB size limit", code: EFBIG)
        }

        let wavData = WavFixtureLoader.encodePCM16(samples: samples, sampleRateHz: rateInt)
        let retainLimit = max(1, maxRetained)

        return try lock.withLock {
            let dir = try recoveryDirectory()
            let fileName = "\(recordID).wav"
            let targetURL = dir.appendingPathComponent(fileName, isDirectory: false)
            try Self.atomicWrite0600(data: wavData, to: targetURL, ensureSecureParent: true)
            try pruneRecoveryWavsLocked(in: dir, keepFileName: fileName, maxRetained: retainLimit)
            return targetURL
        }
    }

    private func writeVaultItemLocked<T: Encodable>(
        _ value: T,
        id: String,
        aadPrefix: String,
        in dir: URL
    ) throws -> URL {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        let plaintext = try encoder.encode(value)

        let (payload, ext): (Data, String)
        if encryptEnabled {
            let key = try keyStore.getOrCreateMasterKey()
            payload = try OwoeCipher.encrypt(plaintext: plaintext, recordID: "\(aadPrefix):\(id)", keyData: key)
            ext = "owoe"
        } else {
            payload = plaintext
            ext = "json"
        }

        let targetURL = dir.appendingPathComponent("\(id).\(ext)", isDirectory: false)
        try Self.atomicWrite0600(data: payload, to: targetURL, ensureSecureParent: true)

        let otherExt = encryptEnabled ? "json" : "owoe"
        let sibling = dir.appendingPathComponent("\(id).\(otherExt)", isDirectory: false)
        var st = Darwin.stat()
        if Darwin.lstat(sibling.path, &st) == 0 {
            if (st.st_mode & S_IFMT) == S_IFLNK {
                throw OwoeVaultError.symlinkRefused(sibling.path)
            }
            try FileManager.default.removeItem(at: sibling)
        }
        return targetURL
    }

    private func readVaultItemLocked<T: Decodable>(
        _ type: T.Type,
        id: String,
        aadPrefix: String,
        in dir: URL
    ) throws -> T {
        let owoeURL = dir.appendingPathComponent("\(id).owoe", isDirectory: false)
        let jsonURL = dir.appendingPathComponent("\(id).json", isDirectory: false)

        // Open directly with O_NOFOLLOW (never pre-check with stat/fileExists so broken symlinks fail closed).
        do {
            let data = try Self.safeReadNoFollow(at: owoeURL)
            guard let key = try keyStore.loadMasterKey() else {
                throw OwoeVaultError.authenticationFailed
            }
            let plaintext = try OwoeCipher.decrypt(
                envelope: data,
                recordID: "\(aadPrefix):\(id)",
                keyData: key
            )
            return try JSONDecoder().decode(type, from: plaintext)
        } catch OwoeVaultError.ioError(_, let code) where code == ENOENT {
            // Fall through to .json when no .owoe record exists.
        }

        do {
            let data = try Self.safeReadNoFollow(at: jsonURL)
            return try JSONDecoder().decode(type, from: data)
        } catch OwoeVaultError.ioError(_, let code) where code == ENOENT {
            throw OwoeVaultError.recordNotFound(id)
        }
    }

    private func listVaultItemsLocked<T: Decodable>(
        _ type: T.Type,
        aadPrefix: String,
        in dir: URL
    ) throws -> [T] {
        let names = try FileManager.default.contentsOfDirectory(atPath: dir.path).sorted()
        var seen = Set<String>()
        var items: [T] = []
        for name in names {
            let base: String
            if name.hasSuffix(".owoe") || name.hasSuffix(".json") {
                base = String(name.dropLast(5))
            } else {
                continue
            }
            guard !seen.contains(base) else { continue }
            seen.insert(base)
            try validateFilenameID(base)
            // Surface tamper, decryption, and symlink errors fail-closed instead of hiding them.
            items.append(try readVaultItemLocked(type, id: base, aadPrefix: aadPrefix, in: dir))
        }
        return items
    }

    private func deleteVaultItemLocked(id: String, in dir: URL) throws -> Bool {
        var removed = false
        for ext in ["owoe", "json"] {
            let url = dir.appendingPathComponent("\(id).\(ext)", isDirectory: false)
            var st = Darwin.stat()
            if Darwin.lstat(url.path, &st) == 0 {
                if (st.st_mode & S_IFMT) == S_IFLNK {
                    throw OwoeVaultError.symlinkRefused(url.path)
                }
                try FileManager.default.removeItem(at: url)
                removed = true
            }
        }
        return removed
    }

    private func countVaultItemsLocked(in dir: URL) -> Int {
        guard let names = try? FileManager.default.contentsOfDirectory(atPath: dir.path) else {
            return 0
        }
        var seen = Set<String>()
        for name in names where name.hasSuffix(".owoe") || name.hasSuffix(".json") {
            let base = String(name.dropLast(5))
            if (try? validateFilenameID(base)) != nil {
                seen.insert(base)
            }
        }
        return seen.count
    }

    private func subdirectory(for kind: SpeakRecord.Kind) throws -> URL {
        let name = kind == .dictation ? "dictations" : "meetings"
        let dir = rootDirectory.appendingPathComponent(name, isDirectory: true)
        try SpeakPathPolicy.ensureSecureDirectory(dir.path)
        return dir
    }

    private func snippetsDirectory() throws -> URL {
        let dir = rootDirectory.appendingPathComponent("snippets", isDirectory: true)
        try SpeakPathPolicy.ensureSecureDirectory(dir.path)
        return dir
    }

    private func recoveryDirectory() throws -> URL {
        let dir = rootDirectory.appendingPathComponent("recovery", isDirectory: true)
        try SpeakPathPolicy.ensureSecureDirectory(dir.path)
        return dir
    }

    private func pruneRecoveryWavsLocked(in dir: URL, keepFileName: String, maxRetained: Int) throws {
        let names = try FileManager.default.contentsOfDirectory(atPath: dir.path)
        struct WavEntry {
            let name: String
            let url: URL
            let sec: Int
            let nsec: Int
        }
        var entries: [WavEntry] = []
        for name in names where name.hasSuffix(".wav") {
            let url = dir.appendingPathComponent(name, isDirectory: false)
            var st = Darwin.stat()
            guard Darwin.lstat(url.path, &st) == 0 else { continue }
            guard (st.st_mode & S_IFMT) == S_IFREG else { continue }
            entries.append(WavEntry(
                name: name,
                url: url,
                sec: Int(st.st_mtimespec.tv_sec),
                nsec: Int(st.st_mtimespec.tv_nsec)
            ))
        }
        guard entries.count > maxRetained else { return }

        let sortedOldestFirst = entries.sorted { lhs, rhs in
            if lhs.name == keepFileName { return false }
            if rhs.name == keepFileName { return true }
            if lhs.sec != rhs.sec { return lhs.sec < rhs.sec }
            if lhs.nsec != rhs.nsec { return lhs.nsec < rhs.nsec }
            return lhs.name < rhs.name
        }
        let excessCount = sortedOldestFirst.count - maxRetained
        for entry in sortedOldestFirst.prefix(excessCount) where entry.name != keepFileName {
            _ = Darwin.unlink(entry.url.path)
        }
    }

    private func validateFilenameID(_ id: String) throws {
        let bytes = Array(id.utf8)
        guard !bytes.isEmpty, bytes.count <= 96 else {
            throw OwoeVaultError.invalidRecordID(id)
        }
        let valid = bytes.allSatisfy { b in
            (b >= UInt8(ascii: "a") && b <= UInt8(ascii: "z"))
                || (b >= UInt8(ascii: "A") && b <= UInt8(ascii: "Z"))
                || (b >= UInt8(ascii: "0") && b <= UInt8(ascii: "9"))
                || b == UInt8(ascii: "-")
                || b == UInt8(ascii: "_")
        }
        guard valid else {
            throw OwoeVaultError.invalidRecordID(id)
        }
    }

    /// Atomic `0600` file writer refusing symlinks on both destination and temp files.
    public static func atomicWrite0600(data: Data, to destination: URL, ensureSecureParent: Bool = true) throws {
        let parent = destination.deletingLastPathComponent()
        if ensureSecureParent {
            try SpeakPathPolicy.ensureSecureDirectory(parent.path)
        } else {
            try SpeakPathPolicy.refuseSymlinksOnAncestors(destination.path)
        }

        var existing = Darwin.stat()
        if Darwin.lstat(destination.path, &existing) == 0, (existing.st_mode & S_IFMT) == S_IFLNK {
            throw OwoeVaultError.symlinkRefused(destination.path)
        }

        // Keep temp filename strictly under NAME_MAX regardless of destination basename length.
        let tmpURL = parent.appendingPathComponent(".tmp-\(UUID().uuidString.lowercased())", isDirectory: false)
        let fd = Darwin.open(tmpURL.path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
        guard fd >= 0 else {
            throw OwoeVaultError.ioError(context: "open tmp \(tmpURL.path)", code: errno)
        }

        var closed = false
        do {
            guard Darwin.fchmod(fd, 0o600) == 0 else {
                throw OwoeVaultError.ioError(context: "fchmod 0600 \(tmpURL.path)", code: errno)
            }
            try SpeakPathPolicy.writeAllFD(fd, data: data)
            guard Darwin.fsync(fd) == 0 else {
                throw OwoeVaultError.ioError(context: "fsync \(tmpURL.path)", code: errno)
            }
            closed = true
            guard Darwin.close(fd) == 0 else {
                throw OwoeVaultError.ioError(context: "close \(tmpURL.path)", code: errno)
            }
        } catch {
            if !closed { _ = Darwin.close(fd) }
            _ = Darwin.unlink(tmpURL.path)
            throw error
        }

        guard Darwin.rename(tmpURL.path, destination.path) == 0 else {
            let code = errno
            _ = Darwin.unlink(tmpURL.path)
            throw OwoeVaultError.ioError(context: "rename \(destination.path)", code: code)
        }
    }

    public static func safeReadNoFollow(
        at url: URL,
        maxBytes: Int = 64 * 1024 * 1024,
        requirePrivateOwnerOnly: Bool = false
    ) throws -> Data {
        do {
            try SpeakPathPolicy.refuseSymlinksOnAncestors(url.path)
        } catch OwoCtlError.symlinkRefused(let p) {
            throw OwoeVaultError.symlinkRefused(p)
        }
        let fd = Darwin.open(url.path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC)
        guard fd >= 0 else {
            if errno == ELOOP {
                throw OwoeVaultError.symlinkRefused(url.path)
            }
            throw OwoeVaultError.ioError(context: "open \(url.path)", code: errno)
        }
        defer { _ = Darwin.close(fd) }

        var st = Darwin.stat()
        guard Darwin.fstat(fd, &st) == 0 else {
            throw OwoeVaultError.ioError(context: "fstat \(url.path)", code: errno)
        }
        guard (st.st_mode & S_IFMT) == S_IFREG else {
            throw OwoeVaultError.symlinkRefused(url.path)
        }
        if requirePrivateOwnerOnly {
            let expectedUID = Darwin.geteuid()
            let mode = UInt32(st.st_mode & 0o7777)
            guard st.st_uid == expectedUID else {
                throw OwoCtlError.insecurePermissions(
                    path: url.path,
                    mode: mode,
                    uid: st.st_uid,
                    expectedUid: expectedUID,
                    reason: "file is not owned by current effective user"
                )
            }
            guard (mode & 0o7077) == 0 else {
                throw OwoCtlError.insecurePermissions(
                    path: url.path,
                    mode: mode,
                    uid: st.st_uid,
                    expectedUid: expectedUID,
                    reason: "file exposes special, group, or world permission bits (must be 0600)"
                )
            }
        }
        guard st.st_size >= 0, st.st_size <= Int64(maxBytes) else {
            throw OwoeVaultError.ioError(context: "file size out of range", code: EFBIG)
        }

        var result = Data(capacity: Int(st.st_size))
        var chunk = [UInt8](repeating: 0, count: 16_384)
        while true {
            let n = chunk.withUnsafeMutableBytes { buf in
                Darwin.read(fd, buf.baseAddress, buf.count)
            }
            if n < 0 {
                if errno == EINTR { continue }
                throw OwoeVaultError.ioError(context: "read \(url.path)", code: errno)
            }
            if n == 0 { break }
            if result.count + n > maxBytes {
                throw OwoeVaultError.ioError(context: "file grew beyond limit", code: EFBIG)
            }
            result.append(contentsOf: chunk.prefix(n))
        }
        return result
    }
}
